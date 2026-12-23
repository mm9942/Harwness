use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read as _, Write as _},
    os::{
        fd::AsFd as _,
        unix::fs::{MetadataExt as _, PermissionsExt as _},
    },
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, read_dir_names,
    write_atomic_at_with_outcome,
};
use harw_protocol::uia::{AssistantInstanceKey, DefinitionRef};
use harw_runtime::{EntryKind, RuntimeSpec};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaRecord},
};
use harw_types::{ContentDigest, IngressSurface, SessionId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{DetachedOrigin, approved_endpoint, local_principal, owner_fingerprint, runtime_spec};
use crate::{
    personal_uia_grant::Target,
    personal_uia_tasks::{RequestContent, WorkRequest},
};

const DIRECTORY: &str = "work-origins";
const LATEST: &str = "latest.json";
const MAX_RECORD_BYTES: u64 = 16 * 1024;
/// Requests of chat messages. Retirement refuses unknown names among the work
/// origins, so these records have their own directory.
const REQUESTS: &str = "work-requests";
const REQUEST_VERSION: u8 = 1;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkOrigin {
    version: u8,
    instance: AssistantInstanceKey,
    canonical_session: SessionId,
    pub(super) session: SessionId,
    definition: DefinitionRef,
    config_revision: std::num::NonZeroU64,
    route: PersonalUiaModelRoute,
    workspace: ContentDigest,
    /// The host epoch floor when the work was recorded. A handover or a restore
    /// moves it, and older work does not run again after that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    minimum_epoch: Option<std::num::NonZeroU64>,
    /// Admitted for a message, so it also ends with the grant of its device.
    /// Older records and work of the local terminal do not have it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    granted: bool,
}

impl WorkOrigin {
    pub(super) fn new(
        record: &PersonalUiaRecord,
        session: SessionId,
        home: &Path,
        workspace: &Path,
    ) -> Result<Self, String> {
        if session == record.canonical_session {
            return Err(
                "Personal conversation cannot be used as a work-session transcript.".into(),
            );
        }
        Ok(Self {
            version: 2,
            instance: record.instance.clone(),
            canonical_session: record.canonical_session.clone(),
            session,
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            route: record
                .model_route
                .clone()
                .ok_or("Personal UIA work route is unavailable.")?,
            workspace: workspace_fingerprint(home, workspace)?,
            minimum_epoch: record.lifecycle.minimum_epoch,
            granted: false,
        })
    }

    /// The model this work was started with. It never changes.
    pub(super) fn route(&self) -> &PersonalUiaModelRoute {
        &self.route
    }

    pub(super) fn granted(&self) -> bool {
        self.granted
    }

    pub(super) fn instance_id(&self) -> &str {
        self.instance.instance_id.as_str()
    }

    pub(super) fn require_workspace(&self, home: &Path, workspace: &Path) -> bool {
        self.version == 2
            && workspace_fingerprint(home, workspace).is_ok_and(|actual| self.workspace == actual)
    }

    /// Whether the record is still the one of the admission. New work needs it.
    pub(super) fn exact_record(&self, record: &PersonalUiaRecord) -> bool {
        self.version == 2
            && self.same_instance(record)
            && self.definition == record.definition
            && self.config_revision == record.config_revision
            && record.model_route.as_ref() == Some(&self.route)
    }

    /// Admitted work keeps its own route while the owner changes the model or
    /// pauses and resumes the assistant. It never moves to another model.
    fn stands_under(&self, record: &PersonalUiaRecord) -> bool {
        self.version == 2
            && self.same_instance(record)
            && self.definition == record.definition
            && record.is_active()
            && record.model_route.is_some()
            && (self.exact_record(record)
                || (self.config_revision < record.config_revision
                    && self.minimum_epoch == record.lifecycle.minimum_epoch))
    }

    fn same_instance(&self, record: &PersonalUiaRecord) -> bool {
        matches!(self.version, 1 | 2)
            && self.instance == record.instance
            && self.canonical_session == record.canonical_session
            && self.session != record.canonical_session
    }

    fn file_name(&self) -> String {
        format!(
            "session-{}.json",
            ContentDigest::of(self.session.as_str().as_bytes())
        )
    }
}

pub(crate) fn workspace_fingerprint(
    home: &Path,
    workspace: &Path,
) -> Result<ContentDigest, String> {
    if harw_home::trust::project_trust_status(home, workspace).map_err(|error| error.to_string())?
        != harw_home::trust::TrustStatus::Trusted
    {
        return Err("Personal UIA work requires a currently trusted workspace.".into());
    }
    let directory = File::from(open_dir_nofollow(workspace).map_err(|error| error.to_string())?);
    let pinned = directory.metadata().map_err(|error| error.to_string())?;
    let trust = harw_home::trust::project_digest(workspace).map_err(|error| error.to_string())?;
    let current = File::from(open_dir_nofollow(workspace).map_err(|error| error.to_string())?)
        .metadata()
        .map_err(|error| error.to_string())?;
    if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
        return Err("WorkDriver workspace changed while checking its identity.".into());
    }
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.workspace/v2",
        workspace.as_os_str().as_encoded_bytes(),
        pinned.dev(),
        pinned.ino(),
        trust,
    ))
    .map_err(|error| error.to_string())?;
    Ok(ContentDigest::of(&bytes))
}

pub(super) fn publish(
    directory: &File,
    record: &PersonalUiaRecord,
    work: &WorkOrigin,
) -> Result<(), HostError> {
    if !work.exact_record(record) {
        return Err(HostError::Revoked);
    }
    let store = open_store(directory, DIRECTORY, true)?.ok_or(HostError::Revoked)?;
    persist_once(&store, &work.file_name(), work)?;
    let bytes = serde_json::to_vec(work).map_err(invalid)?;
    match write_atomic_at_with_outcome(
        store.as_fd(),
        OsStr::new(LATEST),
        &bytes,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(error) => Err(error.into()),
    }
}

pub(super) fn latest(
    directory: &File,
    record: &PersonalUiaRecord,
) -> Result<Option<WorkOrigin>, HostError> {
    let Some(store) = open_store(directory, DIRECTORY, false)? else {
        return Ok(None);
    };
    let Some(work): Option<WorkOrigin> = read(&store, LATEST)? else {
        return Ok(None);
    };
    if !work.same_instance(record)
        || read::<WorkOrigin>(&store, &work.file_name())?.as_ref() != Some(&work)
    {
        return Err(HostError::Revoked);
    }
    Ok(Some(work))
}

/// Whether already admitted work may continue on the live record. The record
/// may be a later configuration, so this proves nothing for new work. Use
/// [`require_exact`] for that.
pub(super) fn require_current(
    directory: &File,
    record: &PersonalUiaRecord,
    work: &WorkOrigin,
) -> Result<(), HostError> {
    let store = open_store(directory, DIRECTORY, false)?.ok_or(HostError::Revoked)?;
    if !work.stands_under(record)
        || read::<WorkOrigin>(&store, &work.file_name())?.as_ref() != Some(work)
    {
        return Err(HostError::Revoked);
    }
    Ok(())
}

/// The check for binding a further job, which needs the exact record of the
/// work session.
pub(super) fn require_exact(
    directory: &File,
    record: &PersonalUiaRecord,
    work: &WorkOrigin,
) -> Result<(), HostError> {
    if !work.exact_record(record) {
        return Err(HostError::Revoked);
    }
    require_current(directory, record, work)
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobLink {
    pub(super) work: WorkOrigin,
    pub(super) job: WorkId,
}

impl JobLink {
    fn file_name(job: &WorkId) -> String {
        format!("job-{}.json", ContentDigest::of(job.as_str().as_bytes()))
    }
}

pub(super) fn link_job(directory: &File, work: &WorkOrigin, job: &WorkId) -> Result<(), HostError> {
    let store = open_store(directory, DIRECTORY, false)?.ok_or(HostError::Revoked)?;
    let name = JobLink::file_name(job);
    persist_once(
        &store,
        &name,
        &JobLink {
            work: work.clone(),
            job: job.clone(),
        },
    )?;
    Ok(())
}

pub(super) fn require_job(
    directory: &File,
    work: &WorkOrigin,
    job: &WorkId,
) -> Result<(), HostError> {
    let store = open_store(directory, DIRECTORY, false)?.ok_or(HostError::Revoked)?;
    let name = JobLink::file_name(job);
    let link = JobLink {
        work: work.clone(),
        job: job.clone(),
    };
    if read::<JobLink>(&store, &name)?.as_ref() != Some(&link) {
        return Err(HostError::Revoked);
    }
    Ok(())
}

/// Recorded jobs of one instance. Links of other instances are skipped.
pub(super) struct Linked {
    pub(super) jobs: Vec<JobLink>,
    pub(super) truncated: bool,
    /// At least one record was unreadable or did not match its name or work.
    pub(super) damaged: bool,
}

/// List at most `limit` links in name order. Work of an older configuration
/// still belongs to this instance, so this is no proof for a new effect. Use
/// [`require_exact`] for new work, and [`require_current`] with
/// [`require_job`] for a job that was already admitted.
pub(super) fn linked_jobs(
    directory: &File,
    record: &PersonalUiaRecord,
    limit: usize,
) -> Result<Linked, HostError> {
    let mut linked = Linked {
        jobs: Vec::new(),
        truncated: false,
        damaged: false,
    };
    let Some(store) = open_store(directory, DIRECTORY, false)? else {
        return Ok(linked);
    };
    let names = read_dir_names(store.as_fd())?;
    let mut links = names
        .iter()
        .filter_map(|name| name.to_str())
        .filter(|name| name.starts_with("job-") && name.ends_with(".json"));
    for name in links.by_ref().take(limit) {
        match read_link(&store, name, record) {
            Ok(Some(link)) => linked.jobs.push(link),
            Ok(None) => {}
            Err(_) => linked.damaged = true,
        }
    }
    linked.truncated = links.next().is_some();
    Ok(linked)
}

fn read_link(
    store: &File,
    name: &str,
    record: &PersonalUiaRecord,
) -> Result<Option<JobLink>, HostError> {
    let link = read::<JobLink>(store, name)?.ok_or(HostError::Revoked)?;
    if name != JobLink::file_name(&link.job) {
        return Err(HostError::Revoked);
    }
    if !link.work.same_instance(record) {
        return Ok(None);
    }
    if read::<WorkOrigin>(store, &link.work.file_name())?.as_ref() != Some(&link.work) {
        return Err(HostError::Revoked);
    }
    Ok(Some(link))
}

/// Work of one chat message uses the same origin, link and launch checks as a
/// local work session. It never replaces the last local work session.
impl DetachedOrigin {
    /// Bind the current model endpoint and workspace. This loads configuration
    /// and takes target locks itself, so it must run before any target lock.
    pub(crate) fn for_message(
        home: &Path,
        workspace: &Path,
        target: &Target,
        session: SessionId,
    ) -> Result<Self, String> {
        let spec = runtime_spec(
            EntryKind::Tui,
            home,
            workspace,
            local_principal(IngressSurface::Tui),
        );
        let record = target.record();
        let loaded = if record.profile_policy.is_some() {
            harw_runtime::load_config_for_profile(&spec, target.profile_name())
        } else {
            harw_runtime::load_config(&spec)
        };
        let (config, _) = loaded.map_err(|error| error.to_string())?;
        let route = record
            .model_route
            .as_ref()
            .ok_or("Personal UIA work route is unavailable.")?;
        let mut work = WorkOrigin::new(record, session, home, workspace)?;
        work.granted = true;
        Ok(Self {
            device: target.member().device.clone(),
            owner: Self::owner_of(target)?,
            work,
            endpoint: approved_endpoint(home, target, &config, route)?,
        })
    }

    pub(crate) fn owner_of(target: &Target) -> Result<ContentDigest, String> {
        owner_fingerprint(target.member())
    }

    /// Link the job without publishing the origin as the last work session.
    pub(crate) fn record_message(
        &self,
        directory: &File,
        record: &PersonalUiaRecord,
        job: &WorkId,
    ) -> Result<(), HostError> {
        if !self.work.exact_record(record) {
            return Err(HostError::Revoked);
        }
        let store = open_store(directory, DIRECTORY, true)?.ok_or(HostError::Revoked)?;
        persist_once(&store, &self.work.file_name(), &self.work)?;
        link_job(directory, &self.work, job)
    }

    /// Whether this link may still start its job. This loads configuration and
    /// takes target locks itself, so no caller may hold one.
    pub(crate) fn message_link_current(
        &self,
        spec: &RuntimeSpec,
        target: &Target,
        job: &WorkId,
    ) -> bool {
        self.current_link(spec, target, job)
    }
}

/// Written once the job of a request is known to exist. Without the job it
/// proves that the request must not be admitted again.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdmittedRequest {
    version: u8,
    work: WorkId,
}

/// Recorded requests of one instance. Those of other instances are skipped.
pub(crate) struct Requests {
    pub(crate) requests: Vec<WorkRequest>,
    pub(crate) truncated: bool,
    /// At least one record was unreadable or did not match its name.
    pub(crate) damaged: bool,
}

impl WorkRequest {
    pub(crate) fn new(
        request_id: &str,
        content: RequestContent,
        workspace: ContentDigest,
        work: WorkId,
        recorded_at: Timestamp,
    ) -> Self {
        Self {
            version: REQUEST_VERSION,
            request: ContentDigest::of(request_id.as_bytes()),
            content,
            workspace,
            work,
            recorded_at,
        }
    }

    fn file_name(request: &ContentDigest) -> String {
        format!("request-{request}.json")
    }

    fn marker_name(&self) -> String {
        format!("admitted-{}.json", self.request)
    }

    pub(crate) fn read(directory: &File, request_id: &str) -> Result<Option<Self>, HostError> {
        let Some(store) = open_store(directory, REQUESTS, false)? else {
            return Ok(None);
        };
        let request = ContentDigest::of(request_id.as_bytes());
        Self::read_named(&store, &Self::file_name(&request))
    }

    fn read_named(store: &File, name: &str) -> Result<Option<Self>, HostError> {
        let Some(found) = read::<Self>(store, name)? else {
            return Ok(None);
        };
        if found.version != REQUEST_VERSION || name != Self::file_name(&found.request) {
            return Err(HostError::Storage(
                "work request does not match its name".into(),
            ));
        }
        Ok(Some(found))
    }

    /// Immutable: a second record under the same request ID is refused.
    pub(crate) fn persist(&self, directory: &File) -> Result<(), HostError> {
        let store = open_store(directory, REQUESTS, true)?.ok_or(HostError::Revoked)?;
        Ok(persist_once(&store, &Self::file_name(&self.request), self)?)
    }

    pub(crate) fn mark_admitted(&self, directory: &File) -> Result<(), HostError> {
        let store = open_store(directory, REQUESTS, false)?.ok_or(HostError::Revoked)?;
        Ok(persist_once(
            &store,
            &self.marker_name(),
            &AdmittedRequest {
                version: REQUEST_VERSION,
                work: self.work.clone(),
            },
        )?)
    }

    /// An unreadable or foreign marker is an error, never "not admitted".
    pub(crate) fn is_admitted(&self, directory: &File) -> Result<bool, HostError> {
        let store = open_store(directory, REQUESTS, false)?.ok_or(HostError::Revoked)?;
        match read::<AdmittedRequest>(&store, &self.marker_name())? {
            None => Ok(false),
            Some(marker) if marker.version == REQUEST_VERSION && marker.work == self.work => {
                Ok(true)
            }
            Some(_) => Err(HostError::Storage(
                "work request marker names another job".into(),
            )),
        }
    }

    /// List at most `limit` requests in name order.
    pub(crate) fn list(
        directory: &File,
        record: &PersonalUiaRecord,
        limit: usize,
    ) -> Result<Requests, HostError> {
        let mut found = Requests {
            requests: Vec::new(),
            truncated: false,
            damaged: false,
        };
        let Some(store) = open_store(directory, REQUESTS, false)? else {
            return Ok(found);
        };
        let names = read_dir_names(store.as_fd())?;
        let mut requests = names
            .iter()
            .filter_map(|name| name.to_str())
            .filter(|name| name.starts_with("request-") && name.ends_with(".json"));
        for name in requests.by_ref().take(limit) {
            match Self::read_named(&store, name) {
                Ok(Some(request)) if request.content.same_instance(record) => {
                    found.requests.push(request);
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => found.damaged = true,
            }
        }
        found.truncated = requests.next().is_some();
        Ok(found)
    }
}

fn open_store(parent: &File, name: &str, create: bool) -> io::Result<Option<File>> {
    let path = Path::new(name);
    if create {
        mkdir_at(parent.as_fd(), path, 0o700)?;
        parent.sync_all()?;
    }
    let directory = match open_dir_at(parent.as_fd(), path) {
        Ok(directory) => directory,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    ensure_owned_directory(&directory)?;
    if directory.metadata()?.permissions().mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "work origin directory is not private",
        ));
    }
    Ok(Some(directory))
}

fn read<T: serde::de::DeserializeOwned>(dir: &File, name: &str) -> io::Result<Option<T>> {
    let file = match open_beneath(dir.as_fd(), Path::new(name), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    ensure_private_regular(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "work origin exceeds its size limit",
        ));
    }
    serde_json::from_slice(&bytes).map(Some).map_err(invalid)
}

fn persist_once<T: Serialize + serde::de::DeserializeOwned + Eq>(
    dir: &File,
    name: &str,
    record: &T,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(record).map_err(invalid)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "work origin exceeds its size limit",
        ));
    }
    match open_beneath(
        dir.as_fd(),
        Path::new(name),
        OpenMode::write_create_new(0o600),
    ) {
        Ok(mut file) => {
            file.write_all(&bytes)?;
            file.sync_all()?;
            dir.sync_all()
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if read::<T>(dir, name)?.as_ref() == Some(record) {
                dir.sync_all()
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "work origin cannot be rebound",
                ))
            }
        }
        Err(error) => Err(error),
    }
}

fn invalid(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::{AssistantInstanceId, AssistantScope};
    use harw_session_host::uia_catalog::LifecycleChange;
    use harw_types::{ModelId, NodeId, ProviderId, TenantId};
    use std::num::NonZeroU64;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn record(instance: &str) -> TestResult<PersonalUiaRecord> {
        let node = NodeId::try_from_str("fixture-node")?;
        Ok(PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse(instance)?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    user_id: "fixture-user".into(),
                },
            },
            coordinator_node: node,
            coordinator_key: [1; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "fixture.personal@1".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"exact definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::try_from_str("fixture-provider")?,
                model: ModelId::try_from_str("fixture-model")?,
            }),
        })
    }

    #[test]
    fn exact_work_origin_cannot_rebind_and_conversation_remains_separate()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let record = record("fixture-personal")?;
        let workspace = temp.path().join("workspace");
        let other_workspace = temp.path().join("other-workspace");
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(&other_workspace)?;
        let workspace = workspace.as_path();
        let home = temp.path().join("home");
        assert!(WorkOrigin::new(&record, SessionId::new(), &home, workspace).is_err());
        harw_home::trust::trust_project(&home, workspace)?;
        harw_home::trust::trust_project(&home, &other_workspace)?;
        assert!(
            WorkOrigin::new(&record, record.canonical_session.clone(), &home, workspace).is_err()
        );
        assert!(latest(&directory, &record)?.is_none());
        let work = WorkOrigin::new(&record, SessionId::new(), &home, workspace)?;
        publish(&directory, &record, &work)?;
        let job = WorkId::new();
        assert!(require_job(&directory, &work, &job).is_err());
        link_job(&directory, &work, &job)?;
        require_job(&directory, &work, &job)?;
        let other_workspace =
            WorkOrigin::new(&record, work.session.clone(), &home, &other_workspace)?;
        assert!(publish(&directory, &record, &other_workspace).is_err());
        assert!(latest(&directory, &record)?.as_ref() == Some(&work));
        assert!(work.require_workspace(&home, workspace));
        let unchanged = harw_home::trust::project_digest(workspace)?;
        assert!(harw_home::trust::untrust_project(&home, workspace)?);
        assert_eq!(harw_home::trust::project_digest(workspace)?, unchanged);
        assert!(!work.require_workspace(&home, workspace));
        harw_home::trust::trust_project(&home, workspace)?;
        std::fs::rename(workspace, temp.path().join("previous-workspace"))?;
        std::fs::create_dir(workspace)?;
        assert!(!work.require_workspace(&home, workspace));
        let mut changed = record.clone();
        changed.config_revision = NonZeroU64::MIN.checked_add(1).ok_or("revision")?;
        // Admitted work continues, but nothing new is bound to it.
        require_current(&directory, &changed, &work)?;
        assert!(require_exact(&directory, &changed, &work).is_err());
        assert!(publish(&directory, &changed, &work).is_err());
        require_exact(&directory, &record, &work)?;
        assert!(latest(&directory, &changed)?.as_ref() == Some(&work));
        Ok(())
    }

    #[test]
    fn only_intact_links_of_this_instance_are_listed() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let home = temp.path().join("home");
        harw_home::trust::trust_project(&home, &workspace)?;
        let (own, other) = (record("own")?, record("other")?);
        assert!(linked_jobs(&directory, &own, 8)?.jobs.is_empty());

        let link = |record: &PersonalUiaRecord| -> TestResult<WorkId> {
            let work = WorkOrigin::new(record, SessionId::new(), &home, &workspace)?;
            publish(&directory, record, &work)?;
            let job = WorkId::new();
            link_job(&directory, &work, &job)?;
            Ok(job)
        };
        let mut expected = [link(&own)?, link(&own)?];
        link(&other)?;
        expected.sort_by_key(JobLink::file_name);
        let listed = |linked: &Linked| -> Vec<WorkId> {
            linked.jobs.iter().map(|link| link.job.clone()).collect()
        };
        let found = linked_jobs(&directory, &own, 8)?;
        assert_eq!(listed(&found), expected);
        assert!(!found.truncated && !found.damaged);
        assert_eq!(linked_jobs(&directory, &other, 8)?.jobs.len(), 1);
        let bounded = linked_jobs(&directory, &own, 2)?;
        assert!(bounded.truncated && bounded.jobs.len() <= 2);

        // Work of an older configuration stays visible and may continue, but
        // it proves nothing for new work.
        let mut changed = own.clone();
        changed.config_revision = NonZeroU64::MIN.checked_add(1).ok_or("revision")?;
        let past = linked_jobs(&directory, &changed, 8)?;
        assert_eq!(listed(&past), expected);
        require_current(&directory, &changed, &past.jobs[0].work)?;
        assert!(require_exact(&directory, &changed, &past.jobs[0].work).is_err());

        let store = temp.path().join(DIRECTORY);
        std::fs::rename(
            store.join(JobLink::file_name(&expected[0])),
            store.join(JobLink::file_name(&WorkId::new())),
        )?;
        let moved = linked_jobs(&directory, &own, 8)?;
        assert_eq!(listed(&moved), expected[1..]);
        assert!(moved.damaged);
        Ok(())
    }

    #[test]
    fn admitted_work_outlives_a_model_change_and_a_pause_but_nothing_else() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let home = temp.path().join("home");
        harw_home::trust::trust_project(&home, &workspace)?;
        let revision = |number| NonZeroU64::new(number).ok_or("revision");
        let mut admitted = record("own")?;
        admitted.config_revision = revision(2)?;
        let first = admitted.model_route.clone().ok_or("route")?;
        let other = PersonalUiaModelRoute {
            model: ModelId::try_from_str("another-model")?,
            ..first.clone()
        };
        let work = WorkOrigin::new(&admitted, SessionId::new(), &home, &workspace)?;
        publish(&directory, &admitted, &work)?;
        let allowed = |record: &PersonalUiaRecord| require_current(&directory, record, &work);
        allowed(&admitted)?;

        let mut switched = admitted.clone();
        switched.config_revision = revision(3)?;
        switched.model_route = Some(other.clone());
        allowed(&switched)?;
        assert!(work.route() == &first);

        let epoch = NonZeroU64::MIN;
        let paused = admitted.lifecycle_successor(LifecycleChange::Pause, epoch, None)?;
        assert!(allowed(&paused).is_err());
        let resumed = paused.lifecycle_successor(LifecycleChange::Resume, epoch, None)?;
        allowed(&resumed)?;
        let retired = paused.lifecycle_successor(LifecycleChange::Retire, epoch, None)?;
        assert!(allowed(&retired).is_err());

        let mut lower = admitted.clone();
        lower.config_revision = NonZeroU64::MIN;
        let mut rerouted = admitted.clone();
        rerouted.model_route = Some(other);
        let mut redefined = switched.clone();
        redefined.definition.digest = ContentDigest::of(b"another definition");
        let mut unrouted = switched.clone();
        unrouted.model_route = None;
        let mut restored = switched.clone();
        restored.lifecycle.host = Some(ContentDigest::of(b"host"));
        restored.lifecycle.minimum_epoch = Some(epoch);
        let mut foreign = record("other")?;
        foreign.canonical_session = switched.canonical_session.clone();
        foreign.config_revision = switched.config_revision;
        for refused in [lower, rerouted, redefined, unrouted, restored, foreign] {
            assert!(allowed(&refused).is_err());
        }
        Ok(())
    }

    #[test]
    fn older_work_records_stay_readable_and_new_fields_survive() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        harw_home::trust::trust_project(&home, &workspace)?;
        let own = record("own")?;
        let mut work = WorkOrigin::new(&own, SessionId::new(), &home, &workspace)?;
        let older = serde_json::to_value(&work)?;
        assert!(older.get("granted").is_none() && older.get("minimum_epoch").is_none());
        let read: WorkOrigin = serde_json::from_value(older)?;
        assert!(read == work && !read.granted());

        work.granted = true;
        work.minimum_epoch = Some(NonZeroU64::MIN);
        let read: WorkOrigin = serde_json::from_slice(&serde_json::to_vec(&work)?)?;
        assert!(read == work && read.granted());
        assert_eq!(read.minimum_epoch, Some(NonZeroU64::MIN));
        Ok(())
    }

    #[test]
    fn message_work_is_listed_and_keeps_the_last_work_session() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let home = temp.path().join("home");
        harw_home::trust::trust_project(&home, &workspace)?;
        let (own, other) = (record("own")?, record("other")?);
        let origin = DetachedOrigin {
            device: harw_types::DeviceId::try_from_str("fixture-device")?,
            owner: ContentDigest::of(b"owner"),
            work: WorkOrigin::new(&own, SessionId::new(), &home, &workspace)?,
            endpoint: ContentDigest::of(b"endpoint"),
        };
        let job = WorkId::new();
        assert!(origin.record_message(&directory, &other, &job).is_err());
        assert!(!temp.path().join(DIRECTORY).exists());

        origin.record_message(&directory, &own, &job)?;
        origin.record_message(&directory, &own, &job)?;
        assert!(latest(&directory, &own)?.is_none());
        let terminal = WorkOrigin::new(&own, SessionId::new(), &home, &workspace)?;
        publish(&directory, &own, &terminal)?;
        origin.record_message(&directory, &own, &job)?;
        assert!(latest(&directory, &own)?.as_ref() == Some(&terminal));

        let linked = linked_jobs(&directory, &own, 8)?;
        assert!(!linked.truncated && !linked.damaged);
        assert_eq!(linked.jobs.len(), 1);
        assert!(linked.jobs[0].job == job && linked.jobs[0].work == origin.work);
        Ok(())
    }

    #[test]
    fn a_request_is_immutable_and_its_marker_names_one_job() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let (own, other) = (record("own")?, record("other")?);
        let request = |id: &str, record: &PersonalUiaRecord, work: WorkId| {
            WorkRequest::new(
                id,
                RequestContent {
                    instance: record.instance.clone(),
                    canonical_session: record.canonical_session.clone(),
                    owner: ContentDigest::of(b"owner"),
                    thread: None,
                    source: harw_types::ItemId::from_str("message"),
                    source_digest: ContentDigest::of(b"text"),
                    objective: ContentDigest::of(b"objective"),
                    workspace: "/fixture".into(),
                },
                ContentDigest::of(b"workspace"),
                work,
                Timestamp::UNIX_EPOCH,
            )
        };
        assert!(WorkRequest::read(&directory, "one")?.is_none());
        assert!(WorkRequest::list(&directory, &own, 8)?.requests.is_empty());
        assert!(!temp.path().join(REQUESTS).exists());

        let first = request("one", &own, WorkId::new());
        first.persist(&directory)?;
        first.persist(&directory)?;
        assert!(
            request("one", &own, WorkId::new())
                .persist(&directory)
                .is_err()
        );
        assert!(WorkRequest::read(&directory, "one")?.as_ref() == Some(&first));
        assert!(!first.is_admitted(&directory)?);
        first.mark_admitted(&directory)?;
        first.mark_admitted(&directory)?;
        assert!(first.is_admitted(&directory)?);
        let foreign = request("one", &own, WorkId::new());
        assert!(foreign.is_admitted(&directory).is_err());
        assert!(foreign.mark_admitted(&directory).is_err());

        request("two", &other, WorkId::new()).persist(&directory)?;
        let listed = WorkRequest::list(&directory, &own, 8)?;
        assert!(listed.requests == [first]);
        assert!(!listed.truncated && !listed.damaged);
        assert!(WorkRequest::list(&directory, &own, 1)?.truncated);

        // A record under a foreign name is damage, not another request.
        let store = temp.path().join(REQUESTS);
        std::fs::rename(
            store.join(WorkRequest::file_name(&ContentDigest::of(b"one"))),
            store.join(WorkRequest::file_name(&ContentDigest::of(b"three"))),
        )?;
        assert!(WorkRequest::read(&directory, "three").is_err());
        let moved = WorkRequest::list(&directory, &own, 8)?;
        assert!(moved.requests.is_empty() && moved.damaged);
        // The work origins, which retirement reads strictly, were not touched.
        assert!(!temp.path().join(DIRECTORY).exists());
        Ok(())
    }
}

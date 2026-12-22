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
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow,
    read_dir_names, write_atomic_at_with_outcome,
};
use harw_protocol::uia::{AssistantInstanceKey, DefinitionRef};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaRecord},
};
use harw_types::{ContentDigest, SessionId, WorkId};
use serde::{Deserialize, Serialize};

const DIRECTORY: &str = "work-origins";
const LATEST: &str = "latest.json";
const MAX_RECORD_BYTES: u64 = 16 * 1024;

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
        })
    }

    pub(super) fn instance_id(&self) -> &str {
        self.instance.instance_id.as_str()
    }

    pub(super) fn require_workspace(&self, home: &Path, workspace: &Path) -> bool {
        self.version == 2
            && workspace_fingerprint(home, workspace).is_ok_and(|actual| self.workspace == actual)
    }

    fn exact_record(&self, record: &PersonalUiaRecord) -> bool {
        self.version == 2
            && self.same_instance(record)
            && self.definition == record.definition
            && self.config_revision == record.config_revision
            && record.model_route.as_ref() == Some(&self.route)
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
    let store = open_store(directory, true)?.ok_or(HostError::Revoked)?;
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
    let Some(store) = open_store(directory, false)? else {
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

pub(super) fn require_current(
    directory: &File,
    record: &PersonalUiaRecord,
    work: &WorkOrigin,
) -> Result<(), HostError> {
    let store = open_store(directory, false)?.ok_or(HostError::Revoked)?;
    if !work.exact_record(record)
        || read::<WorkOrigin>(&store, &work.file_name())?.as_ref() != Some(work)
    {
        return Err(HostError::Revoked);
    }
    Ok(())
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
    let store = open_store(directory, false)?.ok_or(HostError::Revoked)?;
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
    let store = open_store(directory, false)?.ok_or(HostError::Revoked)?;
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
/// [`require_current`] and [`require_job`] for that.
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
    let Some(store) = open_store(directory, false)? else {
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

fn open_store(parent: &File, create: bool) -> io::Result<Option<File>> {
    let path = Path::new(DIRECTORY);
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
        assert!(require_current(&directory, &changed, &work).is_err());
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

        // Past work of an older configuration stays visible, but it proves
        // nothing for a new effect.
        let mut changed = own.clone();
        changed.config_revision = NonZeroU64::MIN.checked_add(1).ok_or("revision")?;
        let past = linked_jobs(&directory, &changed, 8)?;
        assert_eq!(listed(&past), expected);
        assert!(require_current(&directory, &changed, &past.jobs[0].work).is_err());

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
}

//! The projects with their own memory, for owner devices. Reading needs the
//! device grant. Opening a conversation and starting an empty memory also need
//! its right to send messages. The host calls this under the shared catalog
//! lock, so nothing here may take the exclusive one. The rules of the projects
//! are in [`crate::personal_uia_project`].

use std::{
    collections::HashMap, num::NonZeroU64, os::fd::AsFd as _, path::Path, sync::Arc, time::Instant,
};

use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    project_memory::{MAX_ISOLATED_PROJECTS, ProjectId, ProjectMemoryState},
    uia::{
        ASSISTANT_REVIEW_SECS, AssistantCapability, AssistantInstanceRef,
        AssistantProjectAction as Action, AssistantProjectRefusal as Refusal,
        AssistantProjectReply as Reply, AssistantProjectRequest as Request,
        AssistantProjectResult as Outcome, AssistantProjectRow as Row,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority as _, AssistantNotebookWitness,
    AssistantProjectProvider, HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use jiff::{SignedDuration, Timestamp};
use zeroize::Zeroizing;

use super::Mount;
use crate::{
    personal_uia_grant::{require_delegate_owner, require_permanent_owner},
    personal_uia_project::{
        ProjectEntry, ProjectOutcome, ProjectRefusal, ProjectVisit, SharedProjects,
    },
    personal_uia_provision::{STORE, open_private},
    personal_uia_threads::Served,
    personal_uia_workbench::setup::{Source, identity},
};

/// The carrier also needs room for its own envelope.
const MAX_REPLY_BYTES: usize = MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096;
const MAX_LABEL_BYTES: usize = 256;

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);
type Shared = Result<Option<SharedProjects>, HostError>;

/// Without shared projects the feature stays hidden.
pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    if SharedProjects::current(mount.home, mount.remote_dir)?.is_none() {
        return Ok(());
    }
    let identity = identity(mount.remote)?;
    let mut instances = HashMap::new();
    for mounted in mount.instances {
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(mounted.instance_state.as_fd(), Path::new("grants"))?,
            mounted.instance.clone(),
            mount.membership.clone(),
        )?
        .with_floor(open_private(&mount.remote_dir.join(STORE).join("catalog"))?)?;
        let served = Served {
            source: Source {
                home: mount.home.to_owned(),
                remote: mount.remote_dir.to_owned(),
                profile: mount.profile_name.to_owned(),
                identity,
                instance: mounted.instance.clone(),
                directory: Arc::clone(&mounted.instance_state),
            },
            grants: Arc::new(grants),
        };
        if instances.insert(mounted.instance.clone(), served).is_some() {
            return Err(HostError::Revoked);
        }
    }
    mount.host.install_persistent_uia_project(Arc::new(Fleet {
        instances,
        catalog: Arc::clone(mount.catalog),
    }))
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Served>,
    catalog: Arc<PersonalUiaCatalog>,
}

impl AssistantProjectProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let served = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let visit = Visit {
            served: served.clone(),
            record: record.clone(),
            member: admission.member().clone(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        visit.execute(&self.catalog, request, attached)
    }
}

/// One device with its exact grant on one mounted instance.
struct Visit {
    served: Served,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.served.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, &self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, &self.member)
            .and_then(|()| require_permanent_owner(&source.remote, &self.member, self.expires_at))
            .map_err(|_| HostError::Revoked)
    }

    /// The host admits a device that may only read, so the right to send is
    /// read here.
    fn writable(&self) -> bool {
        let instance = &self.served.source.instance;
        let Ok(Some(grant)) = self.served.grants.current_grant(instance, &self.member) else {
            return false;
        };
        grant.revision == self.revision
            && grant.expires_at == self.expires_at
            && grant
                .capabilities
                .contains(&AssistantCapability::SendMessage)
    }

    fn shared(&self) -> Shared {
        let source = &self.served.source;
        SharedProjects::current(&source.home, &source.remote)
    }

    fn execute(
        self,
        catalog: &PersonalUiaCatalog,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != self.served.source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let started = Instant::now();
        let now = Timestamp::now();
        let until = now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let writable = self.writable();
        let live = || {
            attached() && self.current().is_ok() && self.writable() && fresh(started, now, until)
        };
        let desk = Desk {
            catalog,
            record: &self.record,
            member: &self.member,
            writable,
        };
        let result = desk.run(&request.action, || self.shared(), &live)?;
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            checked_at: now,
            expires_at: until,
            writable,
            result: result.clone(),
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&reply).map_err(|_| HostError::Revoked)?);
        if bytes.len() > MAX_REPLY_BYTES {
            return Err(HostError::Revoked);
        }
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if !attached() || self.current().is_err() || !fresh(started, now, until) {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            visit: self,
            result,
            writable,
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

/// One request. Its caller has checked the device and its grant, and `writable`
/// tells whether the grant may send messages.
struct Desk<'a> {
    catalog: &'a PersonalUiaCatalog,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    writable: bool,
}

impl Desk<'_> {
    /// `live` confirms the device, its right and the time directly before the
    /// first write. An error after that write stays an error, because a refusal
    /// would mean that nothing changed.
    fn run(
        &self,
        action: &Action,
        shared: impl FnOnce() -> Shared,
        live: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        if action.writes() && !self.writable {
            return Ok(Outcome::Protected {});
        }
        let shared = match shared() {
            Ok(shared) => shared,
            Err(HostError::Revoked) => return Err(HostError::Revoked),
            // Not known is not the same as nothing shared.
            Err(_) => return Ok(refused(Refusal::Unavailable)),
        };
        let Some(shared) = shared else {
            return Ok(match action {
                Action::List {} => Outcome::View { rows: Vec::new() },
                Action::Open { .. } | Action::StartEmpty { .. } => refused(Refusal::Unknown),
            });
        };
        let visit = shared.visit(self.record, self.member);
        match action {
            Action::List {} => match rows(&visit) {
                Ok(rows) if rows.len() > MAX_ISOLATED_PROJECTS => Ok(refused(Refusal::TooMany)),
                Ok(rows) => Ok(Outcome::View { rows }),
                Err(HostError::Revoked) => Err(HostError::Revoked),
                Err(_) => Ok(refused(Refusal::Unavailable)),
            },
            Action::Open { project_id } => match visit.open(self.catalog, project_id, live)? {
                ProjectOutcome::Ready(_) => {
                    let row = usable(&visit, project_id)?;
                    Ok(row.map_or_else(
                        || refused(Refusal::Unavailable),
                        |row| Outcome::Opened { row },
                    ))
                }
                ProjectOutcome::Conflict(revision) => Ok(Outcome::Conflict { revision }),
                ProjectOutcome::Refused(reason) => Ok(refused(refusal(reason))),
            },
            Action::StartEmpty {
                project_id,
                expected_revision,
            } => match visit.start_empty(project_id, *expected_revision, live)? {
                ProjectOutcome::Ready(entry) => {
                    let row = row(entry);
                    let started = row.state == ProjectMemoryState::Isolated
                        && row.revision > *expected_revision;
                    Ok(if started {
                        Outcome::Started { row }
                    } else {
                        refused(Refusal::Unavailable)
                    })
                }
                ProjectOutcome::Conflict(revision) => Ok(Outcome::Conflict { revision }),
                ProjectOutcome::Refused(reason) => Ok(refused(refusal(reason))),
            },
        }
    }
}

fn rows(visit: &ProjectVisit<'_>) -> Result<Vec<Row>, HostError> {
    Ok(visit.list()?.into_iter().map(row).collect())
}

/// The project as it is stored now, `None` if its memory cannot be used.
fn usable(visit: &ProjectVisit<'_>, project: &ProjectId) -> Result<Option<Row>, HostError> {
    Ok(rows(visit)?
        .into_iter()
        .find(|row| row.project_id == *project && row.state == ProjectMemoryState::Isolated))
}

fn row(entry: ProjectEntry) -> Row {
    Row {
        label: label(&entry.label, entry.project_id.as_str()),
        project_id: entry.project_id,
        part_id: entry.part_id,
        thread: entry.thread,
        revision: entry.revision,
        state: entry.state,
        settings: entry.settings,
    }
}

/// A folder can have a name that no device shows safely. One such name must not
/// hide the whole list.
fn label(name: &str, id: &str) -> String {
    let shown: String = name.chars().filter(|c| !hidden(*c)).collect();
    let shown = shown.trim();
    if (1..=MAX_LABEL_BYTES).contains(&shown.len()) {
        shown.to_owned()
    } else {
        id.to_owned()
    }
}

/// Control characters and those that change the direction of a text.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2066}'..='\u{206F}'
        )
}

fn refused(reason: Refusal) -> Outcome {
    Outcome::Refused { reason }
}

fn refusal(reason: ProjectRefusal) -> Refusal {
    match reason {
        ProjectRefusal::Unknown => Refusal::Unknown,
        ProjectRefusal::Locked => Refusal::Locked,
        ProjectRefusal::Deleting => Refusal::Deleting,
        ProjectRefusal::Deleted => Refusal::Deleted,
        ProjectRefusal::Unavailable => Refusal::Unavailable,
    }
}

struct Witness {
    visit: Visit,
    result: Outcome,
    writable: bool,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl Witness {
    fn holds(&self) -> Result<bool, HostError> {
        let visit = &self.visit;
        visit.current()?;
        Ok(visit.writable() == self.writable
            && self.unchanged()?
            && fresh(self.started, self.checked, self.until))
    }

    /// Whether every row in the reply still is what the host stores.
    fn unchanged(&self) -> Result<bool, HostError> {
        let now = || match self.visit.shared()? {
            Some(shared) => rows(&shared.visit(&self.visit.record, &self.visit.member)),
            None => Ok(Vec::new()),
        };
        Ok(match &self.result {
            Outcome::View { rows } => now()? == *rows,
            Outcome::Opened { row } | Outcome::Started { row } => now()?.contains(row),
            Outcome::Conflict { .. } | Outcome::Refused { .. } | Outcome::Protected {} => true,
        })
    }
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard keeps the device policy, membership and
        // grant store shared through the transmission.
        if !self.holds().map_err(|_| PortError::Revoked)? {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        personal_uia_project::tests::{Case, member, share},
        test_support::{TestError, TestResult, ctx},
    };

    fn desk<'a>(case: &'a Case, member: &'a VerifiedUserMembership, writable: bool) -> Desk<'a> {
        Desk {
            catalog: &case.catalog,
            record: &case.hosted.first,
            member,
            writable,
        }
    }

    fn one(result: Outcome) -> TestResult<Row> {
        match result {
            Outcome::View { mut rows } if rows.len() == 1 => Ok(rows.remove(0)),
            Outcome::Opened { row } | Outcome::Started { row } => Ok(row),
            _ => Err(TestError::Unexpected("no single row".into())),
        }
    }

    #[test]
    fn a_reader_sees_the_project_and_only_a_sender_opens_it() -> TestResult {
        let case = Case::new()?;
        share(&case.world.home)?;
        let shared = || SharedProjects::current(&case.world.home, &case.hosted.remote);
        let member = member(&case.hosted.first);
        let open = Action::Open {
            project_id: case.project_id()?,
        };
        let reader = desk(&case, &member, false);
        let run = |desk: &Desk<'_>, action: &Action, live: bool| {
            desk.run(action, shared, &|| live).map_err(ctx("request"))
        };
        let listed = one(run(&reader, &Action::List {}, false)?)?;
        assert!(listed.state == ProjectMemoryState::Isolated);

        // Without the right not even the settings are read.
        let unread = reader
            .run(&open, || Err(HostError::Revoked), &|| true)
            .map_err(ctx("protected"))?;
        assert!(matches!(unread, Outcome::Protected {}));

        let sender = desk(&case, &member, true);
        assert!(matches!(
            sender.run(&open, shared, &|| false),
            Err(HostError::Revoked)
        ));
        let opened = one(run(&sender, &open, true)?)?;
        assert!(opened == listed);
        assert!(one(run(&sender, &open, true)?)? == listed);
        assert!(one(run(&reader, &Action::List {}, true)?)? == listed);

        // The memory is in use, so there is nothing to start.
        let start = Action::StartEmpty {
            project_id: listed.project_id.clone(),
            expected_revision: listed.revision,
        };
        assert!(matches!(
            run(&sender, &start, true)?,
            Outcome::Refused {
                reason: Refusal::Unavailable
            }
        ));
        Ok(())
    }

    #[test]
    fn nothing_shared_differs_from_an_unreadable_setting() -> TestResult {
        let case = Case::new()?;
        let member = member(&case.hosted.first);
        let sender = desk(&case, &member, true);
        let open = Action::Open {
            project_id: case.project_id()?,
        };
        let run = |action: &Action, shared: Shared| {
            sender
                .run(action, || shared, &|| true)
                .map_err(ctx("request"))
        };
        assert!(matches!(
            run(&Action::List {}, Ok(None))?,
            Outcome::View { rows } if rows.is_empty()
        ));
        assert!(matches!(
            run(&open, Ok(None))?,
            Outcome::Refused {
                reason: Refusal::Unknown
            }
        ));
        for action in [Action::List {}, open] {
            let unreadable = Err(HostError::Storage("unreadable".into()));
            assert!(matches!(
                run(&action, unreadable)?,
                Outcome::Refused {
                    reason: Refusal::Unavailable
                }
            ));
        }
        Ok(())
    }

    #[test]
    fn a_name_that_no_device_shows_is_cleaned() {
        assert_eq!(label("Garden", "id"), "Garden");
        assert_eq!(label(" \u{202E}Gar\u{7}den\u{200F} ", "id"), "Garden");
        for name in ["", "  ", "\u{2066}\u{1}", &"x".repeat(MAX_LABEL_BYTES + 1)] {
            assert_eq!(label(name, "id"), "id");
        }
    }
}

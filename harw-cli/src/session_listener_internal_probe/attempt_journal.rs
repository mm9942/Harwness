//! Small per-attempt outbox / recipient receipt journal. Only commitments,
//! counters and typed dispositions persist here. Each side owns a separate
//! directory. This is neither a second job queue nor a shared agent mailbox.
use std::{
    collections::VecDeque,
    fs::File,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use harw_job_store::{RecordStore, StoreError};
use harw_protocol::internal_probe::runtime::{
    Event, MAX_EVENTS, MAX_GRANTS, Observation, Policy, Request, ResultBody, Stage,
};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

const MAX_SNAPSHOT: usize = 96 * 1024;
const RETAIN: usize = 32;
const CHECKPOINT: &str = "attempt_journal";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub(crate) policy: Policy,
    pub(crate) directory: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    scope: ContentDigest,
    rows: Vec<Observation>,
    events: VecDeque<Event>,
    through: u64,
}

fn identity(root: &Path) -> Option<(u64, u64)> {
    if !root.is_absolute() {
        return None;
    }
    let file = File::from(harw_fsutil::open_dir_nofollow(root).ok()?);
    harw_fsutil::ensure_owned_directory(&file).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.mode() & 0o077 == 0).then_some((metadata.dev(), metadata.ino()))
}

pub(crate) struct Journal {
    pub(crate) policy: Policy,
    pub(crate) scope: ContentDigest,
    pub(crate) directory: PathBuf,
    identity: (u64, u64),
    store: RecordStore<()>,
    name: &'static str,
    // Keep an independent high-water mark with the lease, outside the
    // operator-selectable journal directory. A missing or rolled-back
    // journal must never turn a delivered question into a new request.
    jobs: RecordStore<()>,
    job_root: PathBuf,
    jobs_identity: (u64, u64),
    checkpoint_key: String,
}

impl Journal {
    pub(crate) fn mount(
        manifest: Manifest,
        context: ContentDigest,
        origin: bool,
        job_root: &Path,
    ) -> Option<Self> {
        let scope = manifest.policy.bind(context)?;
        let jobs_identity = identity(job_root)?;
        let identity = identity(&manifest.directory)?;
        if identity == jobs_identity {
            return None;
        }
        let jobs = RecordStore::open_existing_ambient(job_root).ok()??;
        let store = RecordStore::create_ambient(&manifest.directory).ok()?;
        let checkpoint_key = ContentDigest::of(
            &serde_json::to_vec(&("harw.attempt.journal/v1", scope, origin)).ok()?,
        )
        .to_string();
        let journal = Self {
            policy: manifest.policy,
            scope,
            directory: manifest.directory,
            identity,
            store,
            name: if origin { "origin" } else { "recipient" },
            jobs,
            job_root: job_root.to_owned(),
            jobs_identity,
            checkpoint_key,
        };
        let key = journal.scope.to_string();
        let _claim_lock = journal.jobs.lock(&journal.checkpoint_key).ok()?;
        let _lock = journal.store.lock(&key).ok()?;
        if journal
            .store
            .read_sidecar(journal.name, &key)
            .ok()?
            .is_none()
        {
            if journal
                .jobs
                .read_sidecar(CHECKPOINT, &journal.checkpoint_key)
                .ok()?
                .is_some()
            {
                return None;
            }
            journal.save(
                &Snapshot {
                    scope,
                    rows: Vec::new(),
                    events: VecDeque::new(),
                    through: 0,
                },
                &|| true,
            )?;
        }
        journal.read()?;
        Some(journal)
    }

    pub(crate) fn current(&self) -> bool {
        identity(&self.directory) == Some(self.identity)
            && identity(&self.job_root) == Some(self.jobs_identity)
            && u64::try_from(jiff::Timestamp::now().as_millisecond())
                .is_ok_and(|now| now < self.policy.valid_until_ms.get())
    }

    fn read(&self) -> Option<Snapshot> {
        if !self.current() {
            return None;
        }
        let bytes = self
            .store
            .read_sidecar(self.name, &self.scope.to_string())
            .ok()??;
        let checkpoint = self
            .jobs
            .read_sidecar(CHECKPOINT, &self.checkpoint_key)
            .ok()??;
        if bytes.len() > MAX_SNAPSHOT
            || checkpoint.as_slice() != ContentDigest::of(&bytes).as_bytes()
        {
            return None;
        }
        let data: Snapshot = serde_json::from_slice(&bytes).ok()?;
        if data.scope != self.scope
            || data.events.len() > RETAIN
            || data.rows.len() > MAX_GRANTS
            || data.events.back().map_or(0, |event| event.cursor) != data.through
            || data.rows.iter().enumerate().any(|(i, row)| {
                data.rows[..i]
                    .iter()
                    .any(|prior| prior.operation == row.operation)
                    || !(0..self.policy.grants.len()).any(|index| {
                        self.policy
                            .request(self.scope, index, 0)
                            .is_some_and(|r| r.operation == row.operation)
                    })
            })
            || data.events.iter().enumerate().any(|(i, event)| {
                !data.rows.iter().any(|row| row.operation == event.operation)
                    || data.through.checked_sub((data.events.len() - 1 - i) as u64)
                        != Some(event.cursor)
            })
        {
            return None;
        }
        Some(data)
    }

    fn save(&self, data: &Snapshot, current: &dyn Fn() -> bool) -> Option<()> {
        let bytes = serde_json::to_vec(data).ok()?;
        if bytes.len() > MAX_SNAPSHOT {
            return None;
        }
        let guard = || {
            if current() && self.current() {
                Ok(())
            } else {
                Err(StoreError::Io(std::io::ErrorKind::PermissionDenied.into()))
            }
        };
        // Publish the snapshot before advancing its checkpoint. On an
        // interrupted commit readers refuse the mismatch. No effect or
        // response is released until both writes are durable.
        self.store
            .write_sidecar_checked(self.name, &self.scope.to_string(), &bytes, guard)
            .ok()?;
        self.jobs
            .write_sidecar_checked(
                CHECKPOINT,
                &self.checkpoint_key,
                ContentDigest::of(&bytes).as_bytes(),
                guard,
            )
            .ok()
    }

    pub(crate) fn lookup(&self, request: &Request) -> Option<Option<Observation>> {
        if !self.policy.admits(self.scope, request) {
            return None;
        }
        Some(
            self.read()?
                .rows
                .into_iter()
                .find(|row| row.operation == request.operation),
        )
    }

    pub(crate) fn page(&self, after: u64) -> Option<ResultBody> {
        let data = self.read()?;
        let first = data.events.front().map_or(1, |event| event.cursor);
        if after > data.through || after.saturating_add(1) < first {
            return Some(ResultBody::Gap {
                first_retained: first,
                through: data.through,
            });
        }
        let events = data
            .events
            .into_iter()
            .filter(|e| e.cursor > after)
            .take(MAX_EVENTS)
            .collect();
        Some(ResultBody::Events {
            through: data.through,
            events,
        })
    }

    pub(crate) fn archive_page(
        &self,
        request: &Request,
        page: &ResultBody,
        current: &dyn Fn() -> bool,
    ) -> Option<ContentDigest> {
        if self.name != "origin"
            || !matches!(page, ResultBody::Gap { .. } | ResultBody::Events { .. })
            || request.route != harw_protocol::internal_probe::runtime::Route::AgentEvents
            || self.lookup(request)??.stage != Stage::Queued
        {
            return None;
        }
        let bytes = serde_json::to_vec(page).ok()?;
        self.store
            .write_sidecar_checked("pages", &request.operation.to_string(), &bytes, || {
                if self.current() && current() {
                    Ok(())
                } else {
                    Err(StoreError::Io(std::io::ErrorKind::PermissionDenied.into()))
                }
            })
            .ok()?;
        Some(ContentDigest::of(&bytes))
    }

    /// Only the first successful reservation may perform an effect. An
    /// interrupted reservation requires an independently granted lookup.
    pub(crate) fn begin(
        &self,
        request: &Request,
        current: &dyn Fn() -> bool,
    ) -> Option<Observation> {
        let stage = if self.name == "origin" {
            Stage::Queued
        } else {
            Stage::Admitted
        };
        self.transition(request, observation(request, stage), current, true)
    }

    pub(crate) fn record(
        &self,
        request: &Request,
        row: Observation,
        current: &dyn Fn() -> bool,
    ) -> Option<Observation> {
        self.transition(request, row, current, false)
    }

    fn transition(
        &self,
        request: &Request,
        row: Observation,
        current: &dyn Fn() -> bool,
        new: bool,
    ) -> Option<Observation> {
        if !current()
            || !self.policy.admits(self.scope, request)
            || row.operation != request.operation
        {
            return None;
        }
        let _claim_lock = self.jobs.lock(&self.checkpoint_key).ok()?;
        let _lock = self.store.lock(&self.scope.to_string()).ok()?;
        let mut data = self.read()?;
        match data
            .rows
            .iter_mut()
            .find(|prior| prior.operation == row.operation)
        {
            Some(_) if new => return None,
            Some(prior) if *prior == row => return Some(row),
            Some(prior) if advances(prior, &row) => *prior = row.clone(),
            Some(_) => return None,
            None if new => data.rows.push(row.clone()),
            None => return None,
        }
        data.through = data.through.checked_add(1)?;
        data.events.push_back(Event {
            cursor: data.through,
            operation: row.operation,
            stage: row.stage,
        });
        if data.events.len() > RETAIN {
            data.events.pop_front();
        }
        self.save(&data, current)?;
        Some(row)
    }
}

fn advances(prior: &Observation, row: &Observation) -> bool {
    if prior
        .evidence
        .is_some_and(|digest| Some(digest) != row.evidence)
        || prior
            .work
            .as_ref()
            .is_some_and(|work| Some(work) != row.work.as_ref())
        || prior
            .choice
            .is_some_and(|choice| Some(choice) != row.choice)
    {
        return false;
    }
    use Stage::{Admitted, Consumed, Declined, Delivered, Expired, Queued, Uncertain};
    match prior.stage {
        Queued => row.stage != Queued,
        Admitted | Uncertain => matches!(
            row.stage,
            Delivered | Consumed | Declined | Expired | Uncertain
        ),
        Delivered => matches!(row.stage, Consumed | Expired | Declined),
        Consumed | Declined | Expired => false,
    }
}

pub(crate) fn observation(request: &Request, stage: Stage) -> Observation {
    Observation {
        operation: request.operation,
        stage,
        evidence: None,
        work: None,
        choice: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::internal_probe::runtime::Permit;
    use harw_types::{SessionId, WorkId};
    use std::{
        fs,
        num::{NonZeroU32, NonZeroU64},
        os::unix::fs::PermissionsExt as _,
    };
    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn mount(root: &Path, origin: bool) -> TestResult<Journal> {
        fs::create_dir_all(root)?;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let jobs = root.parent().ok_or("parent")?.join("jobs");
        fs::create_dir_all(&jobs)?;
        fs::set_permissions(&jobs, fs::Permissions::from_mode(0o700))?;
        let context = ContentDigest::of(b"tenant credentials");
        let policy = Policy {
            revision: NonZeroU64::MIN,
            context,
            lease_commitment: ContentDigest::of(b"lease"),
            runtime: None,
            root: SessionId::from_str("parent"),
            child: SessionId::from_str("child"),
            parent: SessionId::from_str("parent"),
            work_id: WorkId::from_str("job"),
            attempt: NonZeroU32::MIN,
            owner_epoch: NonZeroU64::MIN,
            valid_until_ms: NonZeroU64::MAX,
            grants: vec![
                Permit::AskParent {
                    question: "ready?".into(),
                    choices: vec!["yes".into(), "no".into()],
                },
                Permit::Reconcile {
                    subject: NonZeroU32::MIN,
                },
                Permit::ReadEvents { after: 0 },
            ],
        };
        Ok(Journal::mount(
            Manifest {
                policy,
                directory: root.to_owned(),
            },
            context,
            origin,
            &jobs,
        )
        .ok_or("mount")?)
    }

    #[test]
    fn lost_response_cannot_reopen_an_effect_after_restart() -> TestResult {
        let temp = tempfile::tempdir()?;
        let origin = temp.path().join("worker");
        let recipient = temp.path().join("parent");
        let outbound = mount(&origin, true)?;
        let command = outbound
            .policy
            .request(outbound.scope, 0, 0)
            .ok_or("request")?;
        assert_eq!(
            outbound.begin(&command, &|| true).ok_or("queue")?.stage,
            Stage::Queued
        );
        drop(outbound);
        let intake = mount(&recipient, false)?;
        assert_eq!(
            intake.begin(&command, &|| true).ok_or("admit")?.stage,
            Stage::Admitted
        );
        let delivered = observation(&command, Stage::Delivered);
        intake
            .record(&command, delivered, &|| true)
            .ok_or("deliver")?;
        let mut reply = observation(&command, Stage::Consumed);
        reply.choice = Some(1);
        intake
            .record(&command, reply.clone(), &|| true)
            .ok_or("consume")?;
        drop(intake);
        let intake = mount(&recipient, false)?;
        let outbound = mount(&origin, true)?;
        assert!(outbound.begin(&command, &|| true).is_none());
        assert!(intake.begin(&command, &|| true).is_none());
        assert_eq!(intake.lookup(&command), Some(Some(reply.clone())));
        outbound
            .record(&command, reply.clone(), &|| true)
            .ok_or("reconcile")?;
        reply.choice = Some(0);
        assert!(outbound.record(&command, reply, &|| true).is_none());
        assert!(
            matches!(intake.page(0), Some(ResultBody::Events { through: 3, events }) if events.len() == 3)
        );
        assert!(
            matches!(intake.page(3), Some(ResultBody::Events { through: 3, events }) if events.is_empty())
        );
        assert!(matches!(
            intake.page(4),
            Some(ResultBody::Gap {
                first_retained: 1,
                through: 3
            })
        ));
        Ok(())
    }

    #[test]
    fn withdrawal_and_directory_replacement_fence_a_retained_writer() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("worker");
        let outbound = mount(&root, true)?;
        let command = outbound
            .policy
            .request(outbound.scope, 0, 0)
            .ok_or("request")?;
        assert!(outbound.begin(&command, &|| false).is_none());
        assert_eq!(outbound.lookup(&command), Some(None));
        let changed = Request {
            operation: ContentDigest::of(b"other"),
            ..command
        };
        assert!(outbound.begin(&changed, &|| true).is_none());
        fs::rename(&root, temp.path().join("old"))?;
        assert!(mount(&root, true).is_err());
        assert!(!outbound.current());
        assert!(outbound.begin(&command, &|| true).is_none());
        Ok(())
    }

    #[test]
    fn replacing_a_snapshot_with_an_earlier_valid_version_blocks_replay() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("recipient");
        let journal = mount(&root, false)?;
        let command = journal
            .policy
            .request(journal.scope, 0, 0)
            .ok_or("request")?;
        let key = journal.scope.to_string();
        let empty = journal
            .store
            .read_sidecar(journal.name, &key)?
            .ok_or("empty snapshot")?;
        journal.begin(&command, &|| true).ok_or("admit")?;
        journal
            .record(&command, observation(&command, Stage::Delivered), &|| true)
            .ok_or("delivery")?;
        journal.store.write_sidecar(journal.name, &key, &empty)?;
        assert!(journal.lookup(&command).is_none());
        assert!(journal.begin(&command, &|| true).is_none());
        drop(journal);
        assert!(mount(&root, false).is_err());
        Ok(())
    }
}

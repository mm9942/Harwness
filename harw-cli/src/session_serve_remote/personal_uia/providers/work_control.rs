//! Serves starting, stopping, pausing, resuming and steering the work of the
//! mounted instances. The host admits a review with the conversation right, so
//! this provider additionally proves the right to observe activity before it
//! reads any source, and exactly the right to the change around its effect.
//!
//! A visit runs inside a delivery that holds the device policy, the membership
//! and the grant store shared. Take no exclusive lock on them here, publish
//! nothing and open no [`Target`]: that needs the key service, so a separate
//! thread does it.

use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Instant,
};

use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_REVIEW_SECS, AssistantCapability, AssistantInstanceRef,
        AssistantWorkChange as Change, AssistantWorkControlAction as Action,
        AssistantWorkControlReply as Reply, AssistantWorkControlRequest as Request,
        AssistantWorkControlResult as Outcome, AssistantWorkControlTarget,
        AssistantWorkOperation as Operation, AssistantWorkOutcome as Effect, AssistantWorkReceipt,
        AssistantWorkRights,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority, AssistantNotebookWitness,
    AssistantWorkControlProvider, HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::{PersonalUiaGrantStore, WorkControlGrant, WorkRight, WorkStart},
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use self::receipts::{Job, Phase as Recorded, Receipts, Stored};
use super::{Mount, MountedInstance};
#[cfg(feature = "onion-internal-probe")]
use crate::personal_uia_team::peer;
use crate::{
    admin::{audit, membership::Registry},
    personal_uia_capabilities::activity::{
        control::{Act, Attempt, Past, Phase, Work},
        list::{self, WorkSources, WorkTarget},
    },
    personal_uia_grant::{Target, grant_inventory, require_delegate_owner},
    personal_uia_tasks::{
        self, Admission, MessageSource, TaskReceipt, TaskSpec, TaskState, WorkRequest,
        starting_session,
    },
    personal_uia_workbench::setup::{Source, identity},
};

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

/// Requests examined to learn whether a restarted host has work to continue.
const MAX_RECOVERED: usize = 4096;

struct Mounted {
    instance: MountedInstance,
    source: Source,
    grants: PersonalUiaGrantStore,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Mounted>,
    jobs: JobStore,
    catalog: Arc<PersonalUiaCatalog>,
    membership: Arc<Registry>,
    targets: Arc<Targets>,
    /// One change of existing work at a time, so that a receipt read during a
    /// change waits for its record.
    turn: Mutex<()>,
    /// Requests that start or change work right now.
    starting: Mutex<HashSet<ContentDigest>>,
}

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let targets = Arc::new(Targets::default());
    let mut instances = HashMap::new();
    for mounted in mount.instances {
        let source = Source {
            home: mount.home.to_owned(),
            remote: mount.remote_dir.to_owned(),
            profile: mount.profile_name.to_owned(),
            identity,
            instance: mounted.instance.clone(),
            directory: Arc::clone(&mounted.instance_state),
        };
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(mounted.instance_state.as_fd(), Path::new("grants"))?,
            mounted.instance.clone(),
            mount.membership.clone(),
        )?
        .with_floor(crate::personal_uia_provision::open_private(
            &mount
                .remote_dir
                .join(crate::personal_uia_provision::STORE)
                .join("catalog"),
        )?)?;
        let entry = Mounted {
            instance: mounted.clone(),
            source,
            grants,
        };
        if instances.insert(mounted.instance.clone(), entry).is_some() {
            return Err(HostError::Revoked);
        }
    }
    let recoveries: Vec<_> = instances
        .values()
        .map(|mounted| Recovery {
            source: mounted.source.clone(),
            record: mounted.instance.record.clone(),
            membership: Arc::clone(mount.membership),
            targets: Arc::clone(&targets),
        })
        .collect();
    mount
        .host
        .install_persistent_uia_work_control(Arc::new(Fleet {
            instances,
            jobs: JobStore::new(mount.profile),
            catalog: Arc::clone(mount.catalog),
            membership: Arc::clone(mount.membership),
            targets,
            turn: Mutex::default(),
            starting: Mutex::default(),
        }))?;
    for recovery in recoveries {
        recovery.spawn();
    }
    Ok(())
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Slot {
    Opening,
    Open(Arc<Target>),
}

/// Verified targets of the devices which start work, by instance and device.
#[derive(Default)]
struct Targets(Mutex<HashMap<(String, String), Slot>>);

fn slot_key(source: &Source, device: &DeviceId) -> (String, String) {
    (
        source.instance.key.instance_id.as_str().to_owned(),
        device.as_str().to_owned(),
    )
}

impl Targets {
    /// None while the target is opened, also after its record or device
    /// changed. The caller answers with `Busy` and never waits.
    fn current(
        self: &Arc<Self>,
        source: &Source,
        member: &VerifiedUserMembership,
        record: &PersonalUiaRecord,
    ) -> Option<Arc<Target>> {
        let key = slot_key(source, &member.device);
        {
            let mut slots = locked(&self.0);
            match slots.get(&key) {
                Some(Slot::Open(target))
                    if target.member() == member && target.record() == record =>
                {
                    return Some(Arc::clone(target));
                }
                Some(Slot::Opening) => return None,
                Some(Slot::Open(_)) | None => {}
            }
            slots.insert(key.clone(), Slot::Opening);
        }
        let targets = Arc::clone(self);
        let (source, device) = (source.clone(), member.device.clone());
        let opening = key.clone();
        let spawned = thread("harw-work-control-target", move || {
            match open(&source, &device) {
                Ok(target) => targets.keep(opening, target),
                Err(()) => {
                    locked(&targets.0).remove(&opening);
                    tracing::warn!("work_control.target_unavailable");
                }
            }
        });
        if !spawned {
            locked(&self.0).remove(&key);
        }
        None
    }

    fn keep(&self, key: (String, String), target: Arc<Target>) {
        locked(&self.0).insert(key, Slot::Open(target));
    }
}

fn thread(name: &str, run: impl FnOnce() + Send + 'static) -> bool {
    match std::thread::Builder::new().name(name.to_owned()).spawn(run) {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(error = ?error.kind(), "work_control.thread_not_started");
            false
        }
    }
}

/// Reads the public key of the host over its key service, so it runs on its
/// own thread and holds no lock.
fn open(source: &Source, device: &DeviceId) -> Result<Arc<Target>, ()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ())?;
    let instance = source.instance.key.instance_id.as_str();
    runtime
        .block_on(Target::open(&source.home, device, Some(instance)))
        .map(Arc::new)
        .map_err(|_| ())
}

/// Work of messages that a stopped host left unfinished.
struct Recovery {
    source: Source,
    record: PersonalUiaRecord,
    membership: Arc<Registry>,
    targets: Arc<Targets>,
}

impl Recovery {
    fn spawn(self) {
        thread("harw-work-control-recovery", move || {
            #[cfg(feature = "onion-internal-probe")]
            peer::resume(
                &self.source.home,
                &self.source.profile,
                &self.source.remote,
                &self.source.instance.key,
            );
            if self.run().is_err() {
                tracing::warn!("work_control.recovery_incomplete");
            }
        });
    }

    fn run(&self) -> Result<(), HostError> {
        let known = WorkRequest::list(&self.source.directory, &self.record, MAX_RECOVERED)?;
        if known.requests.is_empty() && !known.damaged && !known.truncated {
            return Ok(());
        }
        let open_grants = || open_dir_at(self.source.directory.as_fd(), Path::new("grants"));
        let instance = &self.source.instance;
        let store = PersonalUiaGrantStore::from_maintenance_directory(
            open_grants()?,
            instance.key.clone(),
            instance.coordinator.node.clone(),
            instance.coordinator.key_fingerprint,
            self.membership.clone(),
        )?
        .with_floor(crate::personal_uia_provision::open_private(
            &self
                .source
                .remote
                .join(crate::personal_uia_provision::STORE)
                .join("catalog"),
        )?)?;
        let mut complete = true;
        for (device, grant, _) in grant_inventory(&open_grants()?, &store)? {
            if grant.revoked || Timestamp::now() >= grant.expires_at {
                continue;
            }
            let Ok(target) = open(&self.source, &device) else {
                complete = false;
                continue;
            };
            personal_uia_tasks::recover(&target);
            self.targets.keep(slot_key(&self.source, &device), target);
        }
        complete.then_some(()).ok_or(HostError::Revoked)
    }
}

impl AssistantWorkControlProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let mounted = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != mounted.source.instance
            || request.grant_revision != admission.grant_revision()
            || request.definition != record.definition
            || request.config_revision != record.config_revision
        {
            return Err(HostError::Revoked);
        }
        let visit = Visit {
            fleet: self,
            mounted,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
            attached,
        };
        observed(
            &mounted.grants,
            &mounted.source.instance,
            visit.member,
            visit.revision,
            visit.expires_at,
            || visit.answer(request),
        )
    }
}

/// Run `read` only for a device that may observe activity right now. Every
/// refusal looks the same to the device.
fn observed<T>(
    grants: &dyn AssistantGrantAuthority,
    instance: &AssistantInstanceRef,
    member: &VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    read: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    grants
        .with_current_delivery(
            instance,
            member,
            revision,
            expires_at,
            AssistantCapability::ObserveActivity,
            &mut || Ok(()),
        )
        .map_err(|error| match error {
            HostError::Busy(_) => error,
            _ => HostError::Denied("Personal UIA work is unavailable".into()),
        })?;
    read()
}

fn rights(grant: &WorkControlGrant) -> AssistantWorkRights {
    AssistantWorkRights {
        admit: grant.permits(WorkRight::Start),
        cancel: grant.permits(WorkRight::Cancel),
        steer: grant.permits(WorkRight::Steer),
    }
}

/// The directory for new work. Without a name there must be exactly one.
fn chosen<'a>(start: &'a [WorkStart], name: Option<&str>) -> Option<&'a WorkStart> {
    match (name, start) {
        (Some(name), _) => start.iter().find(|entry| entry.name == name),
        (None, [only]) => Some(only),
        (None, _) => None,
    }
}

/// The job, the lowest accepted revision and the lease epoch of a change.
fn selected(change: &Change) -> Option<(&str, u64, u64)> {
    match change {
        Change::Admit { .. } => None,
        Change::Cancel {
            work,
            expected,
            lease_epoch,
        }
        | Change::Steer {
            work,
            expected,
            lease_epoch,
            ..
        }
        | Change::Pause {
            work,
            expected,
            lease_epoch,
        }
        | Change::Resume {
            work,
            expected,
            lease_epoch,
        } => Some((work, *expected, *lease_epoch)),
    }
}

/// One job as the device sees it, with the facts that stay on this host.
struct Seen {
    target: AssistantWorkControlTarget,
    /// None if nothing here controls this kind of work.
    job: Option<Job>,
    phase: Option<Phase>,
    origin: Option<DeviceId>,
}

impl Seen {
    fn allows(&self, change: &Change) -> bool {
        let target = &self.target;
        let possible = match change.operation() {
            Operation::Admit => false,
            Operation::Cancel => target.can_cancel,
            Operation::Steer => target.can_steer,
            Operation::Pause => target.can_pause,
            Operation::Resume => target.can_resume,
        };
        possible
            && selected(change).is_some_and(|(work, expected, lease_epoch)| {
                target.work == work
                    && target.revision >= expected
                    && target.lease_epoch == lease_epoch
            })
    }
}

/// What a preview binds before its deadline is known.
struct Proposed {
    phase: Option<Phase>,
    target: Option<AssistantWorkControlTarget>,
    workspace: Option<String>,
}

enum Answer {
    Known(Outcome),
    Review(Proposed),
}

struct Visit<'a> {
    fleet: &'a Fleet,
    mounted: &'a Mounted,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    attached: &'a dyn Fn() -> bool,
}

/// The parts of one `Apply` request.
struct Order<'a> {
    request_id: &'a str,
    request: ContentDigest,
    change: &'a Change,
    review: &'a str,
    review_until: Timestamp,
}

impl Visit<'_> {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.mounted.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || self.record.canonical_session != self.mounted.instance.record.canonical_session
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        self.mounted.instance.require_pinned_directory()?;
        source.current()
    }

    fn owner(&self) -> Result<(), HostError> {
        require_delegate_owner(&self.mounted.source.remote, self.member)
    }

    /// Rights over work belong only to an approving device of the owner.
    fn grant(&self) -> Result<WorkControlGrant, HostError> {
        if self.owner().is_err() {
            return Ok(WorkControlGrant::default());
        }
        self.mounted
            .grants
            .work_control(self.member, self.revision, self.expires_at, self.record)
    }

    fn receipts(&self) -> Receipts<'_> {
        Receipts::new(&self.mounted.source.directory)
    }

    /// Everything that needs the opened device waits for it outside.
    fn target(&self) -> Result<Arc<Target>, HostError> {
        self.fleet
            .targets
            .current(&self.mounted.source, self.member, self.record)
            .ok_or_else(|| HostError::Busy("Work is being prepared. Try again.".into()))
    }

    fn work<T>(&self, run: impl FnOnce(&Work<'_>) -> T) -> T {
        run(&Work {
            directory: &self.mounted.source.directory,
            record: self.record,
            jobs: &self.fleet.jobs,
            member: &|device| {
                self.fleet
                    .membership
                    .owner_provisioning_membership(device)
                    .map_err(|_| HostError::NotFound)
            },
        })
    }

    fn binding(&self) -> ReviewBinding<'_> {
        ReviewBinding {
            instance: &self.mounted.source.instance,
            member: self.member,
            grant_revision: self.revision,
            config_revision: self.record.config_revision,
        }
    }

    fn answer(&self, request: &Request) -> Result<Projection, HostError> {
        self.current()?;
        let started = Instant::now();
        let opened = Timestamp::now();
        let grant = self.grant()?;
        let rights = rights(&grant);
        let found = match &request.action {
            Action::Inspect { work: None } => {
                if rights.admit {
                    // Opens the device early. Starting work needs it later.
                    drop(self.target());
                }
                Answer::Known(Outcome::View {
                    target: None,
                    workspaces: grant.start.iter().map(|entry| entry.name.clone()).collect(),
                })
            }
            Action::Inspect { work: Some(work) } => Answer::Known(Outcome::View {
                target: Some(Box::new(self.look(work, rights)?.target)),
                workspaces: Vec::new(),
            }),
            Action::Preview { change } if !rights.permits(change.operation()) => {
                Answer::Known(Outcome::Protected)
            }
            Action::Preview { change } => self.preview(change, &grant)?,
            Action::Apply {
                request_id,
                change,
                review,
                review_until,
            } => {
                let outcome = if rights.permits(change.operation()) {
                    self.apply(
                        &Order {
                            request_id,
                            request: ContentDigest::of(request_id.as_bytes()),
                            change,
                            review,
                            review_until: *review_until,
                        },
                        &grant,
                    )
                } else {
                    Ok(Outcome::Protected)
                };
                self.audit(change.operation(), &outcome);
                Answer::Known(outcome?)
            }
            Action::Receipt { request_id } => Answer::Known(self.receipt(request_id)?),
        };
        let checked = Timestamp::now();
        let until = checked
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let result = match (found, &request.action) {
            (Answer::Known(result), _) => result,
            (Answer::Review(proposed), Action::Preview { change }) => Outcome::Review {
                review: review(&self.binding(), change, proposed.phase, until)?
                    .to_hex()
                    .to_string(),
                review_until: until,
                target: proposed.target.map(Box::new),
                workspace: proposed.workspace,
            },
            (Answer::Review(_), _) => return Err(HostError::Revoked),
        };
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            checked_at: checked,
            expires_at: until,
            rights,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        // The clock may not have moved back while the sources were read.
        if opened > checked
            || !(self.attached)()
            || self.current().is_err()
            || !fresh(started, checked, until)
        {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: self.mounted.source.clone(),
            record: self.record.clone(),
            controller: (rights != AssistantWorkRights::default()).then(|| self.member.clone()),
            started,
            checked,
            until,
        };
        Ok((reply, Box::new(witness)))
    }

    /// Resolve the opaque handle among the work of this assistant and read
    /// what is possible with it right now.
    fn look(&self, work: &str, rights: AssistantWorkRights) -> Result<Seen, HostError> {
        let input = WorkSources {
            source: &self.mounted.source,
            record: self.record,
            member: self.member,
            grant_revision: self.revision,
            grant_expires_at: self.expires_at,
            instance_dir: &self.mounted.instance.directory,
            jobs: &self.fleet.jobs,
            new_work_paused: self
                .fleet
                .catalog
                .work_intake(self.record)
                .ok()
                .map(|intake| intake.paused),
        };
        let found = list::collect(&input, Timestamp::now(), self.attached)?;
        let item = list::resolve(&found.items, work)?;
        let row = &item.row;
        let mut target = AssistantWorkControlTarget {
            work: row.work.clone(),
            kind: row.kind,
            title: row.title.clone(),
            state: row.state,
            revision: row.revision,
            lease_epoch: row.attempt.map_or(0, u64::from),
            can_cancel: false,
            can_steer: false,
            can_pause: false,
            can_resume: false,
        };
        let (job, stand) = match &item.target {
            WorkTarget::Driver { job } => (
                Job::Driver { job: job.clone() },
                self.work(|work| work.driver(job))?,
            ),
            WorkTarget::Cycle { trigger, job } => (
                Job::Cycle {
                    trigger: trigger.clone(),
                    job: job.clone(),
                },
                self.work(|work| work.cycle(job))?,
            ),
            #[cfg(feature = "onion-internal-probe")]
            WorkTarget::Peer { work } => {
                let source = &self.mounted.source;
                let started = peer::stoppable(&source.remote, &source.instance.key, work)?;
                target.can_cancel = rights.cancel && started.is_some();
                return Ok(Seen {
                    target,
                    job: Some(Job::Peer { work: work.clone() }),
                    phase: started.map(|started| {
                        if started {
                            Phase::Running
                        } else {
                            Phase::Ready
                        }
                    }),
                    origin: None,
                });
            }
            // Shown, but controlled elsewhere or not at all.
            _ => {
                return Ok(Seen {
                    target,
                    job: None,
                    phase: None,
                    origin: None,
                });
            }
        };
        target.state = stand.state.into();
        target.revision = stand.revision;
        target.lease_epoch = stand.lease_epoch;
        target.can_cancel = rights.cancel && stand.can_cancel;
        target.can_steer = rights.steer && stand.can_steer;
        target.can_pause = rights.steer && stand.can_pause;
        target.can_resume = rights.steer && stand.can_resume;
        Ok(Seen {
            target,
            job: Some(job),
            phase: stand.phase,
            origin: stand.origin,
        })
    }

    /// Whether new work may start from this conversation, None for the main one.
    /// An unreadable list means no.
    fn starts_from(&self, thread: Option<&str>) -> bool {
        starting_session(&self.mounted.source.directory, self.record, thread).is_ok()
    }

    fn preview(&self, change: &Change, grant: &WorkControlGrant) -> Result<Answer, HostError> {
        if let Change::Admit {
            thread, workspace, ..
        } = change
        {
            let start = chosen(&grant.start, workspace.as_deref())
                .filter(|_| self.starts_from(thread.as_deref()));
            let Some(start) = start else {
                return Ok(Answer::Known(Outcome::Protected));
            };
            self.fleet.catalog.require_new_work(self.record)?;
            // The confirmed start must not fail only because it was too early.
            drop(self.target()?);
            return Ok(Answer::Review(Proposed {
                phase: None,
                target: None,
                workspace: Some(start.name.clone()),
            }));
        }
        let (work, _, _) = selected(change).ok_or(HostError::Revoked)?;
        let seen = self.look(work, rights(grant))?;
        if !seen.allows(change) {
            return Ok(Answer::Known(Outcome::Conflict));
        }
        #[cfg(feature = "onion-internal-probe")]
        if matches!(seen.job, Some(Job::Peer { .. })) {
            // The confirmed stop must not fail only because it was too early.
            drop(self.target()?);
        }
        Ok(Answer::Review(Proposed {
            phase: seen.phase,
            target: Some(seen.target),
            workspace: None,
        }))
    }

    /// A stored receipt is answered first, also after the review ended. Only a
    /// request without one can act.
    fn apply(&self, order: &Order<'_>, grant: &WorkControlGrant) -> Result<Outcome, HostError> {
        if let Change::Admit { .. } = order.change {
            return self.admit(order, grant);
        }
        let _turn = locked(&self.fleet.turn);
        let receipts = self.receipts();
        if let Some(stored) = receipts.read(&order.request)? {
            return self.replayed(order, &stored);
        }
        // A start with the same request ID has no record at first. The mark
        // also keeps such a start out until this change has its receipt.
        let Ok(_starting) = Starting::enter(&self.fleet.starting, order.request) else {
            return Ok(Outcome::Conflict);
        };
        if WorkRequest::read(&self.mounted.source.directory, order.request_id)?.is_some() {
            return Ok(Outcome::Conflict);
        }
        let Some(phase) = confirmed(&self.binding(), order, &Phase::ALL)? else {
            return Ok(Outcome::Protected);
        };
        let (work, _, lease_epoch) = selected(order.change).ok_or(HostError::Revoked)?;
        let seen = self.look(work, rights(grant))?;
        let (Some(job), true) = (
            &seen.job,
            seen.phase == Some(phase) && seen.allows(order.change),
        ) else {
            return Ok(Outcome::Conflict);
        };
        let mut stored = Stored::new(
            order.request,
            self.member,
            order.change.operation(),
            changed(order.change)?,
            seen.target.work.clone(),
            job.clone(),
            lease_epoch,
        );
        let right = match order.change.operation() {
            Operation::Cancel => WorkRight::Cancel,
            _ => WorkRight::Steer,
        };
        // Only this can be busy, so it comes before the receipt.
        #[cfg(feature = "onion-internal-probe")]
        let target = match job {
            Job::Peer { .. } => Some(self.target()?),
            _ => None,
        };
        let mut done = None;
        let allowed = self.with_right(right, order, &mut || {
            receipts.create(&stored)?;
            #[cfg(feature = "onion-internal-probe")]
            if let (Change::Cancel { .. }, Job::Peer { work }, Some(target)) =
                (order.change, job, &target)
            {
                done = Some(self.stop_peer(target, work));
                return Ok(());
            }
            done = Some(self.act(
                order.change,
                job,
                Attempt { phase, lease_epoch },
                order.request,
            ));
            Ok(())
        });
        // Without an act the right, the review or the receipt was missing.
        let Some(act) = done else {
            return Err(allowed.err().unwrap_or(HostError::Revoked));
        };
        let settled = match act {
            Act::Accepted => receipts.settle(&mut stored, Recorded::Accepted),
            Act::Refused => receipts.settle(&mut stored, Recorded::Refused),
            Act::Unknown => Ok(()),
        };
        if settled.is_err() {
            tracing::warn!("work_control.receipt_not_settled");
        }
        if act == Act::Refused {
            return Ok(Outcome::Conflict);
        }
        if act == Act::Accepted
            && matches!(order.change, Change::Resume { .. })
            && let Some(origin) = seen.origin
        {
            self.restart(origin, job.id().clone());
        }
        self.shown(order.request_id, &stored, false)
    }

    /// Run one effect while the confirmed review and exactly `right` are
    /// current.
    fn with_right(
        &self,
        right: WorkRight,
        order: &Order<'_>,
        effect: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !(self.attached)() || Timestamp::now() >= order.review_until {
            return Err(HostError::Revoked);
        }
        self.owner()?;
        self.current()?;
        self.mounted.grants.with_current_work_right(
            self.member,
            self.revision,
            self.expires_at,
            self.record,
            right,
            effect,
        )
    }

    fn act(&self, change: &Change, job: &Job, attempt: Attempt, request: ContentDigest) -> Act {
        self.work(|work| match (change, job) {
            (Change::Cancel { .. }, Job::Driver { job }) => {
                work.stop(job, attempt, self.expires_at, &request)
            }
            (Change::Cancel { .. }, Job::Cycle { trigger, job }) => work.stop_cycle(
                &self.mounted.instance.directory,
                trigger,
                job,
                attempt,
                &request,
            ),
            (Change::Pause { .. }, Job::Driver { job }) => work.pause(job, attempt, request),
            (Change::Resume { .. }, Job::Driver { job }) => work.resume(job, attempt),
            (Change::Steer { text, .. }, Job::Driver { job }) => {
                work.steer(job, attempt, request, text)
            }
            _ => Act::Refused,
        })
    }

    /// The other gateway answers later, so this only records and sends the stop.
    #[cfg(feature = "onion-internal-probe")]
    fn stop_peer(&self, target: &Target, work: &WorkId) -> Act {
        let epoch = self.mounted.source.instance.coordinator.epoch;
        match peer::stop(target, epoch, work) {
            Ok(()) => Act::Accepted,
            // Nothing was written.
            Err(HostError::Revoked) => Act::Refused,
            Err(_) => Act::Unknown,
        }
    }

    /// The waiting worker continues by itself. If it is gone, only the device
    /// that asked for the work can start it again.
    fn restart(&self, origin: DeviceId, work: WorkId) {
        let source = self.mounted.source.clone();
        thread("harw-work-control-restart", move || {
            let started = open(&source, &origin)
                .is_ok_and(|target| personal_uia_tasks::restart(&target, &work).is_ok());
            if !started {
                tracing::warn!("work_control.worker_not_restarted");
            }
        });
    }

    fn replayed(&self, order: &Order<'_>, stored: &Stored) -> Result<Outcome, HostError> {
        if !stored.repeats(
            self.member,
            order.change.operation(),
            changed(order.change)?,
        ) || stored.phase() == Recorded::Refused
        {
            return Ok(Outcome::Conflict);
        }
        self.shown(order.request_id, stored, true)
    }

    /// The receipt with what became of the change until now.
    fn shown(&self, request_id: &str, stored: &Stored, replay: bool) -> Result<Outcome, HostError> {
        #[cfg(feature = "onion-internal-probe")]
        let known = match stored.job() {
            Job::Peer { work } => {
                let source = &self.mounted.source;
                let outcome = peer::stop_outcome(&source.remote, &source.instance.key, work)?;
                // The revision on the other gateway is not known here.
                Some((outcome, None))
            }
            _ => None,
        };
        #[cfg(not(feature = "onion-internal-probe"))]
        let known: Option<(Effect, Option<u64>)> = None;
        let (outcome, revision) = match known {
            Some(known) => known,
            None => self.work(|work| {
                work.outcome(&Past {
                    operation: stored.operation(),
                    work: stored.job().id(),
                    cycle: matches!(stored.job(), Job::Cycle { .. }),
                    lease_epoch: stored.lease_epoch(),
                    request: stored.request(),
                    accepted: stored.phase() == Recorded::Accepted,
                })
            })?,
        };
        Ok(Outcome::Receipt {
            receipt: Box::new(AssistantWorkReceipt {
                request_id: request_id.to_owned(),
                operation: stored.operation(),
                work: stored.work().to_owned(),
                outcome,
                revision,
                recorded_at: stored.recorded_at(),
                replay,
            }),
        })
    }

    /// Started work has its own durable record, which also decides about a
    /// repeated request.
    fn admit(&self, order: &Order<'_>, grant: &WorkControlGrant) -> Result<Outcome, HostError> {
        let Change::Admit {
            source,
            source_digest,
            thread,
            objective,
            workspace,
        } = order.change
        else {
            return Ok(Outcome::Protected);
        };
        let Some(start) = chosen(&grant.start, workspace.as_deref()) else {
            return Ok(Outcome::Protected);
        };
        let receipts = self.receipts();
        if receipts.read(&order.request)?.is_some() {
            return Ok(Outcome::Conflict);
        }
        // An archived conversation starts nothing new, but its earlier request
        // still has its answer.
        if !reviewed(&self.binding(), order, None)?
            || !timely(Timestamp::now(), order.review_until)
            || !self.starts_from(thread.as_deref())
        {
            let known = WorkRequest::read(&self.mounted.source.directory, order.request_id)?;
            return if known.is_some_and(|known| {
                let content = &known.content;
                content.thread == *thread
                    && content.source == *source
                    && content.source_digest == *source_digest
                    && content.objective == ContentDigest::of(objective.as_bytes())
                    && Path::new(&content.workspace) == start.path
            }) {
                self.admitted(order.request_id)
                    .map(|receipt| receipt.unwrap_or(Outcome::Conflict))
            } else {
                Ok(Outcome::Protected)
            };
        }
        let target = self.target()?;
        let _starting = Starting::enter(&self.fleet.starting, order.request)?;
        let admission = personal_uia_tasks::admit(
            &target,
            &MessageSource {
                message: source.clone(),
                digest: *source_digest,
                thread: thread.clone(),
            },
            &TaskSpec {
                objective: objective.clone(),
                workspace: start.path.clone(),
            },
            order.request_id,
            &|effect| {
                self.with_right(WorkRight::Start, order, &mut || {
                    // One request ID never stands for two operations.
                    if self.receipts().read(&order.request)?.is_some() {
                        return Err(HostError::Revoked);
                    }
                    effect()
                })
            },
        )?;
        match admission {
            Admission::Receipt(receipt) => self.task(receipt),
            Admission::Conflict => Ok(Outcome::Conflict),
        }
    }

    fn admitted(&self, request_id: &str) -> Result<Option<Outcome>, HostError> {
        let target = self.target()?;
        personal_uia_tasks::receipt(&target, request_id)?
            .map(|receipt| self.task(receipt))
            .transpose()
    }

    fn task(&self, receipt: TaskReceipt) -> Result<Outcome, HostError> {
        Ok(Outcome::Receipt {
            receipt: Box::new(AssistantWorkReceipt {
                request_id: receipt.request_id,
                operation: Operation::Admit,
                work: WorkTarget::Driver { job: receipt.work }.handle(&self.record.instance)?,
                outcome: match receipt.state {
                    TaskState::Admitted => Effect::Admitted,
                    TaskState::Unconfirmed => Effect::Unconfirmed,
                },
                revision: receipt.revision,
                recorded_at: receipt.recorded_at,
                replay: receipt.replay,
            }),
        })
    }

    /// Reads only. A request of another device looks like an unknown one.
    fn receipt(&self, request_id: &str) -> Result<Outcome, HostError> {
        let request = ContentDigest::of(request_id.as_bytes());
        let _turn = locked(&self.fleet.turn);
        if let Some(stored) = self.receipts().read(&request)? {
            return if stored.belongs_to(self.member) && stored.phase() != Recorded::Refused {
                self.shown(request_id, &stored, true)
            } else {
                Ok(Outcome::NoReceipt)
            };
        }
        // A start that still runs can act, so its records prove nothing yet.
        if locked(&self.fleet.starting).contains(&request) {
            return Err(HostError::Busy("The work is being started.".into()));
        }
        if WorkRequest::read(&self.mounted.source.directory, request_id)?.is_none() {
            return Ok(Outcome::NoReceipt);
        }
        Ok(self.admitted(request_id)?.unwrap_or(Outcome::NoReceipt))
    }

    /// One entry for each attempt, without a job, text, device or digest.
    fn audit(&self, operation: Operation, outcome: &Result<Outcome, HostError>) {
        let name = match outcome {
            Ok(Outcome::Receipt { receipt }) => json!(receipt.outcome),
            Ok(Outcome::Conflict) => json!("conflict"),
            Ok(Outcome::Protected) => json!("protected"),
            Ok(_) | Err(_) => json!("failed"),
        };
        audit::record(
            &self.mounted.source.home,
            "assistant_work_control",
            "remote",
            json!({"operation": operation, "outcome": name}),
        );
    }
}

/// Marks a request while it starts or changes work, so that one request ID
/// never stands for two operations.
struct Starting<'a> {
    all: &'a Mutex<HashSet<ContentDigest>>,
    request: ContentDigest,
}

impl<'a> Starting<'a> {
    fn enter(
        all: &'a Mutex<HashSet<ContentDigest>>,
        request: ContentDigest,
    ) -> Result<Self, HostError> {
        if !locked(all).insert(request) {
            return Err(HostError::Busy("The work is being started.".into()));
        }
        Ok(Self { all, request })
    }
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        locked(self.all).remove(&self.request);
    }
}

fn changed(change: &Change) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(change)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)
}

/// The device, rights and configuration that one review belongs to.
struct ReviewBinding<'a> {
    instance: &'a AssistantInstanceRef,
    member: &'a VerifiedUserMembership,
    grant_revision: NonZeroU64,
    config_revision: NonZeroU64,
}

/// Lives only in this process. A restart advances the epoch, which voids every
/// earlier review anyway.
fn review_key() -> Result<&'static [u8; 32], HostError> {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(key);
    }
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| HostError::Revoked)?;
    Ok(KEY.get_or_init(|| key))
}

/// `phase` is the state class that the owner saw. New work has none.
fn review(
    binding: &ReviewBinding<'_>,
    change: &Change,
    phase: Option<Phase>,
    until: Timestamp,
) -> Result<blake3::Hash, HostError> {
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.work-control-review/v1",
        binding.instance,
        &binding.member.device,
        binding.member.key_fingerprint,
        binding.grant_revision,
        binding.config_revision,
        change,
        phase.map(Phase::name),
        until,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(blake3::keyed_hash(review_key()?, &bytes))
}

/// The hashes are compared in constant time.
fn reviewed(
    binding: &ReviewBinding<'_>,
    order: &Order<'_>,
    phase: Option<Phase>,
) -> Result<bool, HostError> {
    let expected = review(binding, order.change, phase, order.review_until)?;
    Ok(blake3::Hash::from_hex(order.review).is_ok_and(|given| given == expected))
}

/// The state class which a timely review showed, or None without one.
fn confirmed(
    binding: &ReviewBinding<'_>,
    order: &Order<'_>,
    phases: &[Phase],
) -> Result<Option<Phase>, HostError> {
    if !timely(Timestamp::now(), order.review_until) {
        return Ok(None);
    }
    for phase in phases {
        if reviewed(binding, order, Some(*phase))? {
            return Ok(Some(*phase));
        }
    }
    Ok(None)
}

fn timely(now: Timestamp, review_until: Timestamp) -> bool {
    now < review_until
        && review_until.duration_since(now) <= SignedDuration::from_secs(ASSISTANT_REVIEW_SECS)
}

/// `started` precedes the reads, so a slow read shortens the visible time.
fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    source: Source,
    record: PersonalUiaRecord,
    /// Present if the answer offers changes to this device.
    controller: Option<VerifiedUserMembership>,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // the device grant.
        if self.source.current().is_err()
            || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record)
            || self
                .controller
                .as_ref()
                .is_some_and(|member| require_delegate_owner(&self.source.remote, member).is_err())
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

/// Durable records of changes to existing work. One is written before the
/// change, so that a request never acts twice and a missing record proves that
/// nothing was done. Retirement knows every name among the work origins, so
/// these records have their own directory.
mod receipts {
    use std::{
        ffi::OsStr,
        fs::File,
        io::{self, Read as _, Write as _},
        os::{fd::AsFd as _, unix::fs::PermissionsExt as _},
        path::Path,
        time::{Duration, SystemTime},
    };

    use harw_fsutil::{
        AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
        ensure_private_regular, mkdir_at, open_beneath, open_dir_at, read_dir_names, unlink_at,
        write_atomic_at_with_outcome,
    };
    use harw_protocol::uia::AssistantWorkOperation as Operation;
    use harw_session_host::{HostError, membership::VerifiedUserMembership};
    use harw_types::{ContentDigest, DeviceId, WorkId};
    use jiff::Timestamp;
    use serde::{Deserialize, Serialize};

    const DIRECTORY: &str = "work-control";
    const VERSION: u8 = 1;
    const MAX_BYTES: u64 = 4 * 1024;
    const MAX_RECEIPTS: usize = 4096;
    /// A review ends after seconds. Older receipts only answer late questions.
    const KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    pub(super) enum Job {
        Driver {
            job: WorkId,
        },
        Cycle {
            trigger: WorkId,
            job: WorkId,
        },
        /// One request to an assistant on another gateway.
        #[cfg(feature = "onion-internal-probe")]
        Peer {
            work: WorkId,
        },
    }

    impl Job {
        pub(super) fn id(&self) -> &WorkId {
            match self {
                Self::Driver { job } | Self::Cycle { job, .. } => job,
                #[cfg(feature = "onion-internal-probe")]
                Self::Peer { work } => work,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub(super) enum Phase {
        /// Nothing more is known than that the change was about to happen.
        Started,
        /// Provably nothing was changed.
        Refused,
        Accepted,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Stored {
        version: u8,
        /// Digest of the request ID, which also names the file.
        request: ContentDigest,
        device: DeviceId,
        key_fingerprint: [u8; 32],
        operation: Operation,
        change: ContentDigest,
        /// The public handle. The job below never leaves this host.
        work: String,
        job: Job,
        /// The epoch that the change named. A resumption released it.
        lease_epoch: u64,
        recorded_at: Timestamp,
        phase: Phase,
    }

    impl Stored {
        pub(super) fn new(
            request: ContentDigest,
            member: &VerifiedUserMembership,
            operation: Operation,
            change: ContentDigest,
            work: String,
            job: Job,
            lease_epoch: u64,
        ) -> Self {
            Self {
                version: VERSION,
                request,
                device: member.device.clone(),
                key_fingerprint: member.key_fingerprint,
                operation,
                change,
                work,
                job,
                lease_epoch,
                recorded_at: Timestamp::now(),
                phase: Phase::Started,
            }
        }

        pub(super) fn request(&self) -> ContentDigest {
            self.request
        }

        pub(super) fn operation(&self) -> Operation {
            self.operation
        }

        pub(super) fn work(&self) -> &str {
            &self.work
        }

        pub(super) fn job(&self) -> &Job {
            &self.job
        }

        pub(super) fn lease_epoch(&self) -> u64 {
            self.lease_epoch
        }

        pub(super) fn recorded_at(&self) -> Timestamp {
            self.recorded_at
        }

        pub(super) fn phase(&self) -> Phase {
            self.phase
        }

        pub(super) fn belongs_to(&self, member: &VerifiedUserMembership) -> bool {
            self.device == member.device && self.key_fingerprint == member.key_fingerprint
        }

        /// Whether the same device asks for the same change again.
        pub(super) fn repeats(
            &self,
            member: &VerifiedUserMembership,
            operation: Operation,
            change: ContentDigest,
        ) -> bool {
            self.belongs_to(member) && self.operation == operation && self.change == change
        }
    }

    /// The receipts below the pinned directory of one instance.
    pub(super) struct Receipts<'a>(&'a File);

    impl<'a> Receipts<'a> {
        pub(super) fn new(instance: &'a File) -> Self {
            Self(instance)
        }

        fn open(&self, create: bool) -> io::Result<Option<File>> {
            let path = Path::new(DIRECTORY);
            if create {
                mkdir_at(self.0.as_fd(), path, 0o700)?;
                self.0.sync_all()?;
            }
            let directory = match open_dir_at(self.0.as_fd(), path) {
                Ok(directory) => directory,
                Err(error) if !create && error.kind() == io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            ensure_owned_directory(&directory)?;
            if directory.metadata()?.permissions().mode() & 0o777 != 0o700 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "work control directory is not private",
                ));
            }
            Ok(Some(directory))
        }

        /// None only if there is no such record. A damaged one is an error.
        pub(super) fn read(&self, request: &ContentDigest) -> Result<Option<Stored>, HostError> {
            let Some(directory) = self.open(false)? else {
                return Ok(None);
            };
            let name = file_name(request);
            let file =
                match open_beneath(directory.as_fd(), Path::new(&name), OpenMode::read_only()) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error.into()),
                };
            ensure_private_regular(&file)?;
            let mut bytes = Vec::new();
            file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            (bytes.len() as u64 <= MAX_BYTES)
                .then(|| serde_json::from_slice::<Stored>(&bytes).ok())
                .flatten()
                .filter(|stored| stored.version == VERSION && stored.request == *request)
                .map(Some)
                .ok_or_else(damaged)
        }

        /// Durable before the change. An existing record is never replaced.
        pub(super) fn create(&self, stored: &Stored) -> Result<(), HostError> {
            let bytes = encode(stored)?;
            let directory = self.open(true)?.ok_or_else(damaged)?;
            limit(&directory)?;
            let mut file = open_beneath(
                directory.as_fd(),
                Path::new(&file_name(&stored.request)),
                OpenMode::write_create_new(0o600),
            )?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(directory.sync_all()?)
        }

        /// Record what is known after the change.
        pub(super) fn settle(&self, stored: &mut Stored, phase: Phase) -> Result<(), HostError> {
            stored.phase = phase;
            let bytes = encode(stored)?;
            let directory = self.open(false)?.ok_or_else(damaged)?;
            match write_atomic_at_with_outcome(
                directory.as_fd(),
                OsStr::new(&file_name(&stored.request)),
                &bytes,
                AtomicWriteOptions::private(),
            )? {
                AtomicWriteOutcome::Committed => Ok(()),
                AtomicWriteOutcome::DurabilityUncertain(error) => Err(error.into()),
            }
        }
    }

    fn file_name(request: &ContentDigest) -> String {
        format!("control-{request}.json")
    }

    fn damaged() -> HostError {
        HostError::Storage("The receipt of a work change is unreadable".into())
    }

    fn encode(stored: &Stored) -> Result<Vec<u8>, HostError> {
        serde_json::to_vec(stored)
            .ok()
            .filter(|bytes| bytes.len() as u64 <= MAX_BYTES)
            .ok_or_else(damaged)
    }

    /// Make room only by dropping receipts that no client can still wait for.
    fn limit(directory: &File) -> Result<(), HostError> {
        let names = read_dir_names(directory.as_fd())?;
        if names.len() < MAX_RECEIPTS {
            return Ok(());
        }
        let mut left = names.len();
        for name in &names {
            let path = Path::new(name);
            let changed = open_beneath(directory.as_fd(), path, OpenMode::read_only())?
                .metadata()?
                .modified()?;
            let old = SystemTime::now()
                .duration_since(changed)
                .is_ok_and(|age| age > KEPT);
            if old {
                unlink_at(directory.as_fd(), path)?;
                left -= 1;
            }
        }
        if left >= MAX_RECEIPTS {
            return Err(HostError::Busy("Too many changes of work.".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io, os::unix::fs::PermissionsExt as _};

    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, AssistantWorkKind,
        AssistantWorkState, CoordinatorRef,
    };
    use harw_session_host::AssistantDeviceGrant;
    use harw_types::{NodeId, TenantId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Grants exactly the listed capabilities.
    struct Grants(Vec<AssistantCapability>);

    impl AssistantGrantAuthority for Grants {
        fn current_grant(
            &self,
            _instance: &AssistantInstanceRef,
            _member: &VerifiedUserMembership,
        ) -> Result<Option<AssistantDeviceGrant>, HostError> {
            Ok(None)
        }

        fn with_current_delivery(
            &self,
            _instance: &AssistantInstanceRef,
            _member: &VerifiedUserMembership,
            _revision: NonZeroU64,
            _expires_at: Timestamp,
            capability: AssistantCapability,
            deliver: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            if !self.0.contains(&capability) {
                return Err(HostError::Revoked);
            }
            deliver()
        }
    }

    fn instance() -> TestResult<AssistantInstanceRef> {
        let node = NodeId::try_from_str("coordinator")?;
        Ok(AssistantInstanceRef {
            key: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse("personal")?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    user_id: "owner".into(),
                },
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [1; 32],
                epoch: NonZeroU64::MIN,
            },
        })
    }

    fn member(device: &str) -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str(device)?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [2; 32],
            issued_revision: 1,
        })
    }

    fn cancel(expected: u64, lease_epoch: u64) -> Change {
        Change::Cancel {
            work: "job".into(),
            expected,
            lease_epoch,
        }
    }

    fn later(seconds: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::now().checked_add(SignedDuration::from_secs(seconds))?)
    }

    fn start(name: &str) -> WorkStart {
        WorkStart {
            name: name.into(),
            path: format!("/srv/{name}").into(),
        }
    }

    #[test]
    fn work_is_read_only_with_the_observe_right() -> TestResult {
        let (instance, member) = (instance()?, member("phone")?);
        for (capability, allowed) in [
            (AssistantCapability::ReadConversation, false),
            (AssistantCapability::CancelTasks, false),
            (AssistantCapability::ObserveActivity, true),
        ] {
            let mut read = false;
            let answer = observed(
                &Grants(vec![capability]),
                &instance,
                &member,
                NonZeroU64::MIN,
                Timestamp::MAX,
                || {
                    read = true;
                    Ok(())
                },
            );
            assert_eq!((answer.is_ok(), read), (allowed, allowed));
        }
        Ok(())
    }

    #[test]
    fn no_right_over_work_implies_another() {
        let none = rights(&WorkControlGrant::default());
        assert!(!none.admit && !none.cancel && !none.steer);
        let only = |cancel, steer, start| {
            let rights = rights(&WorkControlGrant {
                cancel,
                steer,
                start,
            });
            [rights.admit, rights.cancel, rights.steer]
        };
        assert_eq!(only(true, false, Vec::new()), [false, true, false]);
        assert_eq!(only(false, true, Vec::new()), [false, false, true]);
        assert_eq!(only(false, false, vec![start("a")]), [true, false, false]);
    }

    #[test]
    fn new_work_needs_one_granted_directory() {
        let both = [start("notes"), start("offers")];
        assert!(chosen(&both, Some("offers")).is_some_and(|entry| entry.name == "offers"));
        assert!(chosen(&both, Some("elsewhere")).is_none());
        assert!(chosen(&both, None).is_none());
        assert!(chosen(&both[..1], None).is_some_and(|entry| entry.name == "notes"));
        assert!(chosen(&[], None).is_none());
    }

    #[test]
    fn a_change_needs_its_flag_and_the_same_attempt() {
        let seen = |revision, lease_epoch, can_cancel| Seen {
            target: AssistantWorkControlTarget {
                work: "job".into(),
                kind: AssistantWorkKind::Job,
                title: None,
                state: AssistantWorkState::Running,
                revision,
                lease_epoch,
                can_cancel,
                can_steer: false,
                can_pause: false,
                can_resume: false,
            },
            job: None,
            phase: Some(Phase::Running),
            origin: None,
        };
        let change = cancel(4, 2);
        assert!(seen(4, 2, true).allows(&change));
        // A heartbeat raised the revision.
        assert!(seen(9, 2, true).allows(&change));
        assert!(!seen(3, 2, true).allows(&change));
        assert!(!seen(4, 3, true).allows(&change));
        assert!(!seen(4, 2, false).allows(&change));
        let pause = Change::Pause {
            work: "job".into(),
            expected: 4,
            lease_epoch: 2,
        };
        assert!(!seen(4, 2, true).allows(&pause));
    }

    #[test]
    fn a_review_belongs_to_one_device_change_and_state() -> TestResult {
        let instance = instance()?;
        let (phone, other) = (member("phone")?, member("tablet")?);
        let bind = |member| ReviewBinding {
            instance: &instance,
            member,
            grant_revision: NonZeroU64::MIN,
            config_revision: NonZeroU64::MIN,
        };
        let (change, changed) = (cancel(4, 2), cancel(4, 3));
        let until = later(60)?;
        let given = review(&bind(&phone), &change, Some(Phase::Running), until)?
            .to_hex()
            .to_string();
        let order = |change, review_until| Order {
            request_id: "once",
            request: ContentDigest::of(b"once"),
            change,
            review: &given,
            review_until,
        };
        let check = |member, order: &Order<'_>| confirmed(&bind(member), order, &Phase::ALL);
        assert_eq!(check(&phone, &order(&change, until))?, Some(Phase::Running));
        assert_eq!(check(&other, &order(&change, until))?, None);
        assert_eq!(check(&phone, &order(&changed, until))?, None);
        assert_eq!(check(&phone, &order(&change, later(61)?))?, None);
        assert!(!reviewed(&bind(&phone), &order(&change, until), None)?);
        // A review that ended is worth nothing, even with the right hash.
        let past = later(-1)?;
        let given = review(&bind(&phone), &change, Some(Phase::Running), past)?
            .to_hex()
            .to_string();
        let ended = Order {
            request_id: "once",
            request: ContentDigest::of(b"once"),
            change: &change,
            review: &given,
            review_until: past,
        };
        assert_eq!(check(&phone, &ended)?, None);
        Ok(())
    }

    fn stored(id: &str, change: &Change) -> TestResult<Stored> {
        Ok(Stored::new(
            ContentDigest::of(id.as_bytes()),
            &member("phone")?,
            change.operation(),
            changed(change)?,
            "job".into(),
            Job::Driver {
                job: WorkId::from_str("work-driver-fixture"),
            },
            2,
        ))
    }

    #[test]
    fn one_request_has_one_receipt_from_before_its_effect() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = fs::File::open(temp.path())?;
        let receipts = Receipts::new(&directory);
        let change = cancel(4, 2);
        let mut first = stored("once", &change)?;
        assert!(receipts.read(&first.request())?.is_none());
        receipts.create(&first)?;
        assert!(receipts.read(&first.request())?.as_ref() == Some(&first));
        assert_eq!(first.phase(), Recorded::Started);
        assert!(receipts.create(&first).is_err());

        let kept = receipts.read(&first.request())?.ok_or("receipt")?;
        let (phone, other) = (member("phone")?, member("tablet")?);
        let digest = changed(&change)?;
        assert!(kept.repeats(&phone, Operation::Cancel, digest));
        assert!(!kept.repeats(&other, Operation::Cancel, digest));
        assert!(!kept.repeats(&phone, Operation::Pause, digest));
        assert!(!kept.repeats(&phone, Operation::Cancel, changed(&cancel(5, 2))?));

        receipts.settle(&mut first, Recorded::Accepted)?;
        let settled = receipts.read(&first.request())?.ok_or("receipt")?;
        assert_eq!(settled.phase(), Recorded::Accepted);

        let path = temp.path().join("work-control");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        let mut names = fs::read_dir(&path)?.collect::<io::Result<Vec<_>>>()?;
        let entry = names.pop().ok_or("receipt file")?;
        assert!(names.is_empty());
        assert_eq!(entry.metadata()?.permissions().mode() & 0o777, 0o600);
        // Damage is an error and never a missing receipt.
        fs::write(entry.path(), b"{}")?;
        assert!(receipts.read(&first.request()).is_err());
        Ok(())
    }

    #[test]
    fn a_running_start_is_marked_until_it_returns() -> TestResult {
        let all = Mutex::default();
        let request = ContentDigest::of(b"once");
        let starting = Starting::enter(&all, request)?;
        assert!(matches!(
            Starting::enter(&all, request),
            Err(HostError::Busy(_))
        ));
        drop(starting);
        assert!(locked(&all).is_empty());
        Ok(())
    }
}

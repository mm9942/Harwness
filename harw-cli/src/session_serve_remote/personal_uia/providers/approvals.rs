//! Serves the questions and approvals which the work of the mounted instances
//! waits for. The host admits a review with the conversation right, so this
//! provider additionally proves the right to observe activity before it reads
//! any source, and exactly the right to answer around an answer.
//!
//! Every answer has a receipt from before its effect. It proves later what
//! became of an answer whose reply was lost, and it never holds a question, a
//! note or a title.
//!
//! A visit runs inside a delivery that holds the device policy, the membership
//! and the grant store shared. Take no exclusive lock on them here, publish
//! nothing and open no [`Target`]: that needs the key service, so a separate
//! thread does it.

use std::{
    collections::HashMap,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_REVIEW_SECS, AssistantApprovalDecision as Verdict,
        AssistantApprovalState as State, AssistantApprovalsAction as Action,
        AssistantApprovalsReply as Reply, AssistantApprovalsRequest as Request,
        AssistantApprovalsResult as Outcome, AssistantCapability, AssistantInstanceRef,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantApprovalsProvider, AssistantGrantAuthority,
    AssistantNotebookWitness, HostError, membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaRecord, uia_grants::PersonalUiaGrantStore,
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use self::receipts::{Phase, Receipts, Stored};
use super::{Mount, MountedInstance};
use crate::{
    admin::{audit, membership::Registry},
    personal_uia_capabilities::activity::approvals::{Act, Approvals, Decision},
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_tasks::{self, Right},
    personal_uia_workbench::setup::{Source, identity},
};

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

struct Mounted {
    instance: MountedInstance,
    source: Source,
    grants: PersonalUiaGrantStore,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Mounted>,
    jobs: JobStore,
    membership: Arc<Registry>,
    /// One answer at a time, so that a receipt read during an answer waits for
    /// its record.
    turn: Mutex<()>,
}

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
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
    mount.host.install_persistent_uia_approvals(Arc::new(Fleet {
        instances,
        jobs: JobStore::new(mount.profile),
        membership: Arc::clone(mount.membership),
        turn: Mutex::default(),
    }))
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AssistantApprovalsProvider for Fleet {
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
            _ => HostError::Denied("Personal UIA approvals are unavailable".into()),
        })?;
    read()
}

/// Without the right to answer nothing about the approval is read.
fn protected_unless(
    can_answer: bool,
    decide: impl FnOnce() -> Result<Outcome, HostError>,
) -> Result<Outcome, HostError> {
    if can_answer {
        decide()
    } else {
        Ok(Outcome::Protected)
    }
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

    /// The right to answer belongs only to an approving device of the owner.
    fn can_answer(&self) -> Result<bool, HostError> {
        if self.owner().is_err() {
            return Ok(false);
        }
        self.mounted.grants.answers_approvals(
            self.member,
            self.revision,
            self.expires_at,
            self.record,
        )
    }

    fn desk<T>(&self, run: impl FnOnce(&Desk<'_>) -> T) -> T {
        run(&Desk {
            approvals: Approvals {
                directory: &self.mounted.source.directory,
                record: self.record,
                jobs: &self.fleet.jobs,
                member: &|device| {
                    self.fleet
                        .membership
                        .owner_provisioning_membership(device)
                        .map_err(|_| HostError::NotFound)
                },
            },
            receipts: Receipts::new(&self.mounted.source.directory),
            member: self.member,
            expires_at: self.expires_at,
        })
    }

    fn answer(&self, request: &Request) -> Result<Projection, HostError> {
        self.current()?;
        let started = Instant::now();
        let opened = Timestamp::now();
        let can_answer = self.can_answer()?;
        let (checked, result) = match &request.action {
            Action::Page { after, limit } => {
                let mut found = self.desk(|desk| desk.approvals.collect(opened, self.attached))?;
                let checked = Timestamp::now();
                found.settle(checked);
                let (rows, next) = found.page(&self.record.instance, after.as_deref(), *limit)?;
                let pending = found.pending();
                (
                    checked,
                    Outcome::Page {
                        rows,
                        next,
                        pending,
                    },
                )
            }
            Action::Inspect { approval_id } => {
                let _turn = locked(&self.fleet.turn);
                let (state, decided_at) = self.desk(|desk| desk.inspect(approval_id))?;
                (
                    Timestamp::now(),
                    Outcome::State {
                        approval_id: approval_id.clone(),
                        state,
                        decided_at,
                    },
                )
            }
            Action::Answer {
                approval_id,
                decision,
                note,
            } => {
                let outcome = protected_unless(can_answer, || {
                    self.decide(approval_id, *decision, note.as_deref())
                });
                self.audit(*decision, &outcome);
                (Timestamp::now(), outcome?)
            }
        };
        let until = checked
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            checked_at: checked,
            expires_at: until,
            can_answer,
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
            approver: can_answer.then(|| self.member.clone()),
            started,
            checked,
            until,
        };
        Ok((reply, Box::new(witness)))
    }

    fn decide(
        &self,
        approval_id: &str,
        verdict: Verdict,
        note: Option<&str>,
    ) -> Result<Outcome, HostError> {
        let _turn = locked(&self.fleet.turn);
        let (outcome, released) = self.desk(|desk| {
            desk.answer(approval_id, verdict, note, &|effect| {
                self.with_right(effect)
            })
        })?;
        if let Some(released) = released {
            self.restart(released);
        }
        Ok(outcome)
    }

    /// Run one effect while exactly the answer right is current.
    fn with_right(
        &self,
        effect: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !(self.attached)() {
            return Err(HostError::Revoked);
        }
        self.owner()?;
        self.current()?;
        self.mounted.grants.with_current_approval_right(
            self.member,
            self.revision,
            self.expires_at,
            self.record,
            effect,
        )
    }

    /// The waiting worker continues by itself. If it is gone, only the device
    /// that asked for the work can start it again.
    fn restart(&self, released: Released) {
        let source = self.mounted.source.clone();
        let spawned = std::thread::Builder::new()
            .name("harw-approvals-restart".into())
            .spawn(move || {
                let started = open(&source, &released.origin).is_ok_and(|target| {
                    personal_uia_tasks::restart(&target, &released.work).is_ok()
                });
                if !started {
                    tracing::warn!("approvals.worker_not_restarted");
                }
            });
        if spawned.is_err() {
            tracing::warn!("approvals.worker_not_restarted");
        }
    }

    /// One entry for each answer, without a job, text, device or ID.
    fn audit(&self, verdict: Verdict, outcome: &Result<Outcome, HostError>) {
        let name = match outcome {
            Ok(Outcome::Answered { .. }) => "answered",
            Ok(Outcome::Conflict { .. }) => "conflict",
            Ok(Outcome::Protected) => "protected",
            Ok(Outcome::Unconfirmed { .. }) => "unconfirmed",
            Ok(_) | Err(_) => "failed",
        };
        audit::record(
            &self.mounted.source.home,
            "assistant_approval_answer",
            "remote",
            json!({"decision": verdict, "outcome": name}),
        );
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

/// Approved work whose worker may have to be started again.
struct Released {
    origin: DeviceId,
    work: WorkId,
}

/// The pauses of one instance with the receipts of their answers. The caller
/// holds the turn.
struct Desk<'a> {
    approvals: Approvals<'a>,
    receipts: Receipts<'a>,
    member: &'a VerifiedUserMembership,
    expires_at: Timestamp,
}

impl Desk<'_> {
    /// Decide the shown pause at most once. `right` runs the effect only while
    /// the caller may answer.
    fn answer(
        &self,
        approval_id: &str,
        verdict: Verdict,
        note: Option<&str>,
        right: Right<'_>,
    ) -> Result<(Outcome, Option<Released>), HostError> {
        let conflict = || Outcome::Conflict {
            approval_id: approval_id.to_owned(),
        };
        let now = Timestamp::now();
        let Some(open) = self.approvals.find(approval_id, now)? else {
            return Ok((conflict(), None));
        };
        let Some(pause) = open.pause(approval_id) else {
            return Ok((conflict(), None));
        };
        let approval = ContentDigest::of(approval_id.as_bytes());
        if let Some(earlier) = self.receipts.read(&approval)?
            && earlier.phase() == Phase::Accepted
        {
            return Ok((conflict(), None));
        }
        // The same pause still stands, so an earlier receipt that is not
        // accepted belongs to an answer that provably changed nothing.
        let mut stored = Stored::new(
            approval,
            self.member,
            verdict,
            pause.work().clone(),
            pause.lease_epoch(),
            pause.decided_at(now),
        );
        let released = Released {
            origin: pause.origin().clone(),
            work: pause.work().clone(),
        };
        let mut open = Some(open);
        let mut done = None;
        let allowed = right(&mut || {
            let open = open.take().ok_or(HostError::Revoked)?;
            self.receipts.begin(&stored)?;
            let decision = stored.decision();
            done = Some(match verdict {
                Verdict::Approve => self.approvals.approve(open, &decision, note),
                Verdict::Deny => self.approvals.deny(open, &decision, self.expires_at),
            });
            Ok(())
        });
        // Without an act the right or the receipt was missing.
        let Some(act) = done else {
            return Err(allowed.err().unwrap_or(HostError::Revoked));
        };
        let settled = match act {
            Act::Accepted => self.receipts.settle(&mut stored, Phase::Accepted),
            Act::Moved | Act::Busy => self.receipts.settle(&mut stored, Phase::Refused),
            Act::Unknown => Ok(()),
        };
        if settled.is_err() {
            tracing::warn!("approvals.receipt_not_settled");
        }
        match act {
            Act::Accepted => Ok((
                Outcome::Answered {
                    approval_id: approval_id.to_owned(),
                    decision: verdict,
                },
                (verdict == Verdict::Approve).then_some(released),
            )),
            Act::Moved => Ok((conflict(), None)),
            Act::Busy => Err(HostError::Busy("The job is changing. Try again.".into())),
            Act::Unknown => Ok((
                Outcome::Unconfirmed {
                    approval_id: approval_id.to_owned(),
                },
                None,
            )),
        }
    }

    /// What became of one approval. This reads only and never repeats an
    /// answer.
    fn inspect(&self, approval_id: &str) -> Result<(State, Option<Timestamp>), HostError> {
        let stored = self
            .receipts
            .read(&ContentDigest::of(approval_id.as_bytes()))?;
        let found = self.approvals.find(approval_id, Timestamp::now())?;
        let accepted = stored
            .as_ref()
            .is_some_and(|stored| stored.phase() == Phase::Accepted);
        if found
            .as_ref()
            .is_some_and(|open| open.pause(approval_id).is_some())
        {
            // The unchanged pause proves that nothing was recorded. A receipt
            // that says otherwise contradicts the store.
            let state = if accepted {
                State::Unknown
            } else {
                State::Pending
            };
            return Ok((state, None));
        }
        let Some(stored) = stored.filter(|stored| stored.phase() != Phase::Refused) else {
            // The job is parked, but whether with this question is not known.
            if found.is_some_and(|open| open.doubtful) {
                return Err(HostError::Storage(
                    "Personal UIA approvals are unavailable".into(),
                ));
            }
            return Ok((State::Closed, None));
        };
        let proven = accepted
            || self
                .approvals
                .recorded(stored.work(), stored.lease_epoch(), &stored.decision())?;
        if !proven {
            return Ok((State::Unknown, None));
        }
        let decision = stored.decision();
        let state = match decision.verdict {
            Verdict::Approve => State::Approved,
            Verdict::Deny => State::Denied,
        };
        Ok((state, Some(decision.decided_at)))
    }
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
    /// Present if the reply offers answers to this device.
    approver: Option<VerifiedUserMembership>,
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
                .approver
                .as_ref()
                .is_some_and(|member| require_delegate_owner(&self.source.remote, member).is_err())
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

/// Durable records of answers. One is written before the answer and names the
/// device that decided, which the job store cannot do for a denial.
mod receipts {
    use std::{
        ffi::OsStr,
        fs::File,
        io::{self, Read as _},
        os::{fd::AsFd as _, unix::fs::PermissionsExt as _},
        path::Path,
        time::{Duration, SystemTime},
    };

    use harw_fsutil::{
        AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
        ensure_private_regular, mkdir_at, open_beneath, open_dir_at, read_dir_names, unlink_at,
        write_atomic_at_with_outcome,
    };
    use harw_protocol::uia::AssistantApprovalDecision as Verdict;
    use harw_session_host::{HostError, membership::VerifiedUserMembership};
    use harw_types::{ContentDigest, DeviceId, WorkId};
    use jiff::Timestamp;
    use serde::{Deserialize, Serialize};

    use super::Decision;

    pub(super) const DIRECTORY: &str = "approval-answers";
    const VERSION: u8 = 1;
    const MAX_BYTES: u64 = 4 * 1024;
    const MAX_RECEIPTS: usize = 4096;
    /// A page is current for seconds. Older receipts only answer late
    /// questions.
    const KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub(super) enum Phase {
        /// Nothing more is known than that the answer was about to happen.
        Started,
        /// Provably nothing was changed.
        Refused,
        Accepted,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Stored {
        version: u8,
        /// Digest of the approval ID, which also names the file.
        approval: ContentDigest,
        device: DeviceId,
        key_fingerprint: [u8; 32],
        user_id: String,
        decision: Verdict,
        /// The stored job. It never leaves this host.
        work: WorkId,
        lease_epoch: u64,
        decided_at: Timestamp,
        phase: Phase,
    }

    impl Stored {
        pub(super) fn new(
            approval: ContentDigest,
            member: &VerifiedUserMembership,
            decision: Verdict,
            work: WorkId,
            lease_epoch: u64,
            decided_at: Timestamp,
        ) -> Self {
            Self {
                version: VERSION,
                approval,
                device: member.device.clone(),
                key_fingerprint: member.key_fingerprint,
                user_id: member.user_id.clone(),
                decision,
                work,
                lease_epoch,
                decided_at,
                phase: Phase::Started,
            }
        }

        /// What the job store records about this answer.
        pub(super) fn decision(&self) -> Decision<'_> {
            Decision {
                device: &self.device,
                verdict: self.decision,
                decided_at: self.decided_at,
                receipt: self.approval,
            }
        }

        pub(super) fn work(&self) -> &WorkId {
            &self.work
        }

        pub(super) fn lease_epoch(&self) -> u64 {
            self.lease_epoch
        }

        pub(super) fn phase(&self) -> Phase {
            self.phase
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
                    "approval answer directory is not private",
                ));
            }
            Ok(Some(directory))
        }

        /// None only if there is no such record. A damaged one is an error.
        pub(super) fn read(&self, approval: &ContentDigest) -> Result<Option<Stored>, HostError> {
            let Some(directory) = self.open(false)? else {
                return Ok(None);
            };
            let name = file_name(approval);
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
                .filter(|stored| stored.version == VERSION && stored.approval == *approval)
                .map(Some)
                .ok_or_else(damaged)
        }

        /// Durable before the answer. The caller proved that the exact pause
        /// still stands, so an earlier receipt that is not accepted may be
        /// replaced. An accepted one never is.
        pub(super) fn begin(&self, stored: &Stored) -> Result<(), HostError> {
            let directory = self.open(true)?.ok_or_else(damaged)?;
            match self.read(&stored.approval)? {
                Some(earlier) if earlier.phase == Phase::Accepted => {
                    return Err(HostError::Revoked);
                }
                Some(_) => {}
                None => limit(&directory)?,
            }
            write(&directory, stored)
        }

        /// Record what is known after the answer.
        pub(super) fn settle(&self, stored: &mut Stored, phase: Phase) -> Result<(), HostError> {
            stored.phase = phase;
            write(&self.open(false)?.ok_or_else(damaged)?, stored)
        }
    }

    fn write(directory: &File, stored: &Stored) -> Result<(), HostError> {
        let bytes = serde_json::to_vec(stored)
            .ok()
            .filter(|bytes| bytes.len() as u64 <= MAX_BYTES)
            .ok_or_else(damaged)?;
        match write_atomic_at_with_outcome(
            directory.as_fd(),
            OsStr::new(&file_name(&stored.approval)),
            &bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(error) => Err(error.into()),
        }
    }

    fn file_name(approval: &ContentDigest) -> String {
        format!("answer-{approval}.json")
    }

    fn damaged() -> HostError {
        HostError::Storage("The receipt of an approval is unreadable".into())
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
            return Err(HostError::Busy("Too many answers.".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

    use harw_job_runtime::JobState;
    use harw_protocol::uia::CoordinatorRef;
    use harw_session_host::AssistantDeviceGrant;

    use super::*;
    use crate::personal_uia_capabilities::activity::approvals::fixture::{
        Fixture, TestResult, worker,
    };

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

    fn phone(host: &Fixture) -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            device: DeviceId::try_from_str("phone")?,
            key_fingerprint: [2; 32],
            ..host.owner.clone()
        })
    }

    fn at_desk<T>(
        host: &Fixture,
        member: &VerifiedUserMembership,
        run: impl FnOnce(&Desk<'_>) -> T,
    ) -> T {
        run(&Desk {
            approvals: Approvals {
                directory: &host.directory,
                record: &host.record,
                jobs: &host.jobs,
                member: &|_| Ok(host.owner.clone()),
            },
            receipts: Receipts::new(&host.directory),
            member,
            expires_at: Timestamp::MAX,
        })
    }

    fn answer(
        host: &Fixture,
        id: &str,
        verdict: Verdict,
    ) -> TestResult<(Outcome, Option<Released>)> {
        let member = phone(host)?;
        Ok(at_desk(host, &member, |desk| {
            desk.answer(id, verdict, None, &|effect| effect())
        })?)
    }

    fn inspect(host: &Fixture, id: &str) -> Result<(State, Option<Timestamp>), HostError> {
        at_desk(host, &host.owner, |desk| desk.inspect(id))
    }

    fn receipts(host: &Fixture) -> PathBuf {
        host.temp.path().join(receipts::DIRECTORY)
    }

    /// A receipt for the standing pause of `id`, without any effect.
    fn begun(host: &Fixture, id: &str, verdict: Verdict) -> TestResult<Stored> {
        let open = host.only()?;
        let pause = open.pause(id).ok_or("another pause")?;
        Ok(Stored::new(
            ContentDigest::of(id.as_bytes()),
            &phone(host)?,
            verdict,
            pause.work().clone(),
            pause.lease_epoch(),
            pause.decided_at(Timestamp::now()),
        ))
    }

    #[test]
    fn approvals_are_read_only_with_the_observe_right() -> TestResult {
        let host = Fixture::new()?;
        let instance = AssistantInstanceRef {
            key: host.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: host.record.coordinator_node.clone(),
                key_fingerprint: host.record.coordinator_key,
                epoch: NonZeroU64::MIN,
            },
        };
        for (capability, allowed) in [
            (AssistantCapability::SendMessage, false),
            (AssistantCapability::SteerTasks, false),
            (AssistantCapability::ObserveActivity, true),
        ] {
            let mut read = false;
            let answer = observed(
                &Grants(vec![capability]),
                &instance,
                &host.owner,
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
    fn without_the_answer_right_nothing_is_decided() -> TestResult {
        for allowed in [false, true] {
            let mut decided = false;
            let outcome = protected_unless(allowed, || {
                decided = true;
                Ok(Outcome::Conflict {
                    approval_id: "shown".into(),
                })
            })?;
            assert_eq!(decided, allowed);
            assert_eq!(matches!(outcome, Outcome::Protected), !allowed);
        }
        Ok(())
    }

    #[test]
    fn an_approval_is_answered_once_and_names_the_device() -> TestResult {
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let id = host.id()?;
        assert!(inspect(&host, &id)? == (State::Pending, None));
        let member = phone(&host)?;
        let (outcome, released) = at_desk(&host, &member, |desk| {
            desk.answer(&id, Verdict::Approve, Some("The long one"), &|effect| {
                effect()
            })
        })?;
        assert!(matches!(
            outcome,
            Outcome::Answered { approval_id, decision: Verdict::Approve } if approval_id == id
        ));
        let released = released.ok_or("released work")?;
        assert!(released.origin == host.owner.device && released.work == work);
        let approval = host.jobs.get_approval(&work)?.ok_or("approval")?;
        assert_eq!(approval.note.as_deref(), Some("The long one"));
        assert!(inspect(&host, &id)? == (State::Approved, Some(approval.approved_at)));

        let ready = host.jobs.get(&work)?;
        let mut changed = id.clone();
        changed.replace_range(id.len() - 1.., if id.ends_with('0') { "1" } else { "0" });
        for stale in [&id, &changed] {
            for verdict in [Verdict::Approve, Verdict::Deny] {
                let (outcome, released) = answer(&host, stale, verdict)?;
                assert!(matches!(outcome, Outcome::Conflict { .. }) && released.is_none());
            }
        }
        assert_eq!(host.jobs.get(&work)?, ready);
        assert!(inspect(&host, &changed)? == (State::Closed, None));

        // The next pause of the same job needs its own answer.
        host.ask(
            &host.claim(&work)?,
            "Which offer?",
            worker("Write the draft", true),
        )?;
        assert!(matches!(
            answer(&host, &id, Verdict::Approve)?.0,
            Outcome::Conflict { .. }
        ));
        assert_eq!(host.jobs.get(&work)?.job.state, JobState::Blocked);
        assert!(inspect(&host, &host.id()?)? == (State::Pending, None));

        // The receipt never repeats what was asked or answered.
        for entry in fs::read_dir(receipts(&host))? {
            let entry = entry?;
            assert_eq!(entry.metadata()?.permissions().mode() & 0o777, 0o600);
            let text = fs::read_to_string(entry.path())?;
            assert!(!text.contains("offer") && !text.contains("long one"));
        }
        Ok(())
    }

    #[test]
    fn a_denial_is_final_and_starts_nothing() -> TestResult {
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let id = host.id()?;
        let (outcome, released) = answer(&host, &id, Verdict::Deny)?;
        assert!(matches!(outcome, Outcome::Answered { .. }) && released.is_none());
        assert_eq!(host.jobs.get(&work)?.job.state, JobState::Cancelled);
        assert!(inspect(&host, &id)?.0 == State::Denied);
        assert!(matches!(
            answer(&host, &id, Verdict::Approve)?.0,
            Outcome::Conflict { .. }
        ));
        Ok(())
    }

    #[test]
    fn an_answer_without_the_right_leaves_no_receipt() -> TestResult {
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let before = host.jobs.get(&work)?;
        let id = host.id()?;
        let refused = at_desk(&host, &host.owner, |desk| {
            desk.answer(&id, Verdict::Approve, None, &|_| Err(HostError::Revoked))
        });
        assert!(matches!(refused, Err(HostError::Revoked)));
        assert!(!receipts(&host).exists());
        assert_eq!(host.jobs.get(&work)?, before);
        assert!(inspect(&host, &id)? == (State::Pending, None));
        Ok(())
    }

    #[test]
    fn a_begun_answer_is_proven_by_the_store_or_unknown() -> TestResult {
        for verdict in [Verdict::Approve, Verdict::Deny] {
            let host = Fixture::new()?;
            let work = host.asking("job", "Which offer?")?;
            let id = host.id()?;
            let stored = begun(&host, &id, verdict)?;
            let desk = Receipts::new(&host.directory);
            desk.begin(&stored)?;
            // The unchanged pause proves that nothing happened.
            assert!(inspect(&host, &id)? == (State::Pending, None));
            let (open, decision) = (host.only()?, stored.decision());
            let act = host.with(|approvals| match verdict {
                Verdict::Approve => approvals.approve(open, &decision, None),
                Verdict::Deny => approvals.deny(open, &decision, Timestamp::MAX),
            });
            assert_eq!(act, Act::Accepted);
            let state = match verdict {
                Verdict::Approve => State::Approved,
                Verdict::Deny => State::Denied,
            };
            assert!(inspect(&host, &id)? == (state, Some(decision.decided_at)));
            if verdict == Verdict::Approve {
                // A later approval hides the one that could prove it.
                host.ask(&host.claim(&work)?, "And now?", worker("Write", true))?;
                let next = host.id()?;
                assert!(matches!(
                    answer(&host, &next, Verdict::Approve)?.0,
                    Outcome::Answered { .. }
                ));
                assert!(inspect(&host, &id)? == (State::Unknown, None));
            }
        }
        Ok(())
    }

    #[test]
    fn a_receipt_that_contradicts_the_store_is_unknown() -> TestResult {
        let host = Fixture::new()?;
        host.asking("job", "Which offer?")?;
        let id = host.id()?;
        let mut stored = begun(&host, &id, Verdict::Approve)?;
        let desk = Receipts::new(&host.directory);
        desk.begin(&stored)?;
        desk.settle(&mut stored, Phase::Refused)?;
        assert!(inspect(&host, &id)? == (State::Pending, None));
        desk.settle(&mut stored, Phase::Accepted)?;
        assert!(inspect(&host, &id)? == (State::Unknown, None));
        assert!(desk.begin(&stored).is_err());
        assert!(matches!(
            answer(&host, &id, Verdict::Approve)?.0,
            Outcome::Conflict { .. }
        ));
        Ok(())
    }

    #[test]
    fn a_refused_answer_of_a_closed_pause_is_closed() -> TestResult {
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let id = host.id()?;
        let mut stored = begun(&host, &id, Verdict::Approve)?;
        let desk = Receipts::new(&host.directory);
        desk.begin(&stored)?;
        desk.settle(&mut stored, Phase::Refused)?;
        let job = host.jobs.get(&work)?;
        let pause = host.jobs.work_driver_pause(&job)?.ok_or("pause")?;
        host.jobs.unblock_reviewed(
            &work,
            Some(&pause.approval_id),
            Timestamp::now(),
            job.scope.submitter().clone(),
            None,
        )?;
        assert!(inspect(&host, &id)? == (State::Closed, None));
        Ok(())
    }

    #[test]
    fn an_unreadable_source_is_never_a_closed_approval() -> TestResult {
        let host = Fixture::new()?;
        let work = host.asking("job", "Which offer?")?;
        let id = host.id()?;
        host.unbind_launch(&work)?;
        assert!(inspect(&host, &id).is_err());
        assert!(matches!(
            answer(&host, &id, Verdict::Approve)?.0,
            Outcome::Conflict { .. }
        ));

        let host = Fixture::new()?;
        host.asking("job", "Which offer?")?;
        host.damage_links()?;
        let absent = format!("w-{}@{}", "0".repeat(64), "0".repeat(64));
        assert!(inspect(&host, &absent).is_err());
        Ok(())
    }

    #[test]
    fn a_standing_pause_with_an_unreadable_part_is_not_closed() -> TestResult {
        let host = Fixture::new()?;
        let goal = host.message("Compare the offers")?;
        let id = host.id()?;
        let writer = fs::File::open(goal.join(".goal-store.lock"))?;
        writer.lock()?;
        assert!(matches!(inspect(&host, &id), Err(HostError::Storage(_))));
        assert!(matches!(
            answer(&host, &id, Verdict::Approve)?.0,
            Outcome::Conflict { .. }
        ));
        assert!(!receipts(&host).exists());
        drop(writer);
        assert!(inspect(&host, &id)? == (State::Pending, None));

        host.requests_mode(0o755)?;
        assert!(matches!(inspect(&host, &id), Err(HostError::Storage(_))));
        host.requests_mode(0o700)?;

        // The membership of the origin device cannot be read right now.
        let desk = Desk {
            approvals: Approvals {
                directory: &host.directory,
                record: &host.record,
                jobs: &host.jobs,
                member: &|_| Err(HostError::Busy("membership".into())),
            },
            receipts: Receipts::new(&host.directory),
            member: &host.owner,
            expires_at: Timestamp::MAX,
        };
        assert!(matches!(desk.inspect(&id), Err(HostError::Storage(_))));
        assert!(inspect(&host, &id)? == (State::Pending, None));
        Ok(())
    }

    #[test]
    fn damaged_receipts_are_errors() -> TestResult {
        let host = Fixture::new()?;
        host.asking("job", "Which offer?")?;
        let id = host.id()?;
        let stored = begun(&host, &id, Verdict::Approve)?;
        Receipts::new(&host.directory).begin(&stored)?;
        let path = receipts(&host);
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        assert!(inspect(&host, &id).is_err());
        assert!(answer(&host, &id, Verdict::Approve).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        let entry = fs::read_dir(&path)?.next().ok_or("receipt file")??;
        fs::write(entry.path(), b"{}")?;
        assert!(inspect(&host, &id).is_err());
        assert!(answer(&host, &id, Verdict::Approve).is_err());
        Ok(())
    }
}

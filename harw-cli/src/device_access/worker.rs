//! The one process that creates requests before an access ends and applies
//! recorded decisions.
//!
//! No list lock is held while a role, membership or permission is written.
//! After an error the current state is read again, and only a successful read
//! that proves a change ends the request as failed. Everything else is tried
//! again later, until the recorded end has passed.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_protocol::{
    device_access::{
        Approval, AssistantAccess, Choice, End, FailureCode, Kind, RequestId, State, Term,
    },
    uia::AssistantCapability,
};
use harw_session_host::HostError;
use harw_types::PermissionTier;
use jiff::Timestamp;
use tokio::{sync::watch, task::JoinHandle};

use super::{
    Desk, Device, Draft, IDENTITY_TAKEN, Mounted, RESTART_REQUIRED, Standing, WorkerLock, World,
    audit, changed, enrolled_key, grant_matches, grant_now, inadmissible, join_draft, role_applied,
    set_failure, standing, take_worker_lock, unix_now,
};
use super::{
    ledger::{Book, Identity, MAX_OPEN, Stored, has_assistant},
    terms::{end_of, owner_only, renewable, wire_order},
};
use crate::personal_uia_grant::{ReviewedGrant, normalized_permissions};

/// How often a decision made by another process is looked for.
const TICK: Duration = Duration::from_secs(2);
/// How often access that is about to end is looked for.
const PERIOD: Duration = Duration::from_secs(300);
const FIRST_PAUSE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

type Seen = (Option<Identity>, Option<(u64, i64, i64, u64)>);

/// Growing pauses of approved rows that could not be applied yet.
pub(super) type Pauses = HashMap<RequestId, Pause>;

pub(super) struct Pause {
    until: Instant,
    length: Duration,
}

/// Applies decisions while the gateway runs. Only one process does this for a
/// profile at a time.
pub(crate) struct Worker {
    desk: Arc<Desk>,
}

impl Worker {
    pub(super) fn new(desk: Arc<Desk>) -> Self {
        Self { desk }
    }

    /// Run until `stop` is true or its sender is gone. A pass that has started
    /// is finished first, and the worker lock is held until then.
    pub(crate) fn spawn(self, stop: watch::Receiver<bool>) -> JoinHandle<()> {
        tokio::spawn(self.run(stop))
    }

    async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut lock: Option<Arc<WorkerLock>> = None;
        let mut pauses = Pauses::new();
        // The list of requests, and the new devices waiting for one.
        let mut last: Option<(Instant, Seen)> = None;
        let mut warned = false;
        while !*stop.borrow() {
            if lock.is_none() {
                // A previous gateway process may still be finishing.
                match take_worker_lock(&self.desk.remote_dir) {
                    Ok(taken) => lock = taken.map(Arc::new),
                    Err(_) if !warned => {
                        warned = true;
                        tracing::warn!("the device access worker lock is unusable");
                    }
                    Err(_) => {}
                }
            }
            if let Some(held) = &lock {
                // Sampled before the pass, so that no later change is missed.
                let identity = (
                    self.desk.ledger.identity(),
                    crate::admin::enroll::pending_mark(&self.desk.home),
                );
                let now = Instant::now();
                let due = last.is_none_or(|(at, seen)| {
                    now.saturating_duration_since(at) >= PERIOD || seen != identity
                }) || pauses.values().any(|pause| pause.until <= now);
                if due {
                    let desk = Arc::clone(&self.desk);
                    let held = Arc::clone(held);
                    let mut current = std::mem::take(&mut pauses);
                    let pass = tokio::task::spawn_blocking(move || {
                        let _held = held;
                        let complete = desk.pass(&mut current);
                        (current, complete)
                    })
                    .await;
                    let complete = match pass {
                        Ok((next, complete)) => {
                            pauses = next;
                            complete
                        }
                        Err(_) => {
                            tracing::warn!("a device access pass ended unexpectedly");
                            true
                        }
                    };
                    // A short lock conflict is no reason to wait for minutes.
                    last = complete.then_some((now, identity));
                }
            }
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return,
                () = tokio::time::sleep(TICK) => {}
            }
        }
    }
}

/// How far an approved change has come, from one successful read.
enum Fit<T> {
    /// Exactly the approved state.
    InEffect,
    /// Still what the owner reviewed.
    Ready(T),
    /// Proven to be something else.
    Failed(FailureCode),
    Unknown,
}

pub(super) enum Applied {
    Done,
    Failed(FailureCode),
    Later,
}

enum GrantStep {
    Membership,
    Grant(Box<ReviewedGrant>),
}

impl Desk {
    /// One look at requests and decisions. False asks for a prompt repetition.
    pub(super) fn pass(&self, pauses: &mut Pauses) -> bool {
        let refreshed = self.refresh(unix_now());
        if let Err(error) = &refreshed
            && !matches!(error, HostError::Busy(_))
        {
            tracing::warn!("device access requests could not be updated");
        }
        let applied = self.apply_all(pauses);
        !matches!(refreshed, Err(HostError::Busy(_))) && !matches!(applied, Err(HostError::Busy(_)))
    }

    /// Close outdated requests and create the due ones, in one write.
    pub(super) fn refresh(&self, now: i64) -> Result<(), HostError> {
        let seen = self.ledger.load()?;
        let world = self.world()?;
        let mut next = seen.clone();
        for stored in seen.open.iter().filter(|row| row.row.state == State::Open) {
            let closed = if now >= stored.row.closes_unix {
                State::Lapsed
            } else if matches!(standing(stored, &world), Standing::Changed) {
                State::Superseded
            } else {
                continue;
            };
            next.change(&stored.row.id, |stored| stored.row.state = closed)?;
        }
        self.add_roles(&mut next, &world, now)?;
        add_renewals(&mut next, &world, now)?;
        self.add_joins(&mut next, &world, now)?;
        if next == seen {
            return Ok(());
        }
        self.ledger.update(|book| {
            if *book != seen {
                return Err(changed());
            }
            *book = next;
            Ok(())
        })
    }

    fn add_roles(&self, book: &mut Book, world: &World, now: i64) -> Result<(), HostError> {
        let Some(Ok(ends)) = self.effects.as_ref().map(|effects| effects.role_ends()) else {
            return Ok(());
        };
        for (record, end) in ends {
            let End::At(at) = end else {
                continue;
            };
            let Some(device) = world.policy.devices.iter().find(|device| {
                let current = &device.member.record;
                current.device == record.device
                    && current.node_id == record.node_id
                    && current.tier == record.tier
                    && device.role_end == Some(end)
            }) else {
                continue;
            };
            let role = record.tier;
            let waiting = book
                .open
                .iter()
                .any(|stored| waiting_role(stored, device, end));
            if role == PermissionTier::Owner
                || !renewable(now, at, role_duration(book, device, end))
                || (!waiting && role_requested(book, device, end))
            {
                continue;
            }
            // Approving the role alone would leave the device without its
            // assistant, so both ended rights share one request. It replaces
            // the undecided ones made before the end.
            let ended = (at <= now)
                .then(|| {
                    world.assistants.iter().find_map(|mounted| {
                        ended_access(book, mounted, device, now).map(|rights| (mounted, rights))
                    })
                })
                .flatten();
            if waiting && ended.is_none() {
                continue;
            }
            if let Some((mounted, _)) = &ended {
                let replaced: Vec<RequestId> = book
                    .open
                    .iter()
                    .filter(|stored| {
                        waiting_role(stored, device, end)
                            || (stored.row.kind == Kind::Renewal
                                && stored.row.state == State::Open
                                && requests(stored, mounted, device))
                    })
                    .map(|stored| stored.row.id.clone())
                    .collect();
                for id in replaced {
                    book.change(&id, |stored| stored.row.state = State::Superseded)?;
                }
            }
            let draft = Draft {
                kind: Kind::Role,
                device,
                assistant: ended,
                requested_role: Some(role),
                asked: false,
            };
            add(book, draft, now)?;
        }
        Ok(())
    }

    fn add_joins(&self, book: &mut Book, world: &World, now: i64) -> Result<(), HostError> {
        let Some(Ok(waiting)) = self.effects.as_ref().map(|effects| effects.waiting()) else {
            return Ok(());
        };
        for enrollment in &waiting {
            let Ok(key) = enrolled_key(enrollment) else {
                continue;
            };
            let requested = book.rows().any(|stored| {
                stored.row.kind == Kind::Join
                    && stored.row.state != State::Superseded
                    && stored.row.subject.node == enrollment.node
                    && stored.key_fingerprint == key
            });
            if requested || !has_room(book) {
                continue;
            }
            let draft = join_draft(book, enrollment, now)?;
            if !world.policy.knows(&draft.row.subject) && draft.is_valid() {
                book.open.push(draft);
            }
        }
        Ok(())
    }

    /// Bring every approved row closer to its recorded end.
    fn apply_all(&self, pauses: &mut Pauses) -> Result<(), HostError> {
        let book = self.ledger.load()?;
        let applying: Vec<&Stored> = book
            .open
            .iter()
            .filter(|stored| stored.row.state == State::Applying)
            .collect();
        pauses.retain(|id, _| applying.iter().any(|stored| stored.row.id == *id));
        for stored in applying {
            let id = &stored.row.id;
            if pauses
                .get(id)
                .is_some_and(|pause| pause.until > Instant::now())
            {
                continue;
            }
            match self.apply_row(stored) {
                Ok(true) => {
                    pauses.remove(id);
                }
                // Any error leaves the recorded decision as it is.
                Ok(false) | Err(_) => {
                    let length = pauses
                        .get(id)
                        .map_or(FIRST_PAUSE, |pause| (pause.length * 2).min(LONGEST_PAUSE));
                    pauses.insert(
                        id.clone(),
                        Pause {
                            until: Instant::now() + length,
                            length,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    /// Apply one decision with its recorded end. True once the row is closed.
    fn apply_row(&self, stored: &Stored) -> Result<bool, HostError> {
        let decision = stored.row.decision.as_ref().ok_or_else(changed)?;
        let (Choice::Approve(approval), Some(end)) = (&decision.choice, decision.end) else {
            return Err(changed());
        };
        if matches!(end, End::At(at) if at <= unix_now()) {
            return self.close(stored, State::Lapsed, None);
        }
        if matches!(stored.row.kind, Kind::Role | Kind::Join) && !stored.role_done {
            match self.apply_role_part(stored, approval, end)? {
                Applied::Done => {
                    let more = has_assistant(&decision.choice);
                    let done = self.ledger.update(|book| {
                        book.change(&stored.row.id, |stored| role_applied(stored, more))
                    })?;
                    if !more {
                        self.record_outcome(&done);
                        return Ok(true);
                    }
                }
                Applied::Failed(code) => return self.close(stored, State::Failed, Some(code)),
                Applied::Later => return Ok(false),
            }
        }
        if let Some(access) = &approval.assistant {
            match self.apply_assistant_part(stored, approval, access, end) {
                Applied::Done => {}
                Applied::Failed(code) => return self.close(stored, State::Failed, Some(code)),
                Applied::Later => return Ok(false),
            }
        }
        self.close(stored, State::Applied, None)
    }

    fn close(
        &self,
        stored: &Stored,
        state: State,
        failure: Option<FailureCode>,
    ) -> Result<bool, HostError> {
        let closed = self.ledger.update(|book| {
            book.change(&stored.row.id, |stored| {
                stored.row.state = state;
                set_failure(stored, failure);
            })
        })?;
        self.record_outcome(&closed);
        Ok(true)
    }

    pub(super) fn record_outcome(&self, stored: &Stored) {
        if let Some(decision) = &stored.row.decision {
            audit(&self.home, &decision.by, stored.row.kind, stored.row.state);
        }
    }

    pub(super) fn apply_role_part(
        &self,
        stored: &Stored,
        approval: &Approval,
        end: End,
    ) -> Result<Applied, HostError> {
        match self.role_fit(stored, approval, end) {
            Fit::InEffect => return Ok(Applied::Done),
            Fit::Failed(code) => return Ok(Applied::Failed(code)),
            Fit::Unknown => return Ok(Applied::Later),
            Fit::Ready(()) => {}
        }
        let (Some(effects), Some(role)) = (&self.effects, approval.role) else {
            return Ok(Applied::Later);
        };
        // No guard of this process is alive here: the effect waits for the
        // exclusive policy lock.
        let result = if stored.row.kind == Kind::Join {
            let enrollment = stored.enrollment.as_ref().ok_or_else(inadmissible)?;
            effects.apply_join(enrollment, role, approval.approvals, end)
        } else {
            effects.apply_role(&stored.row.subject.device, role, end)
        };
        let Err(error) = result else {
            return Ok(Applied::Done);
        };
        Ok(match self.role_fit(stored, approval, end) {
            Fit::InEffect => Applied::Done,
            Fit::Failed(code) => Applied::Failed(code),
            Fit::Ready(()) | Fit::Unknown => {
                // Proven before the first write, and no retry can change it.
                if matches!(&error, HostError::Denied(text) if text == IDENTITY_TAKEN) {
                    return Ok(Applied::Failed(FailureCode::Internal));
                }
                if matches!(&error, HostError::Busy(text) if text == RESTART_REQUIRED) {
                    self.ledger.update(|book| {
                        book.change(&stored.row.id, |stored| {
                            set_failure(stored, Some(FailureCode::RestartRequired));
                        })
                    })?;
                }
                Applied::Later
            }
        })
    }

    fn role_fit(&self, stored: &Stored, approval: &Approval, end: End) -> Fit<()> {
        let row = &stored.row;
        let subject = &row.subject;
        let join = row.kind == Kind::Join;
        let Ok(policy) = self.policy() else {
            return Fit::Unknown;
        };
        let mut records = policy
            .known
            .iter()
            .filter(|record| record.node_id == subject.node || record.device == subject.device);
        let Some(record) = records.next() else {
            return if join {
                Fit::Ready(())
            } else {
                Fit::Failed(FailureCode::Revoked)
            };
        };
        if records.next().is_some() {
            return Fit::Unknown;
        }
        if record.node_id != subject.node || record.device != subject.device {
            return Fit::Failed(FailureCode::SubjectChanged);
        }
        // A device revoked in the meantime never returns through an old
        // decision.
        if record.revoked {
            return Fit::Failed(FailureCode::Revoked);
        }
        let Some(device) = policy.device(subject) else {
            return Fit::Failed(FailureCode::SubjectChanged);
        };
        let Some(current_end) = device.role_end else {
            return Fit::Unknown;
        };
        if device.member.key_fingerprint != stored.key_fingerprint
            || record.approve_optin != approval.approvals
        {
            return Fit::Failed(FailureCode::SubjectChanged);
        }
        let (current, reviewed) = (Some(record.tier), row.current_role);
        let old_end = Some(current_end) == stored.role_end;
        if current == approval.role && current_end == end {
            return Fit::InEffect;
        }
        if join {
            return Fit::Failed(FailureCode::SubjectChanged);
        }
        // `DeviceRegistry::set_role` writes the end first for a higher or the
        // same role, else the role first. A crash in between leaves exactly
        // one of these two states, and repeating the change completes it.
        let half_written = if approval.role >= reviewed {
            current == reviewed && current_end == end
        } else {
            current == approval.role && old_end
        };
        if half_written || (current == reviewed && old_end) {
            Fit::Ready(())
        } else {
            Fit::Failed(FailureCode::SubjectChanged)
        }
    }

    fn apply_assistant_part(
        &self,
        stored: &Stored,
        approval: &Approval,
        access: &AssistantAccess,
        end: End,
    ) -> Applied {
        let device = &stored.row.subject.device;
        // A missing membership is issued once, then the state is read again.
        for _ in 0..2 {
            match self.grant_fit(stored, approval, access, end) {
                Fit::InEffect => return Applied::Done,
                Fit::Failed(code) => return Applied::Failed(code),
                Fit::Unknown => return Applied::Later,
                Fit::Ready(GrantStep::Membership) => {
                    let issued = stored.user.as_ref().is_some_and(|user| {
                        let mut issue = || {
                            self.registry
                                .issue_same_owner(device, stored.key_fingerprint, user)
                                .is_ok()
                        };
                        match &self.effects {
                            Some(effects) => effects.membership_change(device, &mut issue),
                            None => issue(),
                        }
                    });
                    if !issued {
                        // The next attempt reads the state again.
                        return Applied::Later;
                    }
                }
                Fit::Ready(GrantStep::Grant(reviewed)) => {
                    let written = self.assistants.apply(
                        device,
                        &access.instance,
                        &reviewed,
                        &access.permissions,
                        end,
                    );
                    if written.is_ok() {
                        return Applied::Done;
                    }
                    return match self.grant_fit(stored, approval, access, end) {
                        Fit::InEffect => Applied::Done,
                        Fit::Failed(code) => Applied::Failed(code),
                        Fit::Ready(_) | Fit::Unknown => Applied::Later,
                    };
                }
            }
        }
        Applied::Later
    }

    fn grant_fit(
        &self,
        stored: &Stored,
        approval: &Approval,
        access: &AssistantAccess,
        end: End,
    ) -> Fit<GrantStep> {
        const CHANGED: FailureCode = FailureCode::SubjectChanged;

        let row = &stored.row;
        let Some(original) = &stored.grant else {
            return Fit::Unknown;
        };
        let Ok(world) = self.world() else {
            return Fit::Unknown;
        };
        let Some(device) = world.policy.device(&row.subject) else {
            let mut records = world.policy.known.iter().filter(|record| {
                record.node_id == row.subject.node || record.device == row.subject.device
            });
            return match (records.next(), records.next()) {
                (Some(_), Some(_)) => Fit::Unknown,
                (Some(record), None) if !record.revoked => Fit::Failed(CHANGED),
                _ => Fit::Failed(FailureCode::Revoked),
            };
        };
        let member = &device.member;
        if member.key_fingerprint != stored.key_fingerprint
            || Some(member.record.tier) != approval.role.or(row.current_role)
        {
            return Fit::Failed(CHANGED);
        }
        // The owner reviewed the approval permission too, and some rights need
        // it. For a role this was checked before the role was changed.
        if row.kind != Kind::Role && member.record.approve_optin != stored.approvals {
            return Fit::Failed(CHANGED);
        }
        let Some(mounted) = world.assistant(original) else {
            // Without this an approval until revoked would wait forever.
            return if world.gone.contains(&original.instance) {
                Fit::Failed(CHANGED)
            } else {
                Fit::Unknown
            };
        };
        let mut reviewed = original.clone();
        let membership = match (&member.member, original.membership_revision) {
            (Some(membership), expected) => {
                if Some(&membership.user_id) != stored.user.as_ref()
                    || expected.is_some_and(|revision| revision != membership.issued_revision)
                {
                    return Fit::Failed(CHANGED);
                }
                reviewed.membership_revision = Some(membership.issued_revision);
                membership
            }
            (None, None) if !member.barred => return Fit::Ready(GrantStep::Membership),
            (None, _) => return Fit::Failed(FailureCode::Revoked),
        };
        let state = mounted
            .grant(&member.record.device)
            .map(|(_, state, _)| state);
        let next = original
            .grant_revision
            .map_or(1, |revision| revision.get().saturating_add(1));
        if state.is_some_and(|state| {
            state.revision.get() == next
                && grant_matches(state, membership)
                && end_of(state.expires_at) == end
                && wire_order(&state.capabilities) == access.permissions
        }) {
            return Fit::InEffect;
        }
        match grant_now(mounted, member) {
            Ok(current) if current == reviewed => Fit::Ready(GrantStep::Grant(Box::new(reviewed))),
            Ok(current) if current.revoked && !reviewed.revoked => {
                Fit::Failed(FailureCode::Revoked)
            }
            Ok(_) => Fit::Failed(CHANGED),
            Err(_) => Fit::Unknown,
        }
    }
}

fn has_room(book: &Book) -> bool {
    let room = book.open.len() < MAX_OPEN;
    if !room {
        tracing::warn!("too many open device access requests, no new one is created");
    }
    room
}

/// One request that cannot be shown must not block all others.
fn add(book: &mut Book, draft: Draft<'_>, now: i64) -> Result<(), HostError> {
    if has_room(book) {
        let stored = draft.stored(book, now)?;
        if stored.is_valid() {
            book.open.push(stored);
        }
    }
    Ok(())
}

/// The duration the current role end was approved with, else the default.
fn role_duration(book: &Book, device: &Device, end: End) -> Option<i64> {
    let record = &device.member.record;
    let approved = book.decided.iter().rev().find_map(|stored| {
        let decision = stored.row.decision.as_ref()?;
        let End::At(at) = decision.end.filter(|decided| *decided == end)? else {
            return None;
        };
        (stored.row.state == State::Applied
            && matches!(stored.row.kind, Kind::Role | Kind::Join)
            && stored.row.subject.device == record.device
            && stored.row.subject.node == record.node_id)
            .then(|| at.saturating_sub(decision.at_unix))
    });
    approved.or_else(|| match book.default_term(record.tier) {
        Term::Seconds(seconds) => Some(i64::from(seconds)),
        Term::UntilRevoked => None,
    })
}

/// Whether this role end already has its request, also a refused or lapsed one.
/// A superseded request was replaced by a change and does not count.
fn role_requested(book: &Book, device: &Device, end: End) -> bool {
    let record = &device.member.record;
    book.rows().any(|stored| {
        let row = &stored.row;
        row.kind == Kind::Role
            && row.subject.device == record.device
            && row.subject.node == record.node_id
            && (stored.is_open()
                || (row.state != State::Superseded
                    && row.requested_role == Some(record.tier)
                    && row.current_role == Some(record.tier)
                    && stored.role_end == Some(end)))
    })
}

/// Whether the worker asked for this role alone, before it ended, and nobody
/// has decided yet.
fn waiting_role(stored: &Stored, device: &Device, end: End) -> bool {
    let row = &stored.row;
    let record = &device.member.record;
    row.kind == Kind::Role
        && row.state == State::Open
        && !stored.asked
        && row.assistant.is_none()
        && row.subject.device == record.device
        && row.subject.node == record.node_id
        && row.requested_role == Some(record.tier)
        && row.current_role == Some(record.tier)
        && stored.role_end == Some(end)
}

/// Whether the request is about exactly the stored grant of this device.
fn requests(stored: &Stored, mounted: &Mounted, device: &Device) -> bool {
    let record = &device.member.record;
    stored.grant.as_ref().is_some_and(|grant| {
        grant.device == record.device
            && grant.instance == mounted.record.instance
            && grant.grant_revision
                == mounted
                    .grant(&record.device)
                    .map(|(_, state, _)| state.revision)
    })
}

/// The rights of a stored timed grant that may be renewed now.
fn renewable_access(
    mounted: &Mounted,
    device: &Device,
    now: i64,
) -> Option<Vec<AssistantCapability>> {
    let member = device.member.member.as_ref()?;
    let (_, state, changed_at) = mounted.grant(&member.device)?;
    let End::At(end) = end_of(state.expires_at) else {
        return None;
    };
    let original = changed_at
        .map(Timestamp::as_second)
        .and_then(|start| end.checked_sub(start))
        .filter(|duration| *duration > 0);
    if !grant_matches(state, member)
        || member.user_id != mounted.record.instance.scope.user_id
        || !renewable(now, end, original)
    {
        return None;
    }
    // A former Owner device keeps no right that needs that role.
    let record = &device.member.record;
    let owner = record.tier == PermissionTier::Owner && record.approve_optin;
    let rights: Vec<_> = wire_order(&state.capabilities)
        .into_iter()
        .filter(|right| {
            *right != AssistantCapability::ManageDevices && (owner || !owner_only(*right))
        })
        .collect();
    normalized_permissions(&rights).is_ok().then_some(rights)
}

/// The rights of an ended grant that no closed request has covered yet.
fn ended_access(
    book: &Book,
    mounted: &Mounted,
    device: &Device,
    now: i64,
) -> Option<Vec<AssistantCapability>> {
    let (_, state, _) = mounted.grant(&device.member.record.device)?;
    let ended = matches!(end_of(state.expires_at), End::At(end) if end <= now);
    let covered = book.rows().any(|stored| {
        let replaceable = stored.row.kind == Kind::Renewal && stored.row.state == State::Open;
        stored.row.state != State::Superseded && !replaceable && requests(stored, mounted, device)
    });
    if !ended || covered {
        return None;
    }
    renewable_access(mounted, device, now)
}

/// One request for each grant revision, whatever became of it. A superseded
/// request was replaced by a change of the device and does not count.
fn add_renewals(book: &mut Book, world: &World, now: i64) -> Result<(), HostError> {
    for mounted in &world.assistants {
        // The role comes first. Without it the membership is not valid.
        for device in world
            .policy
            .devices
            .iter()
            .filter(|device| !device.member.ended && device.role_end.is_some())
        {
            let Some(rights) = renewable_access(mounted, device, now) else {
                continue;
            };
            let requested = book.rows().any(|stored| {
                stored.row.state != State::Superseded && requests(stored, mounted, device)
            });
            if requested {
                continue;
            }
            let draft = Draft {
                kind: Kind::Renewal,
                device,
                assistant: Some((mounted, rights)),
                requested_role: None,
                asked: false,
            };
            add(book, draft, now)?;
        }
    }
    Ok(())
}

//! Serves the owner's hosted sessions to a device with the separate right to
//! see them. The host admits a review with the conversation right, so this
//! provider additionally proves an approving Owner device and exactly the
//! granted right and scope before it reads any session.
//!
//! Steering and cancelling are two more rights. No other right implies one of
//! them, and they count only for selected sessions, never for all. Each change
//! needs its own review and acts at most once: the host keeps a receipt for the
//! request ID and answers it before anything else. The text runs with the
//! authority of the session, and no change answers an approval.
//!
//! Only the sessions of this coordinator are served. A foreign, missing or
//! isolated session looks the same, and no ID, title or text is logged.
//!
//! A visit runs inside a delivery that holds the device policy, the membership
//! and the grant store shared. Take no exclusive lock on them here, publish
//! nothing and open no `Target`.

use std::{
    collections::HashMap,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Instant,
};

use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_REVIEW_SECS, ASSISTANT_SESSION_CONTROL_HOURS, AssistantInstanceRef,
        AssistantSessionAction as Action, AssistantSessionChange as Change,
        AssistantSessionControlState, AssistantSessionGrant, AssistantSessionReceipt,
        AssistantSessionReply as Reply, AssistantSessionRequest as Request,
        AssistantSessionResult as Outcome, AssistantSessionRight as Right,
        AssistantSessionScope as Scope,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantSessionControlProvider, HostError,
    host::session_control::{
        ControlChange, ControlOutcome, ControlRequest, ControlState, SessionController,
        session_revision,
    },
    membership::VerifiedUserMembership,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::{PersonalUiaGrantStore, SessionAccess},
};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::{Mount, MountedInstance};
use crate::{
    admin::audit,
    personal_uia_grant::require_delegate_owner,
    personal_uia_provision::open_private,
    personal_uia_sessions::{Sessions, conversations, transcript_root},
    personal_uia_workbench::setup::{Source, identity},
};

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

struct Mounted {
    instance: MountedInstance,
    source: Source,
    grants: Arc<PersonalUiaGrantStore>,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Mounted>,
    catalog: Arc<PersonalUiaCatalog>,
    /// Fixed while this host runs, like the place where it writes.
    transcripts: PathBuf,
    epoch: u64,
    controller: SessionController,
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
            grants: Arc::new(grants),
        };
        if instances.insert(mounted.instance.clone(), entry).is_some() {
            return Err(HostError::Revoked);
        }
    }
    crate::personal_uia_chat_tools::install_session_controller(
        mount.remote_dir,
        mount.host.session_controller(),
    );
    mount
        .host
        .install_persistent_uia_session_control(Arc::new(Fleet {
            instances,
            catalog: Arc::clone(mount.catalog),
            transcripts: transcript_root(mount.home, mount.remote_dir)?,
            epoch: mount.host.epoch(),
            controller: mount.host.session_controller(),
        }))
}

impl AssistantSessionControlProvider for Fleet {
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
        Visit {
            fleet: self,
            mounted,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
            attached,
        }
        .answer(request)
    }
}

/// Whether the request names this coordinator, the only node served here.
fn served(request: &Request) -> bool {
    request.node == request.instance.coordinator.node
}

/// A right to act.
fn acts(right: Right) -> bool {
    matches!(right, Right::Steer | Right::Cancel)
}

/// Whether `access` holds the right. One to act needs selected sessions.
fn holds(access: &SessionAccess, right: Right) -> bool {
    access.rights.contains(&right)
        && (!acts(right) || matches!(access.scope, Scope::Selected { .. }))
}

/// The right that this action needs and `access` does not give, if any. An
/// action without one exact session is limited to the scope by its reader.
fn missing(access: Option<&SessionAccess>, action: &Action) -> Option<Right> {
    let right = action.right()?;
    let granted = access.is_some_and(|access| {
        holds(access, right)
            && action
                .session()
                .is_none_or(|session| access.scope.covers(session))
    });
    (!granted).then_some(right)
}

/// The stored access as one entry for each right. A right to act lasts until it
/// is revoked, but a reply confirms it for one day at most.
fn reported(
    access: Option<&SessionAccess>,
    revision: NonZeroU64,
    checked: Timestamp,
    grant_end: Timestamp,
) -> Vec<AssistantSessionGrant> {
    let acting = checked
        .checked_add(SignedDuration::from_hours(ASSISTANT_SESSION_CONTROL_HOURS))
        .map_or(grant_end, |end| end.min(grant_end));
    access.map_or_else(Vec::new, |access| {
        access
            .rights
            .iter()
            .filter(|right| holds(access, **right))
            .map(|right| AssistantSessionGrant {
                right: *right,
                revision,
                scope: access.scope.clone(),
                expires_at: if acts(*right) { acting } else { grant_end },
            })
            .collect()
    })
}

/// The host as far as a change needs it.
trait Controls {
    /// The stored answer to this request. Never acts.
    fn receipt(&self, request: &ControlRequest<'_>) -> Result<Option<ControlOutcome>, HostError>;
    /// Acts at most once for each request ID.
    fn apply(&self, request: &ControlRequest<'_>) -> Result<ControlOutcome, HostError>;
}

impl Controls for SessionController {
    fn receipt(&self, request: &ControlRequest<'_>) -> Result<Option<ControlOutcome>, HostError> {
        SessionController::receipt(self, request)
    }

    fn apply(&self, request: &ControlRequest<'_>) -> Result<ControlOutcome, HostError> {
        SessionController::apply(self, request)
    }
}

/// Who asks for a change, and how it reaches the host.
struct Control<'a> {
    member: &'a VerifiedUserMembership,
    grant_end: Timestamp,
    host: &'a dyn Controls,
    /// Repeats every check of the visit, directly before the effect.
    current: &'a dyn Fn() -> Result<(), HostError>,
}

impl Control<'_> {
    /// One review for the exact change of a session as it is now.
    fn preview(
        &self,
        request: &Request,
        change: &Change,
        opened: Timestamp,
        sessions: &Sessions<'_>,
    ) -> Result<Outcome, HostError> {
        let current_revision = sessions
            .find(change.session())?
            .map(|row| session_revision(row.updated_at));
        let expected = match change {
            Change::Steer { expected, .. } | Change::Cancel { expected, .. } => *expected,
        };
        if current_revision != Some(expected) {
            return Ok(Outcome::Conflict { current_revision });
        }
        let review_until = review_end(opened, self.grant_end)?;
        Ok(Outcome::Review {
            review: review(self.member, request, change, review_until)?
                .to_hex()
                .to_string(),
            review_until,
        })
    }

    /// Change the session once. A stored receipt comes first: its request can
    /// no longer act, so it needs neither its review nor the session.
    fn apply<'s>(
        &self,
        request: &Request,
        order: &Order<'_>,
        opened: Timestamp,
        sessions: impl FnOnce() -> Result<Sessions<'s>, HostError>,
    ) -> Result<Outcome, HostError> {
        let (expected, change) = match order.change {
            Change::Steer { expected, text, .. } => (*expected, ControlChange::Steer { text }),
            Change::Cancel { expected, .. } => (*expected, ControlChange::Stop),
        };
        let control = ControlRequest {
            instance: &request.instance,
            member: self.member,
            request_id: order.request_id,
            session: order.change.session(),
            expected,
            change,
            valid_until: order.review_until,
        };
        if let Some(known) = self.host.receipt(&control)? {
            return Ok(applied(order.request_id, known));
        }
        let shown = review(self.member, request, order.change, order.review_until)?;
        // The hashes are compared in constant time.
        if !timely(opened, order.review_until)
            || !blake3::Hash::from_hex(order.review).is_ok_and(|given| given == shown)
        {
            return Err(HostError::Revoked);
        }
        // Only this look leaves out the conversations of the assistants.
        if sessions()?.find(order.change.session())?.is_none() {
            return Ok(Outcome::Conflict {
                current_revision: None,
            });
        }
        (self.current)()?;
        Ok(applied(order.request_id, self.host.apply(&control)?))
    }
}

/// The parts of one confirmed change.
struct Order<'a> {
    change: &'a Change,
    request_id: &'a str,
    review: &'a str,
    review_until: Timestamp,
}

fn applied(request_id: &str, outcome: ControlOutcome) -> Outcome {
    use AssistantSessionControlState as State;
    match outcome {
        ControlOutcome::Conflict { current } => Outcome::Conflict {
            current_revision: current,
        },
        ControlOutcome::Receipt(receipt) => Outcome::Applied {
            receipt: AssistantSessionReceipt {
                request_id: request_id.to_owned(),
                session: receipt.session,
                state: match receipt.state {
                    ControlState::Requested => State::Requested,
                    ControlState::Accepted => State::Accepted,
                    ControlState::Ended => State::Ended,
                    ControlState::AlreadyEnded => State::AlreadyEnded,
                    ControlState::OutcomeUnknown => State::OutcomeUnknown,
                },
                recorded_at: receipt.recorded_at,
                replay: receipt.replay,
            },
        },
    }
}

/// Lives only in this process. A restart voids every open review.
fn review_key() -> Result<&'static [u8; 32], HostError> {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(key);
    }
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| HostError::Revoked)?;
    Ok(KEY.get_or_init(|| key))
}

/// Bound to the device, its grant and every field of the change.
fn review(
    member: &VerifiedUserMembership,
    request: &Request,
    change: &Change,
    until: Timestamp,
) -> Result<blake3::Hash, HostError> {
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.session-control-review/v1",
        &request.instance,
        &member.device,
        member.key_fingerprint,
        request.grant_revision,
        request.config_revision,
        change,
        until,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(blake3::keyed_hash(review_key()?, &bytes))
}

/// One review from `from` on, but never longer than the grant.
fn review_end(from: Timestamp, grant_end: Timestamp) -> Result<Timestamp, HostError> {
    from.checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
        .map(|end| end.min(grant_end))
        .map_err(|_| HostError::Revoked)
}

fn timely(now: Timestamp, review_until: Timestamp) -> bool {
    now < review_until
        && review_until.duration_since(now) <= SignedDuration::from_secs(ASSISTANT_REVIEW_SECS)
}

/// Answer inside `access`. `sessions` opens the sources and runs only for an
/// action which the access permits. Only a permitted Apply reaches `control`
/// with an effect.
fn read<'a>(
    access: Option<&SessionAccess>,
    request: &Request,
    opened: Timestamp,
    control: &Control<'_>,
    sessions: impl FnOnce() -> Result<Sessions<'a>, HostError>,
) -> Result<Outcome, HostError> {
    if !served(request) {
        return Ok(Outcome::Unsupported {});
    }
    if let Some(right) = missing(access, &request.action) {
        return Ok(Outcome::NotGranted { right });
    }
    // Without an access only an inspection gets here.
    let Some(access) = access else {
        return Ok(Outcome::Rights {});
    };
    match &request.action {
        Action::Inspect {} => Ok(Outcome::Rights {}),
        Action::List { offset } => {
            let page = sessions()?.list(&access.scope, *offset, opened)?;
            Ok(Outcome::Sessions {
                rows: page.rows,
                next_offset: page.next_offset,
            })
        }
        Action::History { session, before } => {
            let history = sessions()?.history(session, *before, opened)?;
            Ok(Outcome::History {
                session: session.clone(),
                rows: history.rows,
                next: history.next,
            })
        }
        Action::Follow { session, after } => {
            // The messages of a followed session need their own right.
            let with_text =
                access.rights.contains(&Right::ReadHistory) && access.scope.covers(session);
            let followed = sessions()?.follow(session, *after, with_text, opened)?;
            Ok(Outcome::Followed {
                session: session.clone(),
                rows: followed.rows,
                next: followed.next,
                ended: followed.ended,
                state: Some(followed.state),
                state_at: Some(followed.state_at),
            })
        }
        Action::Notices { offset } => {
            let instance = &request.instance.key;
            let page = sessions()?.notices(instance, &access.scope, *offset, opened)?;
            Ok(Outcome::Notices {
                rows: page.rows,
                next_offset: page.next_offset,
            })
        }
        Action::Preview { change } => control.preview(request, change, opened, &sessions()?),
        Action::Apply {
            change,
            request_id,
            review,
            review_until,
        } => {
            let order = Order {
                change,
                request_id,
                review,
                review_until: *review_until,
            };
            control.apply(request, &order, opened, sessions)
        }
    }
}

/// The whole answer, valid for one review and never longer than the grant.
fn reply(
    request: &Request,
    rights: Vec<AssistantSessionGrant>,
    checked: Timestamp,
    grant_end: Timestamp,
    result: Outcome,
) -> Result<Reply, HostError> {
    let until = review_end(checked, grant_end)?;
    let reply = Reply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        config_revision: request.config_revision,
        grant_revision: request.grant_revision,
        // The session access is part of the device grant.
        sharing_revision: request.grant_revision,
        node: request.node.clone(),
        checked_at: checked,
        expires_at: until,
        rights,
        result,
    };
    reply
        .validate_for(request)
        .map_err(|_| HostError::Revoked)?;
    Ok(reply)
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

    /// The sight of sessions belongs only to an approving device of the owner.
    fn access(&self) -> Result<Option<SessionAccess>, HostError> {
        if require_delegate_owner(&self.mounted.source.remote, self.member).is_err() {
            return Ok(None);
        }
        self.mounted
            .grants
            .session_access(self.member, self.revision, self.expires_at, self.record)
    }

    fn answer(&self, request: &Request) -> Result<Projection, HostError> {
        self.current()?;
        if request
            .sharing_revision
            .is_some_and(|revision| revision != self.revision)
        {
            return Err(HostError::Revoked);
        }
        let started = Instant::now();
        let opened = Timestamp::now();
        let source = &self.mounted.source;
        let access = if served(request) {
            self.access()?
        } else {
            None
        };
        let control = Control {
            member: self.member,
            grant_end: self.expires_at,
            host: &self.fleet.controller,
            current: &|| {
                self.current()?;
                let unchanged = (self.attached)() && self.access()? == access;
                unchanged.then_some(()).ok_or(HostError::Revoked)
            },
        };
        let result = read(access.as_ref(), request, opened, &control, || {
            Ok(Sessions {
                records: RecordStore::new(&source.remote.join("host")),
                transcripts: &self.fleet.transcripts,
                epoch: Some(self.fleet.epoch),
                tenant: &self.member.tenant,
                own: conversations(&open_private(&source.remote)?, &self.fleet.catalog)?,
            })
        });
        if let Action::Apply { change, .. } = &request.action {
            self.audit(change, &result);
        }
        let result = result?;
        // Taken after the effect, whose receipt must not be newer.
        let checked = Timestamp::now();
        let rights = reported(access.as_ref(), self.revision, checked, self.expires_at);
        let reply = reply(request, rights, checked, self.expires_at, result)?;
        let until = reply.expires_at;
        // The clock may not have moved back while the sources were read.
        if opened > checked
            || !(self.attached)()
            || self.current().is_err()
            || !fresh(started, checked, until)
        {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: source.clone(),
            record: self.record.clone(),
            sight: access.map(|access| Sight {
                grants: Arc::clone(&self.mounted.grants),
                member: self.member.clone(),
                revision: self.revision,
                expires_at: self.expires_at,
                access,
            }),
            started,
            checked,
            until,
        };
        Ok((reply, Box::new(witness)))
    }

    /// One entry for each attempt, without a session, text, device or digest.
    fn audit(&self, change: &Change, result: &Result<Outcome, HostError>) {
        let kind = match change {
            Change::Steer { .. } => "steer",
            Change::Cancel { .. } => "cancel",
        };
        let outcome = match result {
            Ok(Outcome::Applied { receipt }) => json!(receipt.state),
            Ok(Outcome::Conflict { .. }) => json!("conflict"),
            Ok(Outcome::NotGranted { .. }) => json!("not_granted"),
            Ok(_) | Err(_) => json!("failed"),
        };
        audit::record(
            &self.mounted.source.home,
            "assistant_session_control",
            "remote",
            json!({"change": kind, "outcome": outcome}),
        );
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

/// The access that an answer was built from.
struct Sight {
    grants: Arc<PersonalUiaGrantStore>,
    member: VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    access: SessionAccess,
}

impl Sight {
    fn is_current(&self, source: &Source, record: &PersonalUiaRecord) -> bool {
        require_delegate_owner(&source.remote, &self.member).is_ok()
            && self
                .grants
                .session_access(&self.member, self.revision, self.expires_at, record)
                .is_ok_and(|access| access.as_ref() == Some(&self.access))
    }
}

struct Witness {
    source: Source,
    record: PersonalUiaRecord,
    /// Present if the reply reports any right.
    sight: Option<Sight>,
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
                .sight
                .as_ref()
                .is_some_and(|sight| !sight.is_current(&self.source, &self.record))
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use harw_protocol::HostedState;
    use harw_session_host::host::session_control::ControlReceipt;
    use harw_session_store::RecordKind;
    use harw_types::{DeviceId, NodeId, TenantId};

    use super::*;
    use crate::personal_uia_sessions::{
        PRIVATE_SESSIONS,
        fixture::{Host, TestResult, at, id, text},
    };

    const NODE: &str = "host";
    const EVERY: [Right; 6] = [
        Right::ObserveMetadata,
        Right::ReadHistory,
        Right::Follow,
        Right::ApprovalNotices,
        Right::Steer,
        Right::Cancel,
    ];
    /// The revision of every session that the fixture saves.
    const SAVED: u64 = 2_000_000;

    /// A host that records what reached it.
    #[derive(Default)]
    struct Chats {
        /// Every request is an earlier one.
        known: Cell<bool>,
        lost: Cell<bool>,
        effects: RefCell<Vec<(String, u64, Option<String>)>>,
    }

    fn receipt(request: &ControlRequest<'_>, replay: bool) -> ControlOutcome {
        ControlOutcome::Receipt(ControlReceipt {
            session: request.session.clone(),
            state: match request.change {
                ControlChange::Steer { .. } => ControlState::Accepted,
                ControlChange::Stop => ControlState::AlreadyEnded,
            },
            recorded_at: Timestamp::UNIX_EPOCH,
            replay,
        })
    }

    impl Controls for Chats {
        fn receipt(
            &self,
            request: &ControlRequest<'_>,
        ) -> Result<Option<ControlOutcome>, HostError> {
            Ok(self.known.get().then(|| receipt(request, true)))
        }

        fn apply(&self, request: &ControlRequest<'_>) -> Result<ControlOutcome, HostError> {
            let text = match request.change {
                ControlChange::Steer { text } => Some(text.to_owned()),
                ControlChange::Stop => None,
            };
            self.effects
                .borrow_mut()
                .push((request.request_id.to_owned(), request.expected, text));
            Ok(receipt(request, false))
        }
    }

    fn member(device: &str) -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: "account".into(),
            tenant: TenantId::try_from_str("acme")?,
            device: DeviceId::try_from_str(device)?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [3; 32],
            issued_revision: 1,
        })
    }

    /// Read as the device `phone` with a grant that never ends.
    fn read_with<'a>(
        chats: &Chats,
        access: Option<&SessionAccess>,
        request: &Request,
        opened: Timestamp,
        sessions: impl FnOnce() -> Result<Sessions<'a>, HostError>,
    ) -> TestResult<Outcome> {
        let member = member("phone")?;
        let control = Control {
            member: &member,
            grant_end: Timestamp::MAX,
            host: chats,
            current: &|| (!chats.lost.get()).then_some(()).ok_or(HostError::Revoked),
        };
        Ok(read(access, request, opened, &control, sessions)?)
    }

    fn request(node: &str, action: Action) -> TestResult<Request> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "issuer",
                        "issuer_key_fingerprint": vec![1_u8; 32],
                        "tenant": "acme",
                        "user_id": "account",
                    },
                    "instance_id": "one",
                },
                "coordinator": {
                    "node": NODE,
                    "key_fingerprint": vec![2_u8; 32],
                    "epoch": 4,
                },
            },
            "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 5,
            "grant_revision": 2,
            "sharing_revision": 2,
            "node": node,
            "action": action,
        }))?)
    }

    fn access(rights: &[Right], sessions: &[&str]) -> TestResult<SessionAccess> {
        Ok(SessionAccess {
            rights: rights.to_vec(),
            scope: Scope::Selected {
                sessions: sessions
                    .iter()
                    .map(|session| id(session))
                    .collect::<TestResult<_>>()?,
            },
        })
    }

    /// Build a complete answer and tell whether it opened any session source.
    fn answered(
        host: &Host,
        access: Option<&SessionAccess>,
        request: &Request,
    ) -> TestResult<(Outcome, bool)> {
        let chats = Chats::default();
        chats.known.set(true);
        answered_by(&chats, host, access, request)
    }

    fn answered_by(
        chats: &Chats,
        host: &Host,
        access: Option<&SessionAccess>,
        request: &Request,
    ) -> TestResult<(Outcome, bool)> {
        let opened = Cell::new(false);
        let result = read_with(chats, access, request, at(5000)?, || {
            opened.set(true);
            Ok(host.sessions())
        })?;
        let shown = access.filter(|_| served(request));
        let rights = reported(shown, request.grant_revision, at(5001)?, Timestamp::MAX);
        let reply = reply(request, rights, at(5001)?, Timestamp::MAX, result)?;
        assert_eq!(reply.expires_at, at(5001 + ASSISTANT_REVIEW_SECS)?);
        Ok((reply.result, opened.get()))
    }

    fn every_action() -> TestResult<Vec<(Action, Option<Right>)>> {
        let s1 = id("s1")?;
        let change = Change::Steer {
            session: s1.clone(),
            expected: 1,
            text: "Stop".into(),
        };
        let cancel = Change::Cancel {
            session: s1.clone(),
            expected: 1,
        };
        let apply = |change: Change| -> TestResult<Action> {
            Ok(Action::Apply {
                change,
                request_id: "change-1".into(),
                review: "cd".repeat(32),
                review_until: at(5050)?,
            })
        };
        Ok(vec![
            (Action::Inspect {}, None),
            (Action::List { offset: 0 }, Some(Right::ObserveMetadata)),
            (
                Action::History {
                    session: s1.clone(),
                    before: None,
                },
                Some(Right::ReadHistory),
            ),
            (
                Action::Follow {
                    session: s1.clone(),
                    after: 0,
                },
                Some(Right::Follow),
            ),
            (Action::Notices { offset: 0 }, Some(Right::ApprovalNotices)),
            (
                Action::Preview {
                    change: change.clone(),
                },
                Some(Right::Steer),
            ),
            (
                Action::Preview {
                    change: cancel.clone(),
                },
                Some(Right::Cancel),
            ),
            (apply(change)?, Some(Right::Steer)),
            (apply(cancel)?, Some(Right::Cancel)),
        ])
    }

    #[test]
    fn each_action_needs_exactly_its_own_right_before_anything_is_read() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Idle, |_| {})?;
        for (action, needed) in every_action()? {
            let request = request(NODE, action)?;
            let mut accesses = vec![None];
            for right in EVERY {
                accesses.push(Some(access(&[right], &["s1"])?));
            }
            for access in accesses {
                let allowed = needed.is_none_or(|right| {
                    access
                        .as_ref()
                        .is_some_and(|access| access.rights.contains(&right))
                });
                let (result, opened) = answered(&host, access.as_ref(), &request)?;
                // A stored receipt needs no session source.
                let reads = needed.is_some() && !request.action.writes();
                assert_eq!(opened, allowed && reads);
                match result {
                    Outcome::NotGranted { right } => {
                        assert!(!allowed && Some(right) == needed);
                    }
                    Outcome::Rights {} => assert!(needed.is_none()),
                    _ => assert!(allowed),
                }
            }
        }

        // A named session outside the scope is not granted, whether it exists
        // or not.
        host.save("s2", HostedState::Idle, |_| {})?;
        let narrow = access(&EVERY, &["s1"])?;
        for session in ["s2", "missing"] {
            let session = id(session)?;
            for action in [
                Action::History {
                    session: session.clone(),
                    before: None,
                },
                Action::Follow {
                    session: session.clone(),
                    after: 0,
                },
                Action::Preview {
                    change: Change::Cancel {
                        session,
                        expected: SAVED,
                    },
                },
            ] {
                let answer = answered(&host, Some(&narrow), &request(NODE, action)?)?;
                assert!(matches!(answer, (Outcome::NotGranted { .. }, false)));
            }
        }
        Ok(())
    }

    #[test]
    fn another_node_is_unsupported_and_reports_no_right() -> TestResult {
        let host = Host::new()?;
        let access = access(&[Right::ObserveMetadata], &["s1"])?;
        for (action, _) in every_action()? {
            let answer = answered(&host, Some(&access), &request("laptop", action)?)?;
            assert!(matches!(answer, (Outcome::Unsupported {}, false)));
        }
        Ok(())
    }

    #[test]
    fn answers_stay_inside_the_scope_and_the_right_to_read() -> TestResult {
        let host = Host::new()?;
        for session in ["s1", "s2"] {
            host.save(session, HostedState::WaitingForApproval, |_| {})?;
            host.append(
                session,
                0,
                RecordKind::Item,
                text("user_message", "question"),
            )?;
        }
        let list = request(NODE, Action::List { offset: 0 })?;
        let follow = request(
            NODE,
            Action::Follow {
                session: id("s1")?,
                after: 0,
            },
        )?;
        let history = request(
            NODE,
            Action::History {
                session: id("s1")?,
                before: None,
            },
        )?;
        let notices = request(NODE, Action::Notices { offset: 0 })?;
        let all = access(
            &[
                Right::ObserveMetadata,
                Right::ReadHistory,
                Right::Follow,
                Right::ApprovalNotices,
            ],
            &["s1"],
        )?;
        let result = |access: &SessionAccess, request: &Request| -> TestResult<Outcome> {
            Ok(answered(&host, Some(access), request)?.0)
        };
        assert!(matches!(
            result(&all, &list)?,
            Outcome::Sessions { rows, .. } if rows.len() == 1 && rows[0].session == id("s1")?
        ));
        assert!(matches!(
            result(&all, &history)?,
            Outcome::History { rows, .. } if rows.len() == 1
        ));
        assert!(matches!(
            result(&all, &notices)?,
            Outcome::Notices { rows, .. } if rows.len() == 1
        ));
        assert!(matches!(
            result(&all, &follow)?,
            Outcome::Followed { rows, next: 1, state: Some(_), .. } if rows.len() == 1
        ));
        let state_only = access(&[Right::Follow], &["s1"])?;
        assert!(matches!(
            result(&state_only, &follow)?,
            Outcome::Followed { rows, next: 0, state: Some(_), .. } if rows.is_empty()
        ));

        // A covered session that is gone is missing, not empty.
        let gone = access(&[Right::ReadHistory], &["gone"])?;
        let request = request(
            NODE,
            Action::History {
                session: id("gone")?,
                before: None,
            },
        )?;
        assert!(result(&gone, &request).is_err());
        Ok(())
    }

    #[test]
    fn a_right_to_act_needs_selected_sessions_and_is_confirmed_for_a_day() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Idle, |_| {})?;
        let all = SessionAccess {
            rights: EVERY.to_vec(),
            scope: Scope::All {},
        };
        for (action, needed) in every_action()? {
            let answer = answered(&host, Some(&all), &request(NODE, action)?);
            if needed.is_some_and(acts) {
                assert!(matches!(answer?, (Outcome::NotGranted { .. }, false)));
            }
        }
        let checked = at(5001)?;
        let day = checked.checked_add(SignedDuration::from_hours(24))?;
        let ends = |access: &SessionAccess, grant_end| -> Vec<(bool, Timestamp)> {
            reported(Some(access), NonZeroU64::MIN, checked, grant_end)
                .iter()
                .map(|grant| (acts(grant.right), grant.expires_at))
                .collect()
        };
        assert_eq!(ends(&all, Timestamp::MAX), vec![(false, Timestamp::MAX); 4]);
        let one = access(&[Right::Follow, Right::Steer], &["s1"])?;
        assert_eq!(
            ends(&one, Timestamp::MAX),
            [(false, Timestamp::MAX), (true, day)]
        );
        let soon = at(6000)?;
        assert_eq!(ends(&one, soon), [(false, soon), (true, soon)]);
        Ok(())
    }

    /// The review that a preview of `change` shows, as an Apply.
    fn confirmed(host: &Host, access: &SessionAccess, change: Change) -> TestResult<Action> {
        let preview = request(
            NODE,
            Action::Preview {
                change: change.clone(),
            },
        )?;
        let (
            Outcome::Review {
                review,
                review_until,
            },
            true,
        ) = answered(host, Some(access), &preview)?
        else {
            return Err("expected a review".into());
        };
        Ok(Action::Apply {
            change,
            request_id: "change-1".into(),
            review,
            review_until,
        })
    }

    fn change(session: &str, expected: u64, text: Option<&str>) -> TestResult<Change> {
        let session = id(session)?;
        Ok(match text {
            Some(text) => Change::Steer {
                session,
                expected,
                text: text.into(),
            },
            None => Change::Cancel { session, expected },
        })
    }

    #[test]
    fn a_reviewed_change_reaches_the_host_once_with_its_own_fields() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Idle, |_| {})?;
        let access = access(&[Right::Steer, Right::Cancel], &["s1", "gone"])?;
        for (text, state) in [
            (Some("Go on"), AssistantSessionControlState::Accepted),
            (None, AssistantSessionControlState::AlreadyEnded),
        ] {
            let chats = Chats::default();
            let action = confirmed(&host, &access, change("s1", SAVED, text)?)?;
            let apply = request(NODE, action)?;
            assert!(matches!(
                answered_by(&chats, &host, Some(&access), &apply)?,
                (Outcome::Applied { receipt }, true)
                    if receipt.state == state && !receipt.replay
            ));
            assert_eq!(
                *chats.effects.borrow(),
                [("change-1".to_owned(), SAVED, text.map(str::to_owned))]
            );
        }

        // An old revision and a session that is gone.
        for (session, expected, current) in [("s1", 1, Some(SAVED)), ("gone", 1, None)] {
            let preview = Action::Preview {
                change: change(session, expected, None)?,
            };
            assert!(matches!(
                answered(&host, Some(&access), &request(NODE, preview)?)?,
                (Outcome::Conflict { current_revision }, true) if current_revision == current
            ));
        }
        Ok(())
    }

    #[test]
    fn a_foreign_or_late_review_and_a_lost_right_change_nothing() -> TestResult {
        let host = Host::new()?;
        host.save("s1", HostedState::Idle, |_| {})?;
        let access = access(&[Right::Steer, Right::Cancel], &["s1"])?;
        let good = confirmed(&host, &access, change("s1", SAVED, Some("Go on"))?)?;
        let Action::Apply {
            review,
            review_until,
            ..
        } = &good
        else {
            return Err("expected an apply".into());
        };
        let with = |change: Change, until: Timestamp| Action::Apply {
            change,
            request_id: "change-1".into(),
            review: review.clone(),
            review_until: until,
        };
        let chats = Chats::default();
        let applied = |action: Action, opened: Timestamp| -> TestResult<Outcome> {
            read_with(
                &chats,
                Some(&access),
                &request(NODE, action)?,
                opened,
                || Ok(host.sessions()),
            )
        };
        let opened = at(5000)?;
        for action in [
            with(change("s1", SAVED, Some("Go away"))?, *review_until),
            with(change("s1", SAVED, None)?, *review_until),
            with(change("s1", SAVED + 1, Some("Go on"))?, *review_until),
            with(change("s1", SAVED, Some("Go on"))?, at(5080)?),
        ] {
            assert!(applied(action, opened).is_err());
        }
        assert!(applied(good.clone(), *review_until).is_err());
        let other = member("tablet")?;
        let mut asked = request(NODE, good.clone())?;
        let Action::Apply { change, .. } = &asked.action else {
            return Err("expected an apply".into());
        };
        let theirs = super::review(&other, &asked, change, *review_until)?;
        assert_ne!(theirs.to_hex().as_str(), review);
        asked.grant_revision = NonZeroU64::MIN;
        let regranted = read_with(
            &chats,
            Some(&access),
            &asked,
            opened,
            || Ok(host.sessions()),
        );
        assert!(regranted.is_err());
        chats.lost.set(true);
        assert!(applied(good.clone(), opened).is_err());
        assert!(chats.effects.borrow().is_empty());

        // The answer to an earlier request needs no review any more.
        chats.known.set(true);
        assert!(matches!(
            applied(good, at(900_000)?)?,
            Outcome::Applied { receipt } if receipt.replay
        ));
        assert!(chats.effects.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn private_transcripts_are_where_the_gateway_writes_them() {
        assert_eq!(
            PRIVATE_SESSIONS,
            crate::session_serve_remote::SESSIONS_DIR_NAME
        );
    }
}

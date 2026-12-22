//! Requests for device access: the durable list, its decisions and the worker
//! that applies them.
//!
//! An owner decides with an owner device, on the admin page or on the command
//! line. A decision is recorded once, together with its absolute end, and
//! applied afterwards by the one worker of the running gateway. Nothing is ever
//! renewed without a decision, and a busy lock only delays an approved change.
//!
//! Lock order: the host's human-decision guard, the device policy (shared), the
//! membership store, then the short list lock. Under the list lock no other
//! lock is taken. No role, membership or permission is written inside a commit,
//! because those writes wait for the policy lock that a commit holds.
//!
//! IDs, names, keys, digests and people never reach a log or the audit entry.

// The gateway and the admin page use the list. `LocalOwner::set_default` and the
// terminal parts still wait for plan 26, OA-6 and OA-7.
#![allow(dead_code)]

mod assistant;
mod ledger;
mod terms;
mod worker;

#[cfg(test)]
mod tests;

use std::{
    fs::File,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_protocol::{
    device_access::{
        Approval, Ask, AssistantAccess, Choice, Command, DecidedBy, Decision, End, Enrollment,
        FailureCode, Kind, MAX_ROWS, Page, Reply, RequestId, Row, State, Subject, Term,
    },
    uia::{AssistantCapability, AssistantInstanceId, AssistantInstanceKey, MAX_PROFILE_ASSISTANTS},
};
use harw_session_host::{
    HostError, SessionHost,
    device_access::{Caller, Commit, DeviceAccessProvider},
    membership::{UserMembershipResolver as _, VerifiedUserMembership},
    uia_grants::PersonalUiaGrantState,
};
use harw_types::{ContentDigest, DeviceId, NodeId, PermissionTier, TenantId};
use jiff::Timestamp;
use serde::Serialize;

use crate::{
    admin::membership::{AccessMember, Registry},
    personal_uia_grant::{ReviewedGrant, normalized_permissions, require_delegate_owner},
    personal_uia_provision::{lock_current_remote, open_private},
};
use assistant::{Assistants, Local, Mounted};
use ledger::{Book, Ledger, MAX_OPEN, Stored};
use terms::{DAY, HOUR, end_at, end_of, key_code, owner_only, remaining, safe_label, wire_order};
use worker::Applied;

pub(crate) use ledger::{Permanent, WorkerLock, take_worker_lock, worker_running};
pub(crate) use terms::{
    approve_permanent, default_term, forget_permanent, permanent_access_current, permanent_approved,
};
pub(crate) use worker::Worker;

/// The request, the device or its access is no longer what the caller saw, or
/// the request was already decided differently. This is the conflict of the
/// plan: nothing was changed, read the request again. It is never the text of
/// an uncertain outcome.
pub(crate) const CHANGED: &str = "the device access request has changed";

/// An effect answers `Busy` with this text when only a gateway restart can
/// complete it. The decision stays recorded and is completed at the next start.
pub(crate) const RESTART_REQUIRED: &str = "a gateway restart is required";

/// An effect answers `Denied` with this text when the node or key of a new
/// device already belongs to a service of this gateway or to another peer. No
/// later attempt can change that.
pub(crate) const IDENTITY_TAKEN: &str =
    "this node or key already belongs to a service or peer of the gateway";

const REVIEW: &str = "harw.device-access.review/v1";
const MAX_POLICY_BYTES: usize = 1024 * 1024;

/// How many requests a device may make within one day.
const ASKS_PER_DAY: usize = 3;
/// How long a request stays open, for a new device and after the end of an
/// existing access.
const JOIN_OPEN: i64 = 72 * HOUR;
const REQUEST_OPEN: i64 = 14 * DAY;

fn changed() -> HostError {
    HostError::Busy(CHANGED.into())
}

fn unreadable() -> HostError {
    HostError::Storage("the enrolled devices cannot be read".into())
}

fn inadmissible() -> HostError {
    HostError::Denied("this choice does not fit the device access request".into())
}

fn full() -> HostError {
    HostError::Busy("too many open device access requests".into())
}

fn unix_now() -> i64 {
    Timestamp::now().as_second()
}

/// Roles and new devices, as far as the running gateway can change them.
///
/// Every method runs on a blocking thread and may take the policy lock
/// exclusively. It is never called while this process holds a shared one.
pub(crate) trait DeviceEffect: Send + Sync {
    /// Every enrolled device whose role has an end, also a past one.
    fn role_ends(&self) -> Result<Vec<(DeviceRecord, End)>, HostError>;
    /// The new devices waiting for approval now.
    fn waiting(&self) -> Result<Vec<Enrollment>, HostError>;
    /// Set role and end together. Never for or to an Owner device.
    fn apply_role(
        &self,
        device: &DeviceId,
        role: PermissionTier,
        end: End,
    ) -> Result<(), HostError>;
    /// Add an approved new device. It completes an interrupted addition.
    fn apply_join(
        &self,
        enrollment: &Enrollment,
        role: PermissionTier,
        approvals: bool,
        end: End,
    ) -> Result<(), HostError>;
    /// The public server profile that a new device imports.
    fn profile(&self) -> Result<String, HostError>;
    /// Run `change`, which adds only the membership of `device`, as a change
    /// of the gateway itself. False when it did not run or failed.
    fn membership_change(&self, _device: &DeviceId, change: &mut dyn FnMut() -> bool) -> bool {
        change()
    }
}

/// Who is calling. Never derived from a value of the request.
#[derive(Clone, Copy)]
enum Asker<'a> {
    Device(&'a Caller),
    /// The owner at the gateway itself.
    Local(&'a DecidedBy),
}

impl Asker<'_> {
    fn owner(self) -> bool {
        match self {
            Self::Device(caller) => caller.owner,
            Self::Local(_) => true,
        }
    }

    fn sees(self, subject: &Subject) -> bool {
        match self {
            Self::Device(caller) => {
                caller.owner
                    || (caller.identity.device.as_ref() == Some(&subject.device)
                        && caller.identity.authenticated_node.as_ref() == Some(&subject.node))
            }
            Self::Local(_) => true,
        }
    }

    fn is_subject(self, subject: &Subject) -> bool {
        match self {
            Self::Device(caller) => {
                caller.identity.device.as_ref() == Some(&subject.device)
                    || caller.identity.authenticated_node.as_ref() == Some(&subject.node)
            }
            Self::Local(_) => false,
        }
    }

    fn decided_by(self) -> Result<DecidedBy, HostError> {
        match self {
            Self::Device(caller) => caller
                .identity
                .device
                .clone()
                .map(DecidedBy::Device)
                .ok_or(HostError::Revoked),
            Self::Local(by) => Ok(by.clone()),
        }
    }
}

/// One enrolled device with a pinned key.
struct Device {
    member: AccessMember,
    /// `None` when the stored role ends cannot be read.
    role_end: Option<End>,
}

/// The device policy as of one consistent read.
struct Policy {
    /// Every enrolled device, also revoked and ended ones.
    known: Vec<DeviceRecord>,
    devices: Vec<Device>,
}

impl Policy {
    fn device(&self, subject: &Subject) -> Option<&Device> {
        self.devices.iter().find(|device| {
            let record = &device.member.record;
            record.device == subject.device && record.node_id == subject.node
        })
    }

    fn knows(&self, subject: &Subject) -> bool {
        self.known
            .iter()
            .any(|record| record.node_id == subject.node || record.device == subject.device)
    }
}

struct World {
    policy: Policy,
    assistants: Vec<Mounted>,
    /// Assistants proven to be retired or released to another gateway.
    gone: Vec<AssistantInstanceKey>,
}

impl World {
    fn assistant(&self, reviewed: &ReviewedGrant) -> Option<&Mounted> {
        self.assistants
            .iter()
            .find(|mounted| mounted.record.instance == reviewed.instance)
    }

    /// The device behind an authenticated connection.
    fn caller(&self, caller: &Caller) -> Option<&Device> {
        let identity = &caller.identity;
        self.policy.devices.iter().find(|device| {
            let member = &device.member;
            identity.device.as_ref() == Some(&member.record.device)
                && identity.authenticated_node.as_ref() == Some(&member.record.node_id)
                && identity.tenant.as_ref() == Some(&member.record.tenant)
                && identity.authenticated_key_fingerprint == Some(member.key_fingerprint)
        })
    }
}

/// What a decision would replace. Part of the confirmation, so it contains no
/// value that depends on the clock.
#[derive(Serialize)]
struct Current<'a> {
    key_fingerprint: [u8; 32],
    role: PermissionTier,
    approvals: bool,
    role_end: End,
    membership: Option<(&'a str, u64)>,
    grant: Option<ReviewedGrant>,
}

/// Whether everything an open request was made for still holds.
enum Standing<'a> {
    /// `None` for a device that is still new.
    Same(Option<Box<Current<'a>>>),
    /// Proven by a complete read.
    Changed,
    Unknown,
}

fn standing<'a>(stored: &Stored, world: &'a World) -> Standing<'a> {
    let row = &stored.row;
    if row.kind == Kind::Join {
        return if world.policy.knows(&row.subject) {
            Standing::Changed
        } else {
            Standing::Same(None)
        };
    }
    let Some(device) = world.policy.device(&row.subject) else {
        return Standing::Changed;
    };
    let Some(role_end) = device.role_end else {
        return Standing::Unknown;
    };
    let member = &device.member;
    if member.key_fingerprint != stored.key_fingerprint
        || Some(member.record.tier) != row.current_role
        || member.record.approve_optin != stored.approvals
        || Some(role_end) != stored.role_end
    {
        return Standing::Changed;
    }
    let mut grant = None;
    if let Some(reviewed) = &stored.grant {
        let Some(mounted) = world.assistant(reviewed) else {
            return Standing::Unknown;
        };
        let user = member.member.as_ref().map(|member| &member.user_id);
        if member.barred || (user.is_some() && user != stored.user.as_ref()) {
            return Standing::Changed;
        }
        match grant_now(mounted, member) {
            Ok(current) if current == *reviewed => grant = Some(current),
            Ok(_) => return Standing::Changed,
            Err(_) => return Standing::Unknown,
        }
    }
    Standing::Same(Some(Box::new(Current {
        key_fingerprint: member.key_fingerprint,
        role: member.record.tier,
        approvals: member.record.approve_optin,
        role_end,
        membership: member
            .member
            .as_ref()
            .map(|member| (member.user_id.as_str(), member.issued_revision)),
        grant,
    })))
}

/// The stored access of a device to one assistant, as a review compares it.
fn grant_now(mounted: &Mounted, member: &AccessMember) -> Result<ReviewedGrant, HostError> {
    ReviewedGrant::new(
        &mounted.record,
        &member.record.device,
        &member.record.node_id,
        member.key_fingerprint,
        member.member.as_ref().map(|member| member.issued_revision),
        mounted
            .grant(&member.record.device)
            .map(|(_, state, _)| state),
    )
}

/// Whether a stored grant belongs to this exact membership and is not revoked.
/// It may have ended.
fn grant_matches(state: &PersonalUiaGrantState, member: &VerifiedUserMembership) -> bool {
    !state.revoked
        && state.node == member.node
        && state.key_fingerprint == member.key_fingerprint
        && state.membership_revision == member.issued_revision
}

/// The exact change a choice stands for, or a refusal. It depends only on the
/// stored request, so the same choice always gives the same change.
fn normalized(stored: &Stored, choice: &Choice) -> Result<Choice, HostError> {
    let Choice::Approve(approval) = choice else {
        return Ok(Choice::Refuse);
    };
    approval.validate().map_err(|_| inadmissible())?;
    let row = &stored.row;
    let role = match (row.kind, approval.role) {
        (Kind::Renewal | Kind::Access, None) => None,
        (Kind::Role | Kind::Join, Some(role)) if role != PermissionTier::Owner => Some(role),
        _ => return Err(inadmissible()),
    };
    let target = role.or(row.current_role).ok_or_else(inadmissible)?;
    let owner = target == PermissionTier::Owner;
    // An Owner device keeps its rights until revoked.
    if owner && approval.term != Term::UntilRevoked {
        return Err(inadmissible());
    }
    if row.kind != Kind::Join && approval.approvals != stored.approvals {
        return Err(inadmissible());
    }
    let assistant = match (&row.assistant, &approval.assistant) {
        (None, None) => None,
        // Only the role of a combined request.
        (Some(_), None) if role.is_some() => None,
        (Some(shown), Some(chosen)) if chosen.instance == shown.instance => {
            let permissions = wire_order(&chosen.permissions);
            if !permissions
                .iter()
                .all(|right| shown.permissions.contains(right))
            {
                return Err(inadmissible());
            }
            if !(owner && stored.approvals) && permissions.iter().copied().any(owner_only) {
                return Err(HostError::Denied(
                    "these rights need an owner device that may approve".into(),
                ));
            }
            normalized_permissions(&permissions)?;
            Some(AssistantAccess {
                instance: shown.instance.clone(),
                name: shown.name.clone(),
                permissions,
            })
        }
        _ => return Err(inadmissible()),
    };
    Ok(Choice::Approve(Approval {
        term: approval.term,
        role,
        approvals: approval.approvals,
        assistant,
    }))
}

/// Whether exactly this confirmed choice is already recorded.
fn already_decided(stored: &Stored, choice: &Choice, review: &ContentDigest) -> bool {
    stored.review.as_ref() == Some(review)
        && stored.row.decision.as_ref().is_some_and(|decision| {
            normalized(stored, choice).is_ok_and(|choice| choice == decision.choice)
        })
}

/// Run one write through the host's commit and hand its value out.
fn committed<T>(
    commit: Commit<'_>,
    mut write: impl FnMut() -> Result<T, HostError>,
) -> Result<T, HostError> {
    let mut value = None;
    commit(&mut || {
        value = Some(write()?);
        Ok(())
    })?;
    value.ok_or_else(|| HostError::Busy("the device access change was not admitted".into()))
}

/// Inside a commit `Storage` and `Driver` mean that something may have been
/// written. A failed check before the write is never that.
fn before_write(error: HostError) -> HostError {
    match error {
        HostError::Storage(_) | HostError::Driver(_) => {
            HostError::Busy("the device access check could not be completed".into())
        }
        other => other,
    }
}

fn new_id() -> Result<RequestId, HostError> {
    let unavailable = || HostError::Busy("no request ID available".into());
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| unavailable())?;
    RequestId::parse(&data_encoding::HEXLOWER.encode(&bytes)).map_err(|_| unavailable())
}

/// When an unanswered request closes by itself.
fn closing(kind: Kind, created: i64, current_end: Option<End>) -> i64 {
    match (kind, current_end) {
        (Kind::Join, _) => created.saturating_add(JOIN_OPEN),
        (Kind::Renewal | Kind::Role, Some(End::At(end))) => {
            end.max(created).saturating_add(REQUEST_OPEN)
        }
        _ => created.saturating_add(REQUEST_OPEN),
    }
}

/// A new request for an enrolled device, before it is stored.
struct Draft<'a> {
    kind: Kind,
    device: &'a Device,
    assistant: Option<(&'a Mounted, Vec<AssistantCapability>)>,
    requested_role: Option<PermissionTier>,
    asked: bool,
}

impl Draft<'_> {
    fn stored(self, book: &Book, now: i64) -> Result<Stored, HostError> {
        let member = &self.device.member;
        let record = &member.record;
        let role_end = self.device.role_end.ok_or_else(unreadable)?;
        let grant = self
            .assistant
            .as_ref()
            .map(|(mounted, _)| grant_now(mounted, member))
            .transpose()?;
        let current_end = match self.kind {
            Kind::Role => Some(role_end),
            _ => grant
                .as_ref()
                .filter(|grant| !grant.revoked)
                .and_then(|grant| grant.expires_at)
                .map(end_of),
        }
        .filter(|end| end.validate().is_ok());
        Ok(Stored {
            row: Row {
                id: new_id()?,
                revision: NonZeroU64::MIN,
                kind: self.kind,
                state: State::Open,
                subject: Subject {
                    device: record.device.clone(),
                    node: record.node_id.clone(),
                    label: safe_label(&record.label),
                    key_code: key_code(&member.key_fingerprint),
                },
                current_role: Some(record.tier),
                requested_role: self.requested_role,
                current_end,
                proposed: book.default_term(self.requested_role.unwrap_or(record.tier)),
                needs_membership: grant.is_some() && member.member.is_none(),
                created_unix: now,
                closes_unix: closing(self.kind, now, current_end),
                decision: None,
                assistant: self
                    .assistant
                    .as_ref()
                    .map(|(mounted, permissions)| AssistantAccess {
                        instance: mounted.id().clone(),
                        name: mounted.name.clone(),
                        permissions: wire_order(permissions),
                    }),
            },
            key_fingerprint: member.key_fingerprint,
            role_end: Some(role_end),
            approvals: record.approve_optin,
            user: grant
                .as_ref()
                .map(|grant| grant.instance.scope.user_id.clone()),
            grant,
            enrollment: None,
            asked: self.asked,
            review: None,
            role_done: false,
        })
    }
}

/// The node ID and full key fingerprint of a new device. The ID is derived
/// from the key, so no device can claim the ID of another one.
pub(crate) fn enrolled_key(enrollment: &Enrollment) -> Result<[u8; 32], HostError> {
    let refused = || HostError::Denied("the device key does not match its node ID".into());
    enrollment.validate().map_err(|_| refused())?;
    let key = data_encoding::HEXLOWER
        .decode(enrollment.public_key_hex.as_bytes())
        .map_err(|_| refused())?;
    let hash = blake3::hash(&key);
    let id: Vec<u8> = hash.as_bytes().iter().take(16).copied().collect();
    if enrollment.node.as_str() != format!("phone-{}", data_encoding::HEXLOWER.encode(&id)) {
        return Err(refused());
    }
    Ok(*hash.as_bytes())
}

/// A request to add a new device. Its device ID will be its node ID.
fn join_draft(book: &Book, enrollment: &Enrollment, now: i64) -> Result<Stored, HostError> {
    let key_fingerprint = enrolled_key(enrollment)?;
    let role = PermissionTier::Observer;
    Ok(Stored {
        row: Row {
            id: new_id()?,
            revision: NonZeroU64::MIN,
            kind: Kind::Join,
            state: State::Open,
            subject: Subject {
                device: DeviceId::try_from_str(enrollment.node.as_str())
                    .map_err(|_| inadmissible())?,
                node: enrollment.node.clone(),
                label: safe_label(&enrollment.label),
                key_code: key_code(&key_fingerprint),
            },
            current_role: None,
            requested_role: Some(role),
            assistant: None,
            current_end: None,
            proposed: book.default_term(role),
            needs_membership: false,
            created_unix: now,
            closes_unix: closing(Kind::Join, now, None),
            decision: None,
        },
        key_fingerprint,
        role_end: None,
        approvals: false,
        user: None,
        grant: None,
        enrollment: Some(enrollment.clone()),
        asked: false,
        review: None,
        role_done: false,
    })
}

/// Best effort, in addition to the list, which is the record of decisions.
fn audit(home: &Path, by: &DecidedBy, kind: Kind, outcome: State) {
    let origin = match by {
        DecidedBy::Device(_) => "remote",
        DecidedBy::Local => "cli",
        DecidedBy::Admin => "admin",
    };
    crate::admin::audit::record(
        home,
        "device_access_decision",
        origin,
        serde_json::json!({ "kind": kind, "outcome": outcome }),
    );
}

struct Reviewed {
    digest: ContentDigest,
    before: Option<Approval>,
    after: Choice,
}

/// The shared core of the gateway, the admin page and the command line.
struct Desk {
    home: PathBuf,
    remote_dir: PathBuf,
    profile: String,
    node: NodeId,
    ledger: Ledger,
    registry: Arc<Registry>,
    assistants: Arc<dyn Assistants>,
    /// Present only in the running gateway.
    effects: Option<Arc<dyn DeviceEffect>>,
}

impl Desk {
    fn open(
        home: &Path,
        remote_dir: &Path,
        effects: Option<Arc<dyn DeviceEffect>>,
    ) -> Result<Self, String> {
        let profile = harw_home::active_profile_name(home);
        if crate::session_serve_remote::remote_state_dir_for_profile(home, &profile)? != remote_dir
        {
            return Err("device access belongs to the active profile only".into());
        }
        let profile_dir =
            harw_home::profile_dir(home, &profile).map_err(|error| error.to_string())?;
        let config = harw_config::discover_config(&[home.to_path_buf(), profile_dir.clone()])
            .map_err(|error| error.to_string())?;
        let node = crate::session_listener::plan(&config.harness.session_listener)?.node;
        let registry = Arc::new(Registry::open(remote_dir.to_path_buf())?);
        let assistants = Arc::new(Local {
            home: home.to_path_buf(),
            profile_dir,
            remote_dir: remote_dir.to_path_buf(),
            registry: Arc::clone(&registry),
        });
        Ok(Self {
            home: home.to_path_buf(),
            remote_dir: remote_dir.to_path_buf(),
            profile,
            node,
            ledger: Ledger::new(remote_dir),
            registry,
            assistants,
            effects,
        })
    }

    /// Roles and new devices need the gateway that can change them.
    fn require_effects(&self, kind: Kind) -> Result<(), HostError> {
        if !matches!(kind, Kind::Role | Kind::Join)
            || self.effects.is_some()
            || worker_running(&self.remote_dir)?
        {
            Ok(())
        } else {
            Err(HostError::Denied("not available on this gateway".into()))
        }
    }

    /// Read registry, keys, role ends and memberships under one short shared
    /// policy guard, so that a half-finished change is never seen.
    fn policy(&self) -> Result<Policy, HostError> {
        let remote = open_private(&self.remote_dir).map_err(|_| unreadable())?;
        let _policy = lock_current_remote(&self.remote_dir, &remote).map_err(HostError::Busy)?;
        let registry = DeviceRegistry::new(&self.remote_dir);
        let scan = registry
            .scan_bounded(MAX_POLICY_BYTES)
            .map_err(|_| unreadable())?;
        if !scan.rejected.is_empty() {
            return Err(unreadable());
        }
        let devices = self
            .registry
            .access_members()?
            .into_iter()
            .map(|member| {
                let role_end = if member.record.tier == PermissionTier::Owner {
                    Some(End::UntilRevoked)
                } else {
                    registry
                        .role_end(&member.record.device)
                        .ok()
                        .map(|end| end.map_or(End::UntilRevoked, End::At))
                };
                Device { member, role_end }
            })
            .collect();
        Ok(Policy {
            known: scan.known().cloned().collect(),
            devices,
        })
    }

    fn world(&self) -> Result<World, HostError> {
        let policy = self.policy()?;
        let inventory = self.assistants.list()?;
        Ok(World {
            policy,
            assistants: inventory.mounted,
            gone: inventory.gone,
        })
    }

    /// Check the approver again directly before the write. The returned policy
    /// guard must live until the decision is stored.
    fn admit(
        &self,
        asker: Asker<'_>,
        tenant: Option<&TenantId>,
        user: Option<&str>,
    ) -> Result<File, HostError> {
        let remote = open_private(&self.remote_dir).map_err(|error| before_write(error.into()))?;
        let policy = lock_current_remote(&self.remote_dir, &remote).map_err(HostError::Busy)?;
        if let Asker::Device(caller) = asker {
            let refused =
                || HostError::Denied("this owner device cannot decide this request".into());
            let member = self
                .registry
                .resolve_current(&caller.identity)
                .map_err(before_write)?
                .ok_or_else(refused)?;
            if tenant.is_some_and(|tenant| *tenant != member.tenant)
                || user.is_some_and(|user| user != member.user_id)
            {
                return Err(refused());
            }
            require_delegate_owner(&self.remote_dir, &member).map_err(before_write)?;
        }
        Ok(policy)
    }

    /// Answer one validated command.
    fn call(
        &self,
        asker: Asker<'_>,
        command: &Command,
        commit: Commit<'_>,
    ) -> Result<Reply, HostError> {
        if command.needs_owner() && !asker.owner() {
            return Err(HostError::Denied("an owner device must decide".into()));
        }
        match command {
            Command::List { after, limit } => {
                self.page(asker, after.as_ref(), usize::from(*limit).min(MAX_ROWS))
            }
            Command::Get { id } => self.get(asker, id),
            Command::Ask(ask) => match asker {
                Asker::Device(caller) => self.ask(caller, ask, commit),
                Asker::Local(_) => Err(HostError::Denied("only a device can ask".into())),
            },
            Command::Propose(enrollment) => self.propose(asker, enrollment, commit),
            Command::Review {
                id,
                revision,
                choice,
            } => {
                let book = self.ledger.load()?;
                let stored = book.find(id).ok_or(HostError::NotFound)?;
                let reviewed = self.review(stored, &self.world()?, *revision, choice)?;
                Ok(Reply::Reviewed {
                    row: stored.row.clone(),
                    review: reviewed.digest,
                    before: reviewed.before,
                    after: reviewed.after,
                })
            }
            Command::Decide {
                id,
                revision,
                choice,
                review,
            } => self.decide(asker, id, *revision, choice, review, commit),
            Command::SetDefault {
                role,
                term,
                revision,
            } => {
                committed(commit, || {
                    let _policy = self.admit(asker, None, None)?;
                    self.ledger
                        .update(|book| book.set_default(*role, *term, *revision))
                })?;
                self.page(asker, None, MAX_ROWS)
            }
        }
    }

    fn page(
        &self,
        asker: Asker<'_>,
        after: Option<&RequestId>,
        limit: usize,
    ) -> Result<Reply, HostError> {
        let book = self.ledger.load()?;
        let visible: Vec<&Stored> = book
            .open
            .iter()
            .chain(book.decided.iter().rev())
            .filter(|stored| asker.sees(&stored.row.subject))
            .collect();
        let start = match after {
            None => 0,
            Some(id) => visible
                .iter()
                .position(|stored| stored.row.id == *id)
                .map(|at| at + 1)
                .ok_or_else(changed)?,
        };
        let rest = visible.get(start..).unwrap_or_default();
        let rows: Vec<Row> = rest
            .iter()
            .take(limit)
            .map(|stored| stored.row.clone())
            .collect();
        let more = if rest.len() > rows.len() {
            rows.last().map(|row| row.id.clone())
        } else {
            None
        };
        let (own_role, own_role_end, own_assistants) = match asker {
            Asker::Local(_) => (PermissionTier::Owner, End::UntilRevoked, Vec::new()),
            Asker::Device(caller) => self.own_access(caller)?,
        };
        Ok(Reply::Page(Page {
            revision: book.revision,
            owner: asker.owner(),
            defaults: book.default_terms(),
            own_role,
            own_role_end,
            own_assistants,
            rows,
            more,
        }))
    }

    #[allow(clippy::type_complexity, reason = "the three own fields of one page")]
    fn own_access(
        &self,
        caller: &Caller,
    ) -> Result<(PermissionTier, End, Vec<(AssistantAccess, End)>), HostError> {
        let world = self.world()?;
        let device = world.caller(caller).ok_or(HostError::Revoked)?;
        let role_end = device.role_end.ok_or_else(unreadable)?;
        let now = Timestamp::now();
        let mut own = Vec::new();
        if let Some(member) = &device.member.member {
            for mounted in &world.assistants {
                let Some((_, state, _)) = mounted.grant(&member.device) else {
                    continue;
                };
                if state.expires_at > now
                    && !state.capabilities.is_empty()
                    && grant_matches(state, member)
                    && permanent_access_current(
                        &self.remote_dir,
                        member,
                        &mounted.record.instance,
                        state.revision,
                        state.expires_at,
                    )
                    .is_ok()
                {
                    own.push((
                        AssistantAccess {
                            instance: mounted.id().clone(),
                            name: mounted.name.clone(),
                            permissions: wire_order(&state.capabilities),
                        },
                        end_of(state.expires_at),
                    ));
                }
            }
        }
        own.truncate(MAX_PROFILE_ASSISTANTS);
        Ok((device.member.record.tier, role_end, own))
    }

    fn get(&self, asker: Asker<'_>, id: &RequestId) -> Result<Reply, HostError> {
        let row = self
            .ledger
            .load()?
            .find(id)
            .filter(|stored| asker.sees(&stored.row.subject))
            .map(|stored| stored.row.clone())
            .ok_or(HostError::NotFound)?;
        let joined = row.kind == Kind::Join && row.state == State::Applied;
        // The row stays readable while the profile is not available.
        let profile = self
            .effects
            .as_ref()
            .filter(|_| joined && asker.owner())
            .and_then(|effects| effects.profile().ok());
        Ok(Reply::Row { row, profile })
    }

    fn ask(&self, caller: &Caller, ask: &Ask, commit: Commit<'_>) -> Result<Reply, HostError> {
        let world = self.world()?;
        let device = world
            .caller(caller)
            .filter(|device| !device.member.ended)
            .ok_or(HostError::Revoked)?;
        let draft = match ask {
            Ask::Role { role } => {
                self.require_effects(Kind::Role)?;
                if device.member.record.tier == PermissionTier::Owner {
                    return Err(HostError::Denied(
                        "an owner device keeps its role until it is changed on the server".into(),
                    ));
                }
                Draft {
                    kind: Kind::Role,
                    device,
                    assistant: None,
                    requested_role: Some(*role),
                    asked: true,
                }
            }
            Ask::Assistant {
                instance,
                permissions,
            } => asked_access(&world, device, instance.as_ref(), permissions)?,
        };
        let now = unix_now();
        let draft = draft.stored(&self.ledger.load()?, now)?;
        let row = committed(commit, || {
            self.ledger.update(|book| store_ask(book, &draft, now))
        })?;
        Ok(Reply::Row { row, profile: None })
    }

    fn propose(
        &self,
        asker: Asker<'_>,
        enrollment: &Enrollment,
        commit: Commit<'_>,
    ) -> Result<Reply, HostError> {
        self.require_effects(Kind::Join)?;
        let now = unix_now();
        let draft = join_draft(&self.ledger.load()?, enrollment, now)?;
        if self.policy()?.knows(&draft.row.subject) {
            return Err(HostError::Denied("this device is already known".into()));
        }
        let row = committed(commit, || {
            let _policy = self.admit(asker, None, None)?;
            self.ledger.update(|book| {
                // The node ID is derived from the key, so this is the same key.
                let present = book
                    .open
                    .iter()
                    .find(|stored| {
                        stored.row.kind == Kind::Join && stored.row.subject.node == enrollment.node
                    })
                    .map(|stored| stored.row.clone());
                if let Some(row) = present {
                    if row.state != State::Open || now < row.closes_unix {
                        return Ok(row);
                    }
                    // Without a running gateway no worker has closed it.
                    book.change(&row.id, |stored| stored.row.state = State::Lapsed)?;
                }
                if book.open.len() >= MAX_OPEN {
                    return Err(full());
                }
                book.open.push(draft.clone());
                Ok(draft.row.clone())
            })
        })?;
        Ok(Reply::Row { row, profile: None })
    }

    /// The confirmation of one choice, bound to this gateway, the complete
    /// request and everything the choice would replace.
    fn review(
        &self,
        stored: &Stored,
        world: &World,
        revision: NonZeroU64,
        choice: &Choice,
    ) -> Result<Reviewed, HostError> {
        let row = &stored.row;
        let now = unix_now();
        if row.state != State::Open || row.revision != revision || now >= row.closes_unix {
            return Err(changed());
        }
        self.require_effects(row.kind)?;
        let after = normalized(stored, choice)?;
        let current = match standing(stored, world) {
            Standing::Same(current) => current,
            Standing::Changed => return Err(changed()),
            Standing::Unknown => {
                return Err(HostError::Busy(
                    "the current access cannot be read completely".into(),
                ));
            }
        };
        let exact =
            serde_json::to_vec(&(REVIEW, &self.node, &self.profile, stored, &current, &after))
                .map_err(|_| inadmissible())?;
        let member = world
            .policy
            .device(&row.subject)
            .and_then(|device| device.member.member.as_ref());
        Ok(Reviewed {
            digest: ContentDigest::of(&exact),
            before: self.present(stored, member, now),
            after,
        })
    }

    /// The access the device has now, with its remaining time. `None` when it
    /// has none, or when it cannot be described as an approval.
    fn present(
        &self,
        stored: &Stored,
        member: Option<&VerifiedUserMembership>,
        now: i64,
    ) -> Option<Approval> {
        let row = &stored.row;
        let role = row
            .current_role
            .filter(|role| *role != PermissionTier::Owner)?;
        let (end, role, assistant) = if row.kind == Kind::Role {
            (stored.role_end?, Some(role), None)
        } else {
            let (shown, grant) = (row.assistant.as_ref()?, stored.grant.as_ref()?);
            let expires_at = grant.expires_at.filter(|_| !grant.revoked)?;
            permanent_access_current(
                &self.remote_dir,
                member?,
                &grant.instance,
                grant.grant_revision?,
                expires_at,
            )
            .ok()?;
            let access = AssistantAccess {
                instance: shown.instance.clone(),
                name: shown.name.clone(),
                permissions: wire_order(&grant.permissions),
            };
            (end_of(expires_at), None, Some(access))
        };
        Some(Approval {
            term: remaining(now, end)?,
            role,
            approvals: stored.approvals,
            assistant,
        })
        .filter(|before| before.validate().is_ok())
    }

    /// Record one confirmed choice. The worker applies it after the commit.
    fn decide(
        &self,
        asker: Asker<'_>,
        id: &RequestId,
        revision: NonZeroU64,
        choice: &Choice,
        review: &ContentDigest,
        commit: Commit<'_>,
    ) -> Result<Reply, HostError> {
        let seen = self
            .ledger
            .load()?
            .find(id)
            .cloned()
            .ok_or(HostError::NotFound)?;
        if asker.is_subject(&seen.row.subject) {
            return Err(HostError::Denied(
                "a device cannot decide about its own access".into(),
            ));
        }
        if already_decided(&seen, choice, review) {
            return Ok(Reply::Row {
                row: seen.row,
                profile: None,
            });
        }
        let world = self.world()?;
        let reviewed = self.review(&seen, &world, revision, choice)?;
        if reviewed.digest != *review {
            return Err(changed());
        }
        let now = unix_now();
        let (state, end) = match &reviewed.after {
            Choice::Approve(approval) => (State::Applying, Some(end_at(now, approval.term)?)),
            Choice::Refuse => (State::Refused, None),
        };
        let decision = Decision {
            choice: reviewed.after,
            by: asker.decided_by()?,
            at_unix: now,
            end,
            failure: None,
        };
        let tenant = world
            .policy
            .device(&seen.row.subject)
            .map(|device| &device.member.record.tenant);
        let user = seen
            .grant
            .as_ref()
            .map(|grant| grant.instance.scope.user_id.as_str());
        let (row, recorded) = committed(commit, || {
            let _policy = self.admit(asker, tenant, user)?;
            self.ledger.update(|book| {
                let current = book.find(id).ok_or_else(changed)?;
                if already_decided(current, choice, review) {
                    return Ok((current.row.clone(), false));
                }
                if *current != seen {
                    return Err(changed());
                }
                let stored = book.change(id, |stored| {
                    stored.row.state = state;
                    stored.row.decision = Some(decision.clone());
                    stored.review = Some(*review);
                })?;
                Ok((stored.row, true))
            })
        })?;
        if recorded {
            audit(&self.home, &decision.by, row.kind, row.state);
        }
        Ok(Reply::Row { row, profile: None })
    }
}

/// The assistant access a device asks for. Rights that only an owner device
/// can have are refused, never silently left out.
fn asked_access<'a>(
    world: &'a World,
    device: &'a Device,
    instance: Option<&AssistantInstanceId>,
    permissions: &[AssistantCapability],
) -> Result<Draft<'a>, HostError> {
    let member = &device.member;
    let record = &member.record;
    if permissions.contains(&AssistantCapability::ManageDevices)
        || (permissions.iter().copied().any(owner_only)
            && !(record.tier == PermissionTier::Owner && record.approve_optin))
    {
        return Err(HostError::Denied(
            "these rights need an owner device or a change on the server".into(),
        ));
    }
    normalized_permissions(permissions)?;
    if member.barred {
        return Err(HostError::Denied(
            "the membership of this device must be changed on the server".into(),
        ));
    }
    let user = member.member.as_ref().map(|member| &member.user_id);
    let mut candidates = world.assistants.iter().filter(|mounted| {
        let scope = &mounted.record.instance.scope;
        scope.tenant == record.tenant
            && user.is_none_or(|user| scope.user_id == *user)
            && instance.is_none_or(|instance| mounted.id() == instance)
    });
    let mounted = match (candidates.next(), candidates.next(), instance) {
        (Some(only), None, _) => only,
        (None, _, Some(_)) => return Err(HostError::NotFound),
        _ => {
            return Err(HostError::Denied(
                "name the exact assistant for this request".into(),
            ));
        }
    };
    let renewal = member.member.as_ref().is_some_and(|member| {
        mounted.grant(&member.device).is_some_and(|(_, state, _)| {
            grant_matches(state, member)
                && permissions
                    .iter()
                    .all(|right| state.capabilities.contains(right))
        })
    });
    Ok(Draft {
        kind: if renewal { Kind::Renewal } else { Kind::Access },
        device,
        assistant: Some((mounted, permissions.to_vec())),
        requested_role: None,
        asked: true,
    })
}

fn instance_of(stored: &Stored) -> Option<&AssistantInstanceKey> {
    stored.grant.as_ref().map(|grant| &grant.instance)
}

/// Store a request of a device, or return the open one it already has.
fn store_ask(book: &mut Book, draft: &Stored, now: i64) -> Result<Row, HostError> {
    let subject = &draft.row.subject;
    let of_device = |stored: &&Stored| {
        stored.row.subject.device == subject.device && stored.row.subject.node == subject.node
    };
    if let Some(open) = book.open.iter().filter(of_device).find(|stored| {
        stored.row.kind == draft.row.kind
            // A role request can also contain an assistant access.
            && (draft.row.kind == Kind::Role || instance_of(stored) == instance_of(draft))
    }) {
        let covered = match (&open.row.assistant, &draft.row.assistant) {
            (Some(open), Some(asked)) => asked
                .permissions
                .iter()
                .all(|right| open.permissions.contains(right)),
            (_, None) => open.row.requested_role == draft.row.requested_role,
            (None, Some(_)) => false,
        };
        return if covered {
            Ok(open.row.clone())
        } else {
            Err(HostError::Busy(
                "another request of this device is still open".into(),
            ))
        };
    }
    let since = now.saturating_sub(DAY);
    let refused = book.rows().filter(of_device).any(|stored| {
        stored.row.state == State::Refused
            && stored
                .row
                .decision
                .as_ref()
                .is_some_and(|decision| decision.at_unix > since)
    });
    let asked = book
        .rows()
        .filter(of_device)
        .filter(|stored| stored.asked && stored.row.created_unix > since)
        .count();
    if refused || asked >= ASKS_PER_DAY {
        return Err(HostError::Denied(
            "this device cannot ask again until tomorrow".into(),
        ));
    }
    if book.open.len() >= MAX_OPEN {
        return Err(full());
    }
    book.open.push(draft.clone());
    Ok(draft.row.clone())
}

struct Provider(Arc<Desk>);

impl DeviceAccessProvider for Provider {
    fn call(
        &self,
        caller: &Caller,
        command: Command,
        commit: Commit<'_>,
    ) -> Result<Reply, HostError> {
        self.0.call(Asker::Device(caller), &command, commit)
    }
}

/// Offer the request list to connected devices and return its worker. A damaged
/// list does not prevent the start. Calls then answer with a clear error.
///
/// # Errors
/// An unusable configuration, a directory of another profile, or a list that is
/// already mounted.
pub(crate) fn mount(
    home: &Path,
    remote_dir: &Path,
    host: &Arc<SessionHost>,
    effects: Arc<dyn DeviceEffect>,
) -> Result<Worker, String> {
    let desk = Arc::new(Desk::open(home, remote_dir, Some(effects))?);
    host.install_device_access(Arc::new(Provider(Arc::clone(&desk))))
        .map_err(|error| error.to_string())?;
    Ok(Worker::new(desk))
}

/// The owner on the gateway's own machine: the command line or the admin page.
///
/// All calls block and take file locks. A decision takes effect once the
/// running gateway applies it. Roles and new devices need such a gateway.
pub(crate) struct LocalOwner {
    desk: Desk,
    by: DecidedBy,
}

/// One stored access of a device to an assistant of this gateway.
pub(crate) struct StandingAccess {
    pub(crate) device: DeviceId,
    pub(crate) label: String,
    pub(crate) access: AssistantAccess,
    pub(crate) end: End,
    /// Usable now.
    pub(crate) current: bool,
    /// What a revocation compares. Absent when a revocation cannot resolve the
    /// device: no pinned key, an ended role, or no membership of this user.
    pub(crate) reviewed: Option<ReviewedGrant>,
}

/// Every access that is not revoked, also an ended or a resting one.
pub(crate) struct Accesses {
    /// The active assistants with their names.
    pub(crate) assistants: Vec<(AssistantInstanceId, String)>,
    pub(crate) rows: Vec<StandingAccess>,
    /// No assistant is missing in this view.
    pub(crate) complete: bool,
}

impl LocalOwner {
    /// # Errors
    /// Refuses `DecidedBy::Device`, which only the host can prove, and reports
    /// an unusable profile.
    pub(crate) fn open(home: &Path, by: DecidedBy) -> Result<Self, HostError> {
        if matches!(by, DecidedBy::Device(_)) {
            return Err(HostError::Denied(
                "a device decides over its own connection".into(),
            ));
        }
        let remote_dir =
            crate::session_serve_remote::remote_state_dir(home).map_err(HostError::Denied)?;
        Ok(Self {
            desk: Desk::open(home, &remote_dir, None).map_err(HostError::Denied)?,
            by,
        })
    }

    fn call(&self, command: &Command) -> Result<Reply, HostError> {
        command
            .validate()
            .map_err(|_| HostError::Denied("invalid device access request".into()))?;
        self.desk.call(
            Asker::Local(&self.by),
            command,
            &|write: &mut dyn FnMut() -> Result<(), HostError>| write(),
        )
    }

    pub(crate) fn page(&self, after: Option<RequestId>, limit: u8) -> Result<Reply, HostError> {
        self.call(&Command::List { after, limit })
    }

    pub(crate) fn get(&self, id: RequestId) -> Result<Reply, HostError> {
        self.call(&Command::Get { id })
    }

    pub(crate) fn review(
        &self,
        id: RequestId,
        revision: NonZeroU64,
        choice: Choice,
    ) -> Result<Reply, HostError> {
        self.call(&Command::Review {
            id,
            revision,
            choice,
        })
    }

    /// Record the reviewed choice. After an uncertain outcome read the request
    /// again. The same decision can safely be sent once more.
    pub(crate) fn decide(
        &self,
        id: RequestId,
        revision: NonZeroU64,
        choice: Choice,
        review: ContentDigest,
    ) -> Result<Reply, HostError> {
        self.call(&Command::Decide {
            id,
            revision,
            choice,
            review,
        })
    }

    /// The stored access of all enrolled devices. A view, never authority.
    ///
    /// # Errors
    /// Reports an unreadable policy, profile or list of permanent approvals.
    pub(crate) fn accesses(&self) -> Result<Accesses, HostError> {
        let policy = self.desk.policy()?;
        let inventory = self.desk.assistants.list()?;
        let now = Timestamp::now();
        let mut rows = Vec::new();
        for mounted in &inventory.mounted {
            let scope = &mounted.record.instance.scope;
            for (device, state, _) in &mounted.grants {
                if state.revoked {
                    continue;
                }
                let Some(record) = policy.known.iter().find(|known| known.device == *device) else {
                    continue;
                };
                let member = policy
                    .devices
                    .iter()
                    .map(|enrolled| &enrolled.member)
                    .find(|member| member.record.device == *device);
                let current = match member.and_then(|member| {
                    member
                        .member
                        .as_ref()
                        .filter(|_| !member.ended && !member.record.revoked)
                }) {
                    Some(member)
                        if state.expires_at > now
                            && !state.capabilities.is_empty()
                            && grant_matches(state, member) =>
                    {
                        match permanent_access_current(
                            &self.desk.remote_dir,
                            member,
                            &mounted.record.instance,
                            state.revision,
                            state.expires_at,
                        ) {
                            Ok(()) => true,
                            Err(HostError::Revoked) => false,
                            Err(error) => return Err(error),
                        }
                    }
                    _ => false,
                };
                // A revocation resolves the active device and its membership.
                let revocable = member.filter(|member| {
                    !member.ended
                        && member.member.as_ref().is_some_and(|member| {
                            member.tenant == scope.tenant && member.user_id == scope.user_id
                        })
                });
                rows.push(StandingAccess {
                    device: device.clone(),
                    label: safe_label(&record.label),
                    access: AssistantAccess {
                        instance: mounted.id().clone(),
                        name: mounted.name.clone(),
                        permissions: wire_order(&state.capabilities),
                    },
                    end: end_of(state.expires_at),
                    current,
                    reviewed: revocable
                        .map(|member| grant_now(mounted, member))
                        .transpose()?,
                });
            }
        }
        Ok(Accesses {
            assistants: inventory
                .mounted
                .iter()
                .map(|mounted| (mounted.id().clone(), mounted.name.clone()))
                .collect(),
            rows,
            complete: !inventory.unseen,
        })
    }

    /// An ordinary request for access of an enrolled device, made by the owner
    /// at the gateway. It gives nothing before its own review and decision.
    pub(crate) fn request_access(
        &self,
        device: &DeviceId,
        instance: &AssistantInstanceId,
        permissions: &[AssistantCapability],
    ) -> Result<Reply, HostError> {
        let world = self.desk.world()?;
        let enrolled = world
            .policy
            .devices
            .iter()
            .find(|enrolled| {
                enrolled.member.record.device == *device
                    && !enrolled.member.ended
                    && !enrolled.member.record.revoked
            })
            .ok_or(HostError::NotFound)?;
        let draft = Draft {
            // Not one of the requests a device may make within a day.
            asked: false,
            ..asked_access(&world, enrolled, Some(instance), permissions)?
        };
        let now = unix_now();
        let draft = draft.stored(&self.desk.ledger.load()?, now)?;
        let row = committed(
            &|write: &mut dyn FnMut() -> Result<(), HostError>| write(),
            || {
                let _policy = self.desk.admit(Asker::Local(&self.by), None, None)?;
                self.desk.ledger.update(|book| store_ask(book, &draft, now))
            },
        )?;
        Ok(Reply::Row { row, profile: None })
    }

    pub(crate) fn propose(&self, enrollment: Enrollment) -> Result<Reply, HostError> {
        self.call(&Command::Propose(enrollment))
    }

    pub(crate) fn set_default(
        &self,
        role: PermissionTier,
        term: Term,
        revision: u64,
    ) -> Result<Reply, HostError> {
        self.call(&Command::SetDefault {
            role,
            term,
            revision,
        })
    }
}

/// The approved roles and new devices that are not in effect yet, for the
/// recovery at start, before the worker runs.
///
/// # Errors
/// Reports an unreadable list.
pub(crate) fn take_applying(remote_dir: &Path) -> Result<Vec<Row>, HostError> {
    Ok(Ledger::new(remote_dir)
        .load()?
        .open
        .into_iter()
        .filter(|stored| {
            stored.row.state == State::Applying
                && matches!(stored.row.kind, Kind::Role | Kind::Join)
                && !stored.role_done
        })
        .map(|stored| stored.row)
        .collect())
}

/// Record the result of an approved role or new device. `Ok` needs the recorded
/// end. An assistant access in the same request is left to the worker. A
/// repeated identical result changes nothing.
///
/// # Errors
/// `NotFound` for an unknown request, `Busy` for a result that does not fit it.
pub(crate) fn finish(
    remote_dir: &Path,
    id: &RequestId,
    result: Result<End, FailureCode>,
) -> Result<(), HostError> {
    Ledger::new(remote_dir).update(|book| {
        let stored = book.find(id).ok_or(HostError::NotFound)?;
        let row = &stored.row;
        let decision = row.decision.as_ref().ok_or_else(changed)?;
        let failure = decision.failure;
        let applying = row.state == State::Applying;
        if !matches!(row.kind, Kind::Role | Kind::Join) {
            return Err(changed());
        }
        match result {
            Ok(end) => {
                if decision.end != Some(end) {
                    return Err(changed());
                }
                if stored.role_done && (applying || row.state == State::Applied) {
                    return Ok(());
                }
                if !applying {
                    return Err(changed());
                }
                let more = ledger::has_assistant(&decision.choice);
                book.change(id, |stored| role_applied(stored, more))?;
            }
            Err(code) if row.state == State::Failed && failure == Some(code) => {}
            Err(_) if !applying || stored.role_done => return Err(changed()),
            Err(code) => {
                book.change(id, |stored| {
                    if code != FailureCode::RestartRequired {
                        stored.row.state = State::Failed;
                    }
                    set_failure(stored, Some(code));
                })?;
            }
        }
        Ok(())
    })
}

/// Complete the approved roles and new devices before a starting gateway reads
/// its policy. Every row keeps its recorded end, and one that cannot be
/// completed stays for the worker without stopping the others.
///
/// The caller holds the worker lock and no policy guard.
///
/// # Errors
/// The first error, without any identifier.
pub(crate) fn apply_waiting(
    home: &Path,
    remote_dir: &Path,
    effects: Arc<dyn DeviceEffect>,
) -> Result<(), String> {
    let waiting = take_applying(remote_dir).map_err(|error| error.to_string())?;
    if waiting.is_empty() {
        return Ok(());
    }
    let desk = Desk::open(home, remote_dir, Some(effects))?;
    let mut result = Ok(());
    for row in waiting {
        let applied = desk.apply_waiting_row(&row.id);
        if result.is_ok() {
            result = applied.map_err(|error| error.to_string());
        }
    }
    result
}

impl Desk {
    fn apply_waiting_row(&self, id: &RequestId) -> Result<(), HostError> {
        let book = self.ledger.load()?;
        let stored = book.find(id).ok_or(HostError::NotFound)?;
        let decision = stored.row.decision.as_ref().ok_or_else(changed)?;
        let (Choice::Approve(approval), Some(end)) = (&decision.choice, decision.end) else {
            return Err(changed());
        };
        // The worker closes a row whose end has passed.
        if matches!(end, End::At(at) if at <= unix_now()) {
            return Ok(());
        }
        let result = match self.apply_role_part(stored, approval, end)? {
            Applied::Done => Ok(end),
            Applied::Failed(code) => Err(code),
            Applied::Later => return Ok(()),
        };
        finish(&self.remote_dir, id, result)?;
        if let Some(closed) = self.ledger.load()?.find(id).filter(|row| !row.is_open()) {
            self.record_outcome(closed);
        }
        Ok(())
    }
}

fn set_failure(stored: &mut Stored, failure: Option<FailureCode>) {
    if let Some(decision) = &mut stored.row.decision {
        decision.failure = failure;
    }
}

/// The role part is in effect. Without an assistant part the row is complete.
fn role_applied(stored: &mut Stored, more: bool) {
    stored.role_done = true;
    set_failure(stored, None);
    if !more {
        stored.row.state = State::Applied;
    }
}

/// The enrollment of a new device that waits or is being added.
///
/// # Errors
/// Reports an unreadable list.
pub(crate) fn enrollment(
    remote_dir: &Path,
    id: &RequestId,
) -> Result<Option<Enrollment>, HostError> {
    Ok(Ledger::new(remote_dir)
        .load()?
        .find(id)
        .and_then(|stored| stored.enrollment.clone()))
}

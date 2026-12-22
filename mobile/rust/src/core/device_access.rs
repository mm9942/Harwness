//! Device access requests of the connected server: read, ask, propose, review
//! and decide them.
//!
//! No value here is evidence of a right. The server authenticates the caller
//! and checks every command itself. One review allows one decision, and nothing
//! is ever sent again on its own: after an unknown outcome the request is read.
//! A failed call never ends the chat link.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use harw_protocol::PortError;
use harw_protocol::device_access as wire;
use harw_protocol::uia::{AssistantCapability, AssistantInstanceId, is_safe_display_name};
use harw_types::{NodeId, PermissionTier};

use super::{Link, MobileCore, REQUEST_TIMEOUT};
use crate::identity::ValidatedProfile;
use crate::{MobileError, MobileTier, ServerProfile};

const PAGE_ROWS: u8 = 20;
/// Same text as `CHANGED` in harw-cli/src/device_access.rs, until it moves to
/// harw-protocol. If it ever differs, the result is only the less exact `Busy`.
const CHANGED: &str = "the device access request has changed";

/// How long an access shall last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessTerm {
    Seconds { secs: u32 },
    UntilRevoked,
}

/// When an access ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessEnd {
    /// Unix seconds.
    At {
        unix: i64,
    },
    UntilRevoked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessKind {
    /// Continue an assistant access that ends or ended.
    Renewal,
    /// Assistant access the device does not have yet.
    Access,
    /// Another or a continued role.
    Role,
    /// A device that is not enrolled yet.
    Join,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessState {
    Open,
    /// Approved and recorded, but not in effect yet.
    Applying,
    Applied,
    Refused,
    /// Replaced by a newer permission or a revocation.
    Superseded,
    /// Closed without an answer.
    Lapsed,
    Failed,
}

/// Every right a personal assistant access can contain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessRight {
    Discover,
    ReadConversation,
    SendMessage,
    Configure,
    ObserveActivity,
    SteerTasks,
    DelegateTasks,
    CancelTasks,
    ManageMemory,
    ManageDevices,
    ManageTriggers,
    ReadPersonaRevision,
    ManageLifecycle,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessAssistant {
    pub instance: String,
    pub name: String,
    pub permissions: Vec<MobileDeviceAccessRight>,
}

/// Everything one approval gives. At least one of `role` and `assistant` is set.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessApproval {
    pub term: MobileDeviceAccessTerm,
    pub role: Option<MobileTier>,
    /// The device may answer approval questions.
    pub approvals: bool,
    pub assistant: Option<MobileDeviceAccessAssistant>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessChoice {
    Refuse,
    Approve {
        approval: MobileDeviceAccessApproval,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessDecidedBy {
    /// On the server's own machine.
    Local,
    /// On the admin page.
    Admin,
    Device {
        device: String,
    },
}

/// Why an approval did not take effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessFailure {
    /// Key, membership, role or permission changed since the review.
    SubjectChanged,
    Revoked,
    /// The server can apply this only after a restart.
    RestartRequired,
    Storage,
    Internal,
}

/// The one recorded answer to a request.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessDecision {
    pub choice: MobileDeviceAccessChoice,
    pub by: MobileDeviceAccessDecidedBy,
    pub at_unix: i64,
    /// Absent for a refusal.
    pub end: Option<MobileDeviceAccessEnd>,
    pub failure: Option<MobileDeviceAccessFailure>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessRequest {
    pub id: String,
    pub revision: u64,
    pub kind: MobileDeviceAccessKind,
    pub state: MobileDeviceAccessState,
    pub device: String,
    pub node: String,
    /// Chosen by the device, never proof of its identity.
    pub label: String,
    /// "blake3:" and 16 hex characters, to compare the key by eye.
    pub key_code: String,
    /// Absent for a device without a role.
    pub current_role: Option<MobileTier>,
    pub requested_role: Option<MobileTier>,
    pub assistant: Option<MobileDeviceAccessAssistant>,
    pub current_end: Option<MobileDeviceAccessEnd>,
    pub proposed: MobileDeviceAccessTerm,
    /// An approval also counts the device as belonging to the same person.
    pub needs_membership: bool,
    pub created_unix: i64,
    pub closes_unix: i64,
    pub decision: Option<MobileDeviceAccessDecision>,
}

/// Default duration of one role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessDefault {
    pub role: MobileTier,
    pub term: MobileDeviceAccessTerm,
}

/// An assistant access of this phone.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessOwn {
    pub assistant: MobileDeviceAccessAssistant,
    pub end: MobileDeviceAccessEnd,
}

/// The access of this phone and the requests it may see.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessPage {
    /// Revision of the defaults, for `device_access_set_default`.
    pub revision: u64,
    /// This phone may decide requests on this connection.
    pub owner: bool,
    pub defaults: Vec<MobileDeviceAccessDefault>,
    pub own_role: MobileTier,
    pub own_role_end: MobileDeviceAccessEnd,
    pub own_assistants: Vec<MobileDeviceAccessOwn>,
    /// Without `owner` only requests of this phone.
    pub requests: Vec<MobileDeviceAccessRequest>,
    /// Pass it as the next `after` when more requests follow.
    pub more: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessDetail {
    pub request: MobileDeviceAccessRequest,
    /// Present only for a joined device on an owner phone. `None` means not
    /// available now, not refused.
    pub server_profile: Option<ServerProfile>,
}

/// The exact effect of a choice, as the server computed it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceAccessReview {
    pub request: MobileDeviceAccessRequest,
    /// `None` = the present access cannot be described as an approval; the
    /// request carries the truth.
    pub before: Option<MobileDeviceAccessApproval>,
    /// What a decision records. It can differ from what was chosen.
    pub after: MobileDeviceAccessChoice,
}

/// What this phone asks for itself.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceAccessAsk {
    Assistant {
        /// `None` = the assistant the server selects for this phone.
        instance: Option<String>,
        permissions: Vec<MobileDeviceAccessRight>,
    },
    Role {
        role: MobileTier,
    },
}

/// One complete review. It allows exactly one decision.
#[derive(uniffi::Object)]
pub struct MobileDeviceAccessReviewed {
    profile: ServerProfile,
    profile_epoch: u64,
    shown: MobileDeviceAccessReview,
    id: wire::RequestId,
    decide: Mutex<Option<wire::Command>>,
}

#[uniffi::export]
impl MobileDeviceAccessReviewed {
    pub fn shown(&self) -> MobileDeviceAccessReview {
        self.shown.clone()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MobileDeviceAccessError {
    /// Nothing was sent.
    #[error("not connected to the server")]
    NotConnected,
    /// Another server profile is selected. Nothing was sent, or a read answer
    /// was dropped.
    #[error("another server is selected")]
    SourceChanged,
    /// The server does not offer device requests. Never an empty list.
    #[error("the server does not offer device requests")]
    Unsupported,
    #[error("the server withdrew this phone's access")]
    Revoked,
    /// The server's reason, for diagnosis, never the only text.
    #[error("denied: {detail}")]
    Denied { detail: String },
    #[error("the request does not exist")]
    NotFound,
    /// Nothing was changed. Read the request again.
    #[error("the request has changed")]
    Changed,
    /// Nothing was changed.
    #[error("the server is busy")]
    Busy,
    /// Refused on the phone. Nothing was sent.
    #[error("the input is not valid")]
    Invalid,
    #[error("the enrollment code is not valid")]
    InvalidCode,
    /// This review was already used for a decision.
    #[error("the review was already used")]
    ReviewUsed,
    /// A read got no usable answer.
    #[error("no usable answer")]
    Unavailable,
    /// The change may have been recorded. Only `device_access_get` is allowed
    /// for this request.
    #[error("the outcome is unknown")]
    OutcomeUnknown,
}

type Error = MobileDeviceAccessError;
type RequestKey = (NodeId, wire::RequestId);

/// Decisions that were sent and are not known to be answered, per server and
/// request. Never lock this together with the core state.
#[derive(Default)]
pub(super) struct Decisions(Mutex<OpenDecisions>);

#[derive(Default)]
struct OpenDecisions {
    requests: HashMap<RequestKey, Progress>,
    /// Counts lost answers, so that a read settles only the loss it followed.
    lost: u64,
}

#[derive(Clone, Copy)]
enum Progress {
    Sending,
    Unknown(u64),
}

impl Decisions {
    fn lock(&self) -> MutexGuard<'_, OpenDecisions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(&self, key: &RequestKey) -> Result<(), Error> {
        let mut open = self.lock();
        if open.requests.contains_key(key) {
            return Err(Error::OutcomeUnknown);
        }
        open.requests.insert(key.clone(), Progress::Sending);
        Ok(())
    }

    fn finish(&self, key: &RequestKey, unknown: bool) {
        let mut open = self.lock();
        if unknown {
            open.lost = open.lost.wrapping_add(1);
            let loss = open.lost;
            open.requests.insert(key.clone(), Progress::Unknown(loss));
        } else {
            open.requests.remove(key);
        }
    }

    fn is_open(&self, key: &RequestKey) -> bool {
        self.lock().requests.contains_key(key)
    }

    /// The lost answer of this request, if any. `None` while one is still open.
    fn unknown(&self, key: &RequestKey) -> Option<u64> {
        match self.lock().requests.get(key) {
            Some(Progress::Unknown(loss)) => Some(*loss),
            Some(Progress::Sending) | None => None,
        }
    }

    /// A read that started after `loss` was answered.
    fn settle(&self, key: &RequestKey, loss: u64) {
        let mut open = self.lock();
        if matches!(open.requests.get(key), Some(Progress::Unknown(now)) if *now == loss) {
            open.requests.remove(key);
        }
    }
}

/// The server one call is bound to. The connection is deliberately not part of
/// the binding: it is replaced regularly.
struct Scope {
    link: Arc<Link>,
    profile: ServerProfile,
    node: NodeId,
    profile_epoch: u64,
}

#[uniffi::export]
impl MobileCore {
    /// Reads the access of this phone and one page of requests.
    pub fn device_access_page(
        &self,
        profile: ServerProfile,
        after: Option<String>,
    ) -> Result<MobileDeviceAccessPage, MobileDeviceAccessError> {
        let scope = self.device_access_scope(profile)?;
        let after = after.as_deref().map(request_id).transpose()?;
        let command = wire::Command::List {
            after,
            limit: PAGE_ROWS,
        };
        let reply = self.device_access_exchange(Arc::clone(&scope.link), command)?;
        self.still_selected(&scope)?;
        match reply {
            wire::Reply::Page(page) => Ok(page.into()),
            _ => Err(Error::Unavailable),
        }
    }

    /// Reads one request. The only call allowed after an unknown outcome.
    pub fn device_access_get(
        &self,
        profile: ServerProfile,
        id: String,
    ) -> Result<MobileDeviceAccessDetail, MobileDeviceAccessError> {
        let scope = self.device_access_scope(profile)?;
        let id = request_id(&id)?;
        let key = (scope.node.clone(), id.clone());
        // Taken before the read: an overlapping decision must stay open.
        let loss = self.shared.device_decisions.unknown(&key);
        let reply =
            self.device_access_exchange(Arc::clone(&scope.link), wire::Command::Get { id })?;
        self.still_selected(&scope)?;
        let wire::Reply::Row { row, profile } = reply else {
            return Err(Error::Unavailable);
        };
        if let Some(loss) = loss {
            self.shared.device_decisions.settle(&key, loss);
        }
        Ok(MobileDeviceAccessDetail {
            request: row.into(),
            server_profile: joined_profile(profile, &scope.profile),
        })
    }

    /// Asks for access for this phone.
    pub fn device_access_ask(
        &self,
        profile: ServerProfile,
        ask: MobileDeviceAccessAsk,
    ) -> Result<MobileDeviceAccessRequest, MobileDeviceAccessError> {
        let scope = self.device_access_scope(profile)?;
        let ask = match ask {
            MobileDeviceAccessAsk::Assistant {
                instance,
                permissions,
            } => wire::Ask::Assistant {
                instance: instance.as_deref().map(assistant_id).transpose()?,
                permissions: wire_rights(permissions),
            },
            MobileDeviceAccessAsk::Role { role } => wire::Ask::Role {
                role: permission_tier(role),
            },
        };
        written_row(self.device_access_exchange(scope.link, wire::Command::Ask(ask))?)
    }

    /// Creates the request for a new device from its enrollment code.
    pub fn device_access_propose(
        &self,
        profile: ServerProfile,
        code: String,
    ) -> Result<MobileDeviceAccessRequest, MobileDeviceAccessError> {
        let scope = self.device_access_scope(profile)?;
        let enrollment = crate::qr::decode_enrollment_code(code)
            .map_err(|_| Error::InvalidCode)?
            .enrollment;
        let command = wire::Command::Propose(wire::Enrollment {
            label: safe_label(&enrollment.label),
            node: NodeId::try_from_str(enrollment.node_id).map_err(|_| Error::InvalidCode)?,
            public_key_hex: enrollment.public_key_hex,
        });
        written_row(self.device_access_exchange(scope.link, command)?)
    }

    /// Reads the exact effect of a choice. Changes nothing.
    pub fn device_access_review(
        &self,
        profile: ServerProfile,
        id: String,
        revision: u64,
        choice: MobileDeviceAccessChoice,
    ) -> Result<Arc<MobileDeviceAccessReviewed>, MobileDeviceAccessError> {
        let scope = self.device_access_scope(profile)?;
        let id = request_id(&id)?;
        let revision = NonZeroU64::new(revision).ok_or(Error::Invalid)?;
        let choice = wire_choice(choice)?;
        if self
            .shared
            .device_decisions
            .is_open(&(scope.node.clone(), id.clone()))
        {
            return Err(Error::OutcomeUnknown);
        }
        let command = wire::Command::Review {
            id,
            revision,
            choice,
        };
        let reply = self.device_access_exchange(Arc::clone(&scope.link), command)?;
        self.still_selected(&scope)?;
        let wire::Reply::Reviewed {
            row,
            review,
            before,
            after,
        } = reply
        else {
            return Err(Error::Unavailable);
        };
        // The decision repeats the answer: the digest covers the normalized
        // choice the owner sees, not the one that was sent.
        let decide = wire::Command::Decide {
            id: row.id.clone(),
            revision: row.revision,
            choice: after.clone(),
            review,
        };
        Ok(Arc::new(MobileDeviceAccessReviewed {
            profile: scope.profile,
            profile_epoch: scope.profile_epoch,
            id: row.id.clone(),
            shown: MobileDeviceAccessReview {
                request: row.into(),
                before: before.map(Into::into),
                after: after.into(),
            },
            decide: Mutex::new(Some(decide)),
        }))
    }

    /// Sends exactly what `reviewed` showed, once. A refusal before sending
    /// because of the connection or the selected server keeps the review usable.
    pub fn device_access_decide(
        &self,
        profile: ServerProfile,
        reviewed: Arc<MobileDeviceAccessReviewed>,
    ) -> Result<MobileDeviceAccessRequest, MobileDeviceAccessError> {
        let scope = self.device_access_scope(profile)?;
        if reviewed.profile != scope.profile || reviewed.profile_epoch != scope.profile_epoch {
            return Err(Error::SourceChanged);
        }
        let command = reviewed
            .decide
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or(Error::ReviewUsed)?;
        let key = (scope.node, reviewed.id.clone());
        let decisions = &self.shared.device_decisions;
        decisions.begin(&key)?;
        let result = self
            .device_access_exchange(scope.link, command)
            .and_then(written_row);
        decisions.finish(&key, matches!(result, Err(Error::OutcomeUnknown)));
        result
    }

    /// Sets the default duration of one role. `revision` is the one of the page
    /// the owner saw.
    pub fn device_access_set_default(
        &self,
        profile: ServerProfile,
        role: MobileTier,
        term: MobileDeviceAccessTerm,
        revision: u64,
    ) -> Result<MobileDeviceAccessPage, MobileDeviceAccessError> {
        let scope = self.device_access_scope(profile)?;
        let command = wire::Command::SetDefault {
            role: permission_tier(role),
            term: term.into(),
            revision,
        };
        match self.device_access_exchange(scope.link, command)? {
            wire::Reply::Page(page) => Ok(page.into()),
            _ => Err(Error::OutcomeUnknown),
        }
    }
}

impl MobileCore {
    fn device_access_scope(&self, profile: ServerProfile) -> Result<Scope, Error> {
        let expected = ValidatedProfile::new(profile).map_err(|_| Error::Invalid)?;
        let (link, profile_epoch) = {
            let state = self.shared.state();
            let link = state.active().map_err(|error| match error {
                MobileError::Revoked => Error::Revoked,
                _ => Error::NotConnected,
            })?;
            if state
                .profile
                .as_ref()
                .is_none_or(|selected| selected.profile != expected.profile)
            {
                return Err(Error::SourceChanged);
            }
            (link, state.profile_epoch)
        };
        if !link.backend.features().iter().any(|f| f == wire::FEATURE) {
            return Err(Error::Unsupported);
        }
        Ok(Scope {
            link,
            profile: expected.profile,
            node: expected.expected_node,
            profile_epoch,
        })
    }

    /// Only after a read. After a write this error would wrongly promise that
    /// nothing was sent.
    fn still_selected(&self, scope: &Scope) -> Result<(), Error> {
        let state = self.shared.state();
        let same = state.profile_epoch == scope.profile_epoch
            && state
                .profile
                .as_ref()
                .is_some_and(|selected| selected.profile == scope.profile);
        if same {
            Ok(())
        } else {
            Err(Error::SourceChanged)
        }
    }

    /// The only place that sends, and it sends once. It never fails the link:
    /// the server reports a mere storage error as a transport error, and the
    /// connection monitor finds a dead or revoked connection by itself.
    fn device_access_exchange(
        &self,
        link: Arc<Link>,
        command: wire::Command,
    ) -> Result<wire::Reply, Error> {
        command.validate().map_err(|_| Error::Invalid)?;
        let writes = command.writes();
        self.run(async move {
            let answer = tokio::select! {
                biased;
                () = link.stop.cancelled() => Err(lost()),
                answer = tokio::time::timeout(
                    REQUEST_TIMEOUT,
                    link.backend.port().device_access(command),
                ) => answer.unwrap_or_else(|_| Err(lost())),
            };
            Ok(answer)
        })
        .unwrap_or_else(|_| Err(lost()))
        .map_err(|error| failure(error, writes))
    }
}

fn lost() -> PortError {
    PortError::Transport("no answer".into())
}

fn failure(error: PortError, writes: bool) -> Error {
    match error {
        PortError::Denied(detail) => Error::Denied { detail },
        PortError::NotFound => Error::NotFound,
        PortError::Busy(text) if text == wire::OUTCOME_UNKNOWN => Error::OutcomeUnknown,
        PortError::Busy(text) if text == CHANGED => Error::Changed,
        PortError::Busy(_) => Error::Busy,
        // A revocation can close the connection under an open request, and the
        // server reports it even after a write.
        PortError::Revoked
        | PortError::Transport(_)
        | PortError::Protocol(_)
        | PortError::ToolRefused { .. }
            if writes =>
        {
            Error::OutcomeUnknown
        }
        PortError::Revoked => Error::Revoked,
        PortError::Transport(_) | PortError::Protocol(_) | PortError::ToolRefused { .. } => {
            Error::Unavailable
        }
    }
}

/// The request a write answered with.
fn written_row(reply: wire::Reply) -> Result<MobileDeviceAccessRequest, Error> {
    match reply {
        wire::Reply::Row { row, .. } => Ok(row.into()),
        _ => Err(Error::OutcomeUnknown),
    }
}

/// The profile comes from the server as text. It is accepted only for the exact
/// node and key this phone already trusts, and never fails the request.
fn joined_profile(json: Option<String>, selected: &ServerProfile) -> Option<ServerProfile> {
    crate::parse_server_profile(json?).ok().filter(|joined| {
        joined.server_node_id == selected.server_node_id
            && joined.server_public_key_hex == selected.server_public_key_hex
    })
}

fn request_id(id: &str) -> Result<wire::RequestId, Error> {
    wire::RequestId::parse(id).map_err(|_| Error::Invalid)
}

fn assistant_id(id: &str) -> Result<AssistantInstanceId, Error> {
    AssistantInstanceId::parse(id).map_err(|_| Error::Invalid)
}

/// The wire demands declaration order and no duplicates.
fn wire_rights(rights: Vec<MobileDeviceAccessRight>) -> Vec<AssistantCapability> {
    let mut permissions: Vec<AssistantCapability> = rights.into_iter().map(Into::into).collect();
    permissions.sort_unstable_by_key(|permission| *permission as u8);
    permissions.dedup();
    permissions
}

fn wire_choice(choice: MobileDeviceAccessChoice) -> Result<wire::Choice, Error> {
    let approval = match choice {
        MobileDeviceAccessChoice::Refuse => return Ok(wire::Choice::Refuse),
        MobileDeviceAccessChoice::Approve { approval } => approval,
    };
    let assistant = match approval.assistant {
        Some(assistant) => Some(wire::AssistantAccess {
            instance: assistant_id(&assistant.instance)?,
            name: assistant.name,
            permissions: wire_rights(assistant.permissions),
        }),
        None => None,
    };
    Ok(wire::Choice::Approve(wire::Approval {
        term: approval.term.into(),
        role: approval.role.map(permission_tier),
        approvals: approval.approvals,
        assistant,
    }))
}

fn permission_tier(tier: MobileTier) -> PermissionTier {
    match tier {
        MobileTier::Observer => PermissionTier::Observer,
        MobileTier::Operator => PermissionTier::Operator,
        MobileTier::Maintainer => PermissionTier::Maintainer,
        MobileTier::Owner => PermissionTier::Owner,
    }
}

/// An enrollment code allows a longer label than a request, and any mark in it.
fn safe_label(label: &str) -> String {
    let visible: String = label
        .chars()
        .filter(|ch| !ch.is_control() && !is_direction_mark(*ch))
        .collect();
    let short: String = visible.trim().chars().take(wire::MAX_LABEL_CHARS).collect();
    let short = short.trim();
    if is_safe_display_name(short) {
        short.to_owned()
    } else {
        "device".to_owned()
    }
}

fn is_direction_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
    )
}

impl From<MobileDeviceAccessTerm> for wire::Term {
    fn from(term: MobileDeviceAccessTerm) -> Self {
        match term {
            MobileDeviceAccessTerm::Seconds { secs } => Self::Seconds(secs),
            MobileDeviceAccessTerm::UntilRevoked => Self::UntilRevoked,
        }
    }
}

impl From<wire::Term> for MobileDeviceAccessTerm {
    fn from(term: wire::Term) -> Self {
        match term {
            wire::Term::Seconds(secs) => Self::Seconds { secs },
            wire::Term::UntilRevoked => Self::UntilRevoked,
        }
    }
}

impl From<wire::End> for MobileDeviceAccessEnd {
    fn from(end: wire::End) -> Self {
        match end {
            wire::End::At(unix) => Self::At { unix },
            wire::End::UntilRevoked => Self::UntilRevoked,
        }
    }
}

impl From<wire::Kind> for MobileDeviceAccessKind {
    fn from(kind: wire::Kind) -> Self {
        match kind {
            wire::Kind::Renewal => Self::Renewal,
            wire::Kind::Access => Self::Access,
            wire::Kind::Role => Self::Role,
            wire::Kind::Join => Self::Join,
        }
    }
}

impl From<wire::State> for MobileDeviceAccessState {
    fn from(state: wire::State) -> Self {
        match state {
            wire::State::Open => Self::Open,
            wire::State::Applying => Self::Applying,
            wire::State::Applied => Self::Applied,
            wire::State::Refused => Self::Refused,
            wire::State::Superseded => Self::Superseded,
            wire::State::Lapsed => Self::Lapsed,
            wire::State::Failed => Self::Failed,
        }
    }
}

impl From<MobileDeviceAccessRight> for AssistantCapability {
    fn from(right: MobileDeviceAccessRight) -> Self {
        match right {
            MobileDeviceAccessRight::Discover => Self::Discover,
            MobileDeviceAccessRight::ReadConversation => Self::ReadConversation,
            MobileDeviceAccessRight::SendMessage => Self::SendMessage,
            MobileDeviceAccessRight::Configure => Self::Configure,
            MobileDeviceAccessRight::ObserveActivity => Self::ObserveActivity,
            MobileDeviceAccessRight::SteerTasks => Self::SteerTasks,
            MobileDeviceAccessRight::DelegateTasks => Self::DelegateTasks,
            MobileDeviceAccessRight::CancelTasks => Self::CancelTasks,
            MobileDeviceAccessRight::ManageMemory => Self::ManageMemory,
            MobileDeviceAccessRight::ManageDevices => Self::ManageDevices,
            MobileDeviceAccessRight::ManageTriggers => Self::ManageTriggers,
            MobileDeviceAccessRight::ReadPersonaRevision => Self::ReadPersonaRevision,
            MobileDeviceAccessRight::ManageLifecycle => Self::ManageLifecycle,
        }
    }
}

impl From<AssistantCapability> for MobileDeviceAccessRight {
    fn from(capability: AssistantCapability) -> Self {
        match capability {
            AssistantCapability::Discover => Self::Discover,
            AssistantCapability::ReadConversation => Self::ReadConversation,
            AssistantCapability::SendMessage => Self::SendMessage,
            AssistantCapability::Configure => Self::Configure,
            AssistantCapability::ObserveActivity => Self::ObserveActivity,
            AssistantCapability::SteerTasks => Self::SteerTasks,
            AssistantCapability::DelegateTasks => Self::DelegateTasks,
            AssistantCapability::CancelTasks => Self::CancelTasks,
            AssistantCapability::ManageMemory => Self::ManageMemory,
            AssistantCapability::ManageDevices => Self::ManageDevices,
            AssistantCapability::ManageTriggers => Self::ManageTriggers,
            AssistantCapability::ReadPersonaRevision => Self::ReadPersonaRevision,
            AssistantCapability::ManageLifecycle => Self::ManageLifecycle,
        }
    }
}

impl From<wire::AssistantAccess> for MobileDeviceAccessAssistant {
    fn from(access: wire::AssistantAccess) -> Self {
        Self {
            instance: access.instance.as_str().to_owned(),
            name: access.name,
            permissions: access.permissions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<wire::Approval> for MobileDeviceAccessApproval {
    fn from(approval: wire::Approval) -> Self {
        Self {
            term: approval.term.into(),
            role: approval.role.map(Into::into),
            approvals: approval.approvals,
            assistant: approval.assistant.map(Into::into),
        }
    }
}

impl From<wire::Choice> for MobileDeviceAccessChoice {
    fn from(choice: wire::Choice) -> Self {
        match choice {
            wire::Choice::Refuse => Self::Refuse,
            wire::Choice::Approve(approval) => Self::Approve {
                approval: approval.into(),
            },
        }
    }
}

impl From<wire::DecidedBy> for MobileDeviceAccessDecidedBy {
    fn from(by: wire::DecidedBy) -> Self {
        match by {
            wire::DecidedBy::Local => Self::Local,
            wire::DecidedBy::Admin => Self::Admin,
            wire::DecidedBy::Device(device) => Self::Device {
                device: device.as_str().to_owned(),
            },
        }
    }
}

impl From<wire::FailureCode> for MobileDeviceAccessFailure {
    fn from(code: wire::FailureCode) -> Self {
        match code {
            wire::FailureCode::SubjectChanged => Self::SubjectChanged,
            wire::FailureCode::Revoked => Self::Revoked,
            wire::FailureCode::RestartRequired => Self::RestartRequired,
            wire::FailureCode::Storage => Self::Storage,
            wire::FailureCode::Internal => Self::Internal,
        }
    }
}

impl From<wire::Decision> for MobileDeviceAccessDecision {
    fn from(decision: wire::Decision) -> Self {
        Self {
            choice: decision.choice.into(),
            by: decision.by.into(),
            at_unix: decision.at_unix,
            end: decision.end.map(Into::into),
            failure: decision.failure.map(Into::into),
        }
    }
}

impl From<wire::Row> for MobileDeviceAccessRequest {
    fn from(row: wire::Row) -> Self {
        Self {
            id: row.id.as_str().to_owned(),
            revision: row.revision.get(),
            kind: row.kind.into(),
            state: row.state.into(),
            device: row.subject.device.as_str().to_owned(),
            node: row.subject.node.as_str().to_owned(),
            label: row.subject.label,
            key_code: row.subject.key_code,
            current_role: row.current_role.map(Into::into),
            requested_role: row.requested_role.map(Into::into),
            assistant: row.assistant.map(Into::into),
            current_end: row.current_end.map(Into::into),
            proposed: row.proposed.into(),
            needs_membership: row.needs_membership,
            created_unix: row.created_unix,
            closes_unix: row.closes_unix,
            decision: row.decision.map(Into::into),
        }
    }
}

impl From<wire::Page> for MobileDeviceAccessPage {
    fn from(page: wire::Page) -> Self {
        Self {
            revision: page.revision,
            owner: page.owner,
            defaults: page
                .defaults
                .into_iter()
                .map(|(role, term)| MobileDeviceAccessDefault {
                    role: role.into(),
                    term: term.into(),
                })
                .collect(),
            own_role: page.own_role.into(),
            own_role_end: page.own_role_end.into(),
            own_assistants: page
                .own_assistants
                .into_iter()
                .map(|(assistant, end)| MobileDeviceAccessOwn {
                    assistant: assistant.into(),
                    end: end.into(),
                })
                .collect(),
            requests: page.rows.into_iter().map(Into::into).collect(),
            more: page.more.map(|id| id.as_str().to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use harw_protocol::session_wire::{
        ApprovalRespondParams, AttachAck, AttachParams, ClientCaps, CreateParams, FrameEnvelope,
        HelloAck, HelloParams, HistoryParams, InterruptParams, RespondResult, SESSION_WIRE_MINOR,
        SessionSummary, SetEffortParams, SetModeParams, SetModelParams, SubmitParams, SubmitResult,
    };
    use harw_protocol::{FrameSource, PortFuture, SessionPort};
    use harw_types::{ContentDigest, DeviceId, SessionId};
    use tokio::sync::{Semaphore, watch};
    use tokio_util::sync::CancellationToken;

    use super::super::{requested_features, session_options};
    use super::*;
    use crate::ConnectionPhase;
    use crate::backend::Backend;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Answers device access commands in order and records them.
    #[derive(Default)]
    struct Port {
        answers: Mutex<VecDeque<Result<wire::Reply, PortError>>>,
        sent: Mutex<Vec<wire::Command>>,
    }

    fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
        slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    impl Port {
        fn new(answers: Vec<Result<wire::Reply, PortError>>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                sent: Mutex::default(),
            })
        }

        fn sent(&self) -> Vec<wire::Command> {
            lock(&self.sent).clone()
        }

        fn decisions(&self) -> usize {
            lock(&self.sent)
                .iter()
                .filter(|command| matches!(command, wire::Command::Decide { .. }))
                .count()
        }
    }

    macro_rules! refused {
        ($($name:ident: $params:ty => $reply:ty,)+) => {
            $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
                Box::pin(async { Err(PortError::NotFound) })
            })+
        };
    }

    impl SessionPort for Port {
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn device_access(&self, command: wire::Command) -> PortFuture<'_, wire::Reply> {
            lock(&self.sent).push(command);
            let answer = lock(&self.answers)
                .pop_front()
                .unwrap_or(Err(PortError::NotFound));
            Box::pin(async move { answer })
        }
        refused! {
            hello: HelloParams => HelloAck,
            create: CreateParams => SessionSummary,
            attach: AttachParams => (AttachAck, Box<dyn FrameSource>),
            detach: SessionId => (),
            history: HistoryParams => Vec<FrameEnvelope>,
            submit: SubmitParams => SubmitResult,
            interrupt: InterruptParams => (),
            resume: SessionId => (),
            close: SessionId => (),
            respond: ApprovalRespondParams => RespondResult,
            set_model: SetModelParams => (),
            set_mode: SetModeParams => (),
            set_effort: SetEffortParams => (),
        }
    }

    fn link(port: &Arc<Port>, features: &[&str]) -> Arc<Link> {
        let port: Arc<dyn SessionPort> = port.clone();
        let hello = HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: features.iter().map(|&feature| feature.into()).collect(),
            host_epoch: 7,
            granted: ClientCaps::ALL,
        };
        Arc::new(Link {
            overview_id: "visit".into(),
            backend: Backend::local(port, hello, Box::new(())),
            stop: CancellationToken::new(),
            failure: watch::channel(None).0,
            attaching: Semaphore::new(1),
            dod: None,
        })
    }

    fn server() -> TestResult<ServerProfile> {
        let host = crate::generate_identity("Host".into())?.enrollment;
        Ok(ServerProfile {
            version: 1,
            label: "Host".into(),
            endpoint: "127.0.0.1:7443".into(),
            server_node_id: host.node_id,
            server_public_key_hex: host.public_key_hex,
            onion: None,
            admin_url: None,
            owner_status_hub: None,
        })
    }

    struct Phone {
        core: Arc<MobileCore>,
        profile: ServerProfile,
        port: Arc<Port>,
        link: Arc<Link>,
    }

    impl Phone {
        fn with_features(
            answers: Vec<Result<wire::Reply, PortError>>,
            features: &[&str],
        ) -> TestResult<Self> {
            let core = MobileCore::new(vec![7; 32], "Phone".into())?;
            let profile = server()?;
            let port = Port::new(answers);
            let link = link(&port, features);
            {
                let mut state = core.shared.state();
                state.profile = Some(ValidatedProfile::new(profile.clone())?);
                state.phase = ConnectionPhase::Connected;
                state.link = Some(Arc::clone(&link));
            }
            Ok(Self {
                core,
                profile,
                port,
                link,
            })
        }

        fn new(answers: Vec<Result<wire::Reply, PortError>>) -> TestResult<Self> {
            Self::with_features(answers, &[wire::FEATURE])
        }

        fn get(&self) -> Result<MobileDeviceAccessDetail, Error> {
            self.core
                .device_access_get(self.profile.clone(), "a".repeat(32))
        }

        fn review(&self) -> Result<Arc<MobileDeviceAccessReviewed>, Error> {
            self.core.device_access_review(
                self.profile.clone(),
                "a".repeat(32),
                3,
                MobileDeviceAccessChoice::Approve {
                    approval: MobileDeviceAccessApproval {
                        term: MobileDeviceAccessTerm::UntilRevoked,
                        role: Some(MobileTier::Operator),
                        approvals: false,
                        assistant: None,
                    },
                },
            )
        }

        fn decide(
            &self,
            reviewed: &Arc<MobileDeviceAccessReviewed>,
        ) -> Result<MobileDeviceAccessRequest, Error> {
            self.core
                .device_access_decide(self.profile.clone(), Arc::clone(reviewed))
        }
    }

    fn id() -> TestResult<wire::RequestId> {
        Ok(wire::RequestId::parse(&"a".repeat(32)).map_err(|error| error.to_string())?)
    }

    fn revision() -> TestResult<NonZeroU64> {
        Ok(NonZeroU64::new(3).ok_or("zero revision")?)
    }

    /// The normalized choice of the server: shorter than what was asked.
    fn after() -> wire::Choice {
        wire::Choice::Approve(wire::Approval {
            term: wire::Term::Seconds(30 * 86_400),
            role: Some(PermissionTier::Operator),
            approvals: false,
            assistant: None,
        })
    }

    fn row() -> TestResult<wire::Row> {
        Ok(wire::Row {
            id: id()?,
            revision: revision()?,
            kind: wire::Kind::Role,
            state: wire::State::Open,
            subject: wire::Subject {
                device: DeviceId::from_str("phone-a"),
                node: NodeId::from_str("node-a"),
                label: "Tablet".into(),
                key_code: format!("blake3:{}", "0f".repeat(8)),
            },
            current_role: Some(PermissionTier::Observer),
            requested_role: Some(PermissionTier::Operator),
            assistant: None,
            current_end: Some(wire::End::At(2_000)),
            proposed: wire::Term::UntilRevoked,
            needs_membership: false,
            created_unix: 1_000,
            closes_unix: 3_000,
            decision: None,
        })
    }

    fn open(profile: Option<String>) -> TestResult<wire::Reply> {
        Ok(wire::Reply::Row {
            row: row()?,
            profile,
        })
    }

    fn decided() -> TestResult<wire::Reply> {
        let mut row = row()?;
        row.state = wire::State::Applying;
        row.decision = Some(wire::Decision {
            choice: after(),
            by: wire::DecidedBy::Device(DeviceId::from_str("phone-owner")),
            at_unix: 1_500,
            end: Some(wire::End::At(9_000)),
            failure: None,
        });
        Ok(wire::Reply::Row { row, profile: None })
    }

    fn reviewed() -> TestResult<wire::Reply> {
        Ok(wire::Reply::Reviewed {
            row: row()?,
            review: ContentDigest::of(b"review"),
            before: None,
            after: after(),
        })
    }

    fn empty_page() -> wire::Reply {
        wire::Reply::Page(wire::Page {
            revision: 0,
            owner: false,
            defaults: Vec::new(),
            own_role: PermissionTier::Operator,
            own_role_end: wire::End::UntilRevoked,
            own_assistants: Vec::new(),
            rows: Vec::new(),
            more: None,
        })
    }

    fn lost_answer() -> Result<wire::Reply, PortError> {
        Err(PortError::Transport("connection closed".into()))
    }

    #[test]
    fn a_review_allows_exactly_one_decision_of_what_it_showed() -> TestResult {
        let phone = Phone::new(vec![Ok(reviewed()?), Ok(decided()?)])?;
        let review = phone.review()?;
        assert_eq!(
            review.shown().after,
            MobileDeviceAccessChoice::from(after())
        );
        assert_eq!(review.shown().before, None);

        let request = phone.decide(&review)?;
        assert_eq!(request.state, MobileDeviceAccessState::Applying);
        assert_eq!(phone.decide(&review), Err(Error::ReviewUsed));

        let sent = phone.port.sent();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent.get(1),
            Some(&wire::Command::Decide {
                id: id()?,
                revision: revision()?,
                choice: after(),
                review: ContentDigest::of(b"review"),
            })
        );
        Ok(())
    }

    #[test]
    fn a_decision_uses_the_connection_that_replaced_the_reviewed_one() -> TestResult {
        let phone = Phone::new(vec![Ok(reviewed()?)])?;
        let review = phone.review()?;

        phone.core.shared.state().link = None;
        assert_eq!(phone.decide(&review), Err(Error::NotConnected));

        let next = Port::new(vec![Ok(decided()?)]);
        phone.core.shared.state().link = Some(link(&next, &[wire::FEATURE]));
        phone.link.stop.cancel();
        phone.decide(&review)?;
        assert_eq!((phone.port.decisions(), next.decisions()), (0, 1));
        Ok(())
    }

    #[test]
    fn another_server_selection_refuses_and_keeps_the_review() -> TestResult {
        let phone = Phone::new(vec![Ok(reviewed()?), Ok(decided()?)])?;
        let review = phone.review()?;

        phone.core.shared.state().profile_epoch += 1;
        assert_eq!(phone.decide(&review), Err(Error::SourceChanged));
        phone.core.shared.state().profile_epoch -= 1;

        let other = server()?;
        phone.core.shared.state().profile = Some(ValidatedProfile::new(other.clone())?);
        assert_eq!(phone.decide(&review), Err(Error::SourceChanged));
        assert_eq!(
            phone.core.device_access_decide(other, Arc::clone(&review)),
            Err(Error::SourceChanged)
        );
        assert_eq!(phone.port.sent().len(), 1);

        phone.core.shared.state().profile = Some(ValidatedProfile::new(phone.profile.clone())?);
        phone.decide(&review)?;
        assert_eq!(phone.port.decisions(), 1);
        Ok(())
    }

    #[test]
    fn after_a_lost_answer_only_a_read_frees_the_request() -> TestResult {
        let phone = Phone::new(vec![
            Ok(reviewed()?),
            Ok(reviewed()?),
            lost_answer(),
            lost_answer(),
            Ok(open(None)?),
            Ok(reviewed()?),
        ])?;
        let (earlier, review) = (phone.review()?, phone.review()?);
        assert_eq!(phone.decide(&review), Err(Error::OutcomeUnknown));
        assert_eq!(phone.port.sent().len(), 3);

        assert_eq!(phone.decide(&earlier), Err(Error::OutcomeUnknown));
        assert_eq!(phone.review().err(), Some(Error::OutcomeUnknown));
        assert_eq!(phone.port.sent().len(), 3);

        // A failed read settles nothing.
        assert_eq!(phone.get(), Err(Error::Unavailable));
        assert_eq!(phone.review().err(), Some(Error::OutcomeUnknown));

        phone.get()?;
        phone.review()?;
        assert_eq!(phone.port.decisions(), 1);
        assert!(!phone.link.stop.is_cancelled());
        Ok(())
    }

    #[test]
    fn a_read_settles_only_the_loss_it_followed() -> TestResult {
        let decisions = Decisions::default();
        let key = (NodeId::from_str("node-a"), id()?);
        decisions.begin(&key)?;
        // A read that starts now overlaps the decision.
        assert_eq!(decisions.unknown(&key), None);
        assert_eq!(decisions.begin(&key), Err(Error::OutcomeUnknown));
        decisions.finish(&key, true);
        let first = decisions.unknown(&key).ok_or("no lost answer")?;
        decisions.settle(&key, first);
        assert!(!decisions.is_open(&key));

        decisions.begin(&key)?;
        decisions.finish(&key, true);
        decisions.settle(&key, first);
        assert!(decisions.is_open(&key));
        Ok(())
    }

    #[test]
    fn a_conflict_differs_from_an_unknown_outcome() -> TestResult {
        for (error, expected, open) in [
            (PortError::Busy(CHANGED.into()), Error::Changed, false),
            (PortError::Busy("gateway".into()), Error::Busy, false),
            (
                PortError::Busy(wire::OUTCOME_UNKNOWN.into()),
                Error::OutcomeUnknown,
                true,
            ),
            (PortError::Revoked, Error::OutcomeUnknown, true),
            (
                PortError::Protocol("reply".into()),
                Error::OutcomeUnknown,
                true,
            ),
        ] {
            let phone = Phone::new(vec![Ok(reviewed()?), Err(error)])?;
            let review = phone.review()?;
            assert_eq!(phone.decide(&review), Err(expected));
            let key = (
                NodeId::from_str(phone.profile.server_node_id.clone()),
                id()?,
            );
            assert_eq!(phone.core.shared.device_decisions.is_open(&key), open);
        }
        assert_eq!(failure(PortError::Revoked, false), Error::Revoked);
        Ok(())
    }

    #[test]
    fn a_server_without_the_feature_is_not_an_empty_list() -> TestResult {
        let page = |phone: &Phone| phone.core.device_access_page(phone.profile.clone(), None);
        let phone = Phone::with_features(vec![Ok(empty_page())], &[])?;
        assert_eq!(page(&phone), Err(Error::Unsupported));
        assert!(phone.port.sent().is_empty());

        let phone = Phone::new(vec![Ok(empty_page())])?;
        assert!(page(&phone)?.requests.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_input_is_refused_on_the_phone() -> TestResult {
        let phone = Phone::new(Vec::new())?;
        let profile = || phone.profile.clone();
        assert_eq!(
            phone.core.device_access_ask(
                profile(),
                MobileDeviceAccessAsk::Role {
                    role: MobileTier::Owner
                }
            ),
            Err(Error::Invalid)
        );
        assert_eq!(
            phone.core.device_access_set_default(
                profile(),
                MobileTier::Owner,
                MobileDeviceAccessTerm::UntilRevoked,
                0
            ),
            Err(Error::Invalid)
        );
        assert_eq!(
            phone
                .core
                .device_access_review(
                    profile(),
                    "a".repeat(32),
                    0,
                    MobileDeviceAccessChoice::Refuse
                )
                .err(),
            Some(Error::Invalid)
        );
        assert_eq!(
            phone.core.device_access_get(profile(), "A".repeat(32)),
            Err(Error::Invalid)
        );
        assert_eq!(
            phone
                .core
                .device_access_propose(profile(), "HARW:PROFILE:1:BB8".into()),
            Err(Error::InvalidCode)
        );
        assert!(phone.port.sent().is_empty());
        Ok(())
    }

    #[test]
    fn a_storage_error_of_the_server_keeps_the_chat_link() -> TestResult {
        let phone = Phone::new(vec![Err(PortError::Transport("host error".into()))])?;
        assert_eq!(
            phone.core.device_access_page(phone.profile.clone(), None),
            Err(Error::Unavailable)
        );
        assert!(!phone.link.stop.is_cancelled());
        assert!(phone.link.failure.borrow().is_none());
        Ok(())
    }

    #[test]
    fn a_joined_profile_must_name_the_selected_server() -> TestResult {
        let phone = Phone::new(Vec::new())?;
        let mut own = phone.profile.clone();
        own.admin_url = Some("https://admin.example.org".into());
        let mut foreign_node = phone.profile.clone();
        foreign_node.server_node_id = "node-other".into();
        let mut foreign_key = phone.profile.clone();
        foreign_key.server_public_key_hex = server()?.server_public_key_hex;
        for (text, expected) in [
            (serde_json::to_string(&own)?, Some(own)),
            (serde_json::to_string(&foreign_node)?, None),
            (serde_json::to_string(&foreign_key)?, None),
            ("not a profile".into(), None),
        ] {
            lock(&phone.port.answers).push_back(Ok(open(Some(text))?));
            let detail = phone.get()?;
            assert_eq!(detail.server_profile, expected);
            assert_eq!(detail.request.label, "Tablet");
        }
        Ok(())
    }

    #[test]
    fn permissions_and_labels_are_normalized_for_the_wire() {
        use MobileDeviceAccessRight as Right;
        assert_eq!(
            wire_rights(vec![
                Right::ManageLifecycle,
                Right::Discover,
                Right::SendMessage,
                Right::Discover,
            ]),
            [
                AssistantCapability::Discover,
                AssistantCapability::SendMessage,
                AssistantCapability::ManageLifecycle,
            ]
        );
        assert_eq!(safe_label(" My\u{202e} phone\n"), "My phone");
        assert_eq!(safe_label(&"x".repeat(128)), "x".repeat(64));
        assert_eq!(safe_label("\u{200d}"), "device");
    }

    #[test]
    fn only_the_visible_link_asks_for_device_requests() {
        let wanted = |features: &[String]| features.iter().any(|f| f == wire::FEATURE);
        assert!(wanted(&session_options("Phone").features));
        assert!(!wanted(&requested_features()));
    }
}

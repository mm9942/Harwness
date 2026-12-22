//! Optional feature device_access_v1: requests for device access and their decision.
//!
//! An enrolled device reads its own access and asks for access or a renewal.
//! An owner device lists requests and decides them. The host may grant the
//! feature only on the regular Session connection of an authenticated human
//! device, never to an agent, and the method is not a model tool.
//!
//! No request states who is asking: the subject is always the authenticated
//! caller. IDs, revisions and digests are selections and comparisons, never
//! evidence of a right. The role Owner can be shown, but never be asked for,
//! approved or given a default here.
//!
//! `List`, `Get` and `Review` are reads. After an uncertain result of any
//! other command the client reads the request again and never repeats the
//! change. An absent optional field means unknown or not given, never off.

use std::{collections::HashSet, fmt, num::NonZeroU64};

use harw_types::{ContentDigest, DeviceId, NodeId, PermissionTier};
use serde::{Deserialize, Serialize};

use crate::{
    PortError,
    uia::{AssistantCapability, AssistantInstanceId, MAX_PROFILE_ASSISTANTS, is_safe_display_name},
};

pub const METHOD: &str = "device.access_v1";
pub const FEATURE: &str = "device_access_v1";

pub const MIN_TERM_SECS: u32 = 3600;
pub const MAX_TERM_SECS: u32 = 366 * 86_400;
/// Most requests of one page.
pub const MAX_ROWS: usize = 20;
pub const MAX_LABEL_CHARS: usize = 64;

/// Busy detail when a change may or may not have been written. It travels the
/// wire unchanged, so both sides recognize the same text.
pub const OUTCOME_UNKNOWN: &str = "device access outcome unknown";
/// Busy detail when the request is no longer what the caller saw. Nothing was changed.
pub const CHANGED: &str = "the device access request has changed";

/// An ML-DSA-65 public key: 1952 bytes in hex.
const PUBLIC_KEY_HEX_LEN: usize = 3904;
const MAX_ID_BYTES: usize = 192;
const MAX_PROFILE_BYTES: usize = 16 * 1024;

fn invalid() -> PortError {
    PortError::Protocol("invalid device access value".into())
}

fn mismatch() -> PortError {
    PortError::Protocol("device access reply does not match the request".into())
}

fn check(valid: bool) -> Result<(), PortError> {
    if valid { Ok(()) } else { Err(invalid()) }
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn safe_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_ID_BYTES && !value.chars().any(char::is_control)
}

fn safe_label(value: &str) -> bool {
    is_safe_display_name(value) && value.chars().count() <= MAX_LABEL_CHARS
}

/// Non-empty, in declaration order and without duplicates.
fn safe_permissions(permissions: &[AssistantCapability]) -> bool {
    !permissions.is_empty() && permissions.is_sorted_by(|a, b| (*a as u8) < (*b as u8))
}

/// Host-issued identity of one request.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RequestId(String);

impl RequestId {
    pub fn parse(value: &str) -> Result<Self, PortError> {
        Self::try_from(value.to_owned())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RequestId {
    type Error = PortError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !hex(&value, 32) {
            return Err(PortError::Protocol(
                "invalid device access request ID".into(),
            ));
        }
        Ok(Self(value))
    }
}

impl fmt::Debug for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RequestId(..)")
    }
}

/// A duration the owner chooses. The host turns it into one [`End`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Term {
    Seconds(u32),
    UntilRevoked,
}

impl Term {
    pub fn validate(&self) -> Result<(), PortError> {
        check(match self {
            Self::Seconds(secs) => (MIN_TERM_SECS..=MAX_TERM_SECS).contains(secs),
            Self::UntilRevoked => true,
        })
    }
}

/// When an access ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum End {
    /// Unix seconds.
    At(i64),
    UntilRevoked,
}

impl End {
    pub fn validate(&self) -> Result<(), PortError> {
        check(match self {
            Self::At(unix) => *unix > 0,
            Self::UntilRevoked => true,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Continue an assistant access that ends or ended.
    Renewal,
    /// Assistant access the device does not have yet.
    Access,
    /// Another or a continued role.
    Role,
    /// A device that is not enrolled yet.
    Join,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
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

/// The device a request is about, as the host authenticated or enrolled it.
/// A provider must shorten labels of older registries to [`MAX_LABEL_CHARS`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    pub device: DeviceId,
    pub node: NodeId,
    pub label: String,
    /// "blake3:" and 16 hex characters, to compare the key by eye.
    pub key_code: String,
}

impl Subject {
    pub fn validate(&self) -> Result<(), PortError> {
        check(
            safe_id(self.device.as_str())
                && safe_id(self.node.as_str())
                && safe_label(&self.label)
                && self
                    .key_code
                    .strip_prefix("blake3:")
                    .is_some_and(|code| hex(code, 16)),
        )
    }
}

/// Permissions for one personal assistant. A provider must shorten names of
/// older registries until they are safe display names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantAccess {
    pub instance: AssistantInstanceId,
    pub name: String,
    /// In declaration order, without duplicates.
    pub permissions: Vec<AssistantCapability>,
}

impl AssistantAccess {
    pub fn validate(&self) -> Result<(), PortError> {
        check(is_safe_display_name(&self.name) && safe_permissions(&self.permissions))
    }
}

/// Everything one approval gives. At least one of `role` and `assistant` is set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub term: Term,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<PermissionTier>,
    /// The device may answer approval questions.
    pub approvals: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<AssistantAccess>,
}

impl Approval {
    pub fn validate(&self) -> Result<(), PortError> {
        self.term.validate()?;
        if let Some(assistant) = &self.assistant {
            assistant.validate()?;
        }
        check(
            self.role != Some(PermissionTier::Owner)
                && (self.role.is_some() || self.assistant.is_some()),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Refuse,
    Approve(Approval),
}

impl Choice {
    pub fn validate(&self) -> Result<(), PortError> {
        match self {
            Self::Refuse => Ok(()),
            Self::Approve(approval) => approval.validate(),
        }
    }

    // The provider normalizes the content, so replies compare only the kind.
    fn same_kind(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Refuse, Self::Refuse) | (Self::Approve(_), Self::Approve(_))
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// On the gateway's own machine.
    Local,
    /// On the admin page.
    Admin,
    Device(DeviceId),
}

/// Why an approval did not take effect. Never carries content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    /// Key, membership, role or permission changed since the review.
    SubjectChanged,
    Revoked,
    /// The gateway can apply this only after a restart.
    RestartRequired,
    Storage,
    Internal,
}

/// The one recorded answer to a request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub choice: Choice,
    pub by: DecidedBy,
    pub at_unix: i64,
    /// Computed once when the approval was recorded. Absent for a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<End>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureCode>,
}

impl Decision {
    pub fn validate(&self) -> Result<(), PortError> {
        self.choice.validate()?;
        if let Some(end) = &self.end {
            end.validate()?;
        }
        check(
            self.at_unix > 0
                && match &self.choice {
                    Choice::Approve(_) => self.end.is_some(),
                    Choice::Refuse => self.end.is_none() && self.failure.is_none(),
                }
                && match &self.by {
                    DecidedBy::Device(device) => safe_id(device.as_str()),
                    DecidedBy::Local | DecidedBy::Admin => true,
                },
        )
    }

    fn approved(&self) -> bool {
        matches!(self.choice, Choice::Approve(_))
    }
}

/// One request as the host stores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub id: RequestId,
    pub revision: NonZeroU64,
    pub kind: Kind,
    pub state: State,
    pub subject: Subject,
    /// May be Owner. Absent for a device without a role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_role: Option<PermissionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_role: Option<PermissionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<AssistantAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_end: Option<End>,
    pub proposed: Term,
    /// An approval also counts the device as belonging to the same person.
    pub needs_membership: bool,
    pub created_unix: i64,
    pub closes_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
}

impl Row {
    pub fn validate(&self) -> Result<(), PortError> {
        self.subject.validate()?;
        self.proposed.validate()?;
        if let Some(assistant) = &self.assistant {
            assistant.validate()?;
        }
        if let Some(end) = &self.current_end {
            end.validate()?;
        }
        if let Some(decision) = &self.decision {
            decision.validate()?;
        }
        let kind = match self.kind {
            Kind::Renewal => self.assistant.is_some(),
            Kind::Role | Kind::Join => self.requested_role.is_some(),
            Kind::Access => true,
        };
        let state = match (self.state, &self.decision) {
            (State::Open | State::Superseded | State::Lapsed, None) => true,
            (State::Superseded | State::Lapsed, Some(decision)) => decision.failure.is_none(),
            (State::Refused, Some(decision)) => !decision.approved(),
            (State::Applying, Some(decision)) => decision.approved(),
            (State::Applied, Some(decision)) => decision.approved() && decision.failure.is_none(),
            (State::Failed, Some(decision)) => decision.approved() && decision.failure.is_some(),
            (State::Open, Some(_))
            | (State::Applying | State::Applied | State::Refused | State::Failed, None) => false,
        };
        check(
            self.requested_role != Some(PermissionTier::Owner)
                && self.created_unix > 0
                && self.closes_unix > self.created_unix
                && kind
                && state,
        )
    }
}

/// A new device as an owner device read it from its enrollment code.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    pub label: String,
    pub node: NodeId,
    pub public_key_hex: String,
}

impl Enrollment {
    pub fn validate(&self) -> Result<(), PortError> {
        check(
            safe_label(&self.label)
                && safe_id(self.node.as_str())
                && hex(&self.public_key_hex, PUBLIC_KEY_HEX_LEN),
        )
    }
}

impl fmt::Debug for Enrollment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Enrollment")
            .field("label", &self.label)
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

/// What a device asks for itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Ask {
    Assistant {
        /// Absent = the assistant the host selects for this device.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<AssistantInstanceId>,
        permissions: Vec<AssistantCapability>,
    },
    Role {
        role: PermissionTier,
    },
}

impl Ask {
    pub fn validate(&self) -> Result<(), PortError> {
        check(match self {
            Self::Assistant { permissions, .. } => safe_permissions(permissions),
            Self::Role { role } => *role != PermissionTier::Owner,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    List {
        /// `more` of the previous page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<RequestId>,
        limit: u8,
    },
    Get {
        id: RequestId,
    },
    Ask(Ask),
    /// Create a [`Kind::Join`] request for a scanned device.
    Propose(Enrollment),
    /// Show the exact effect of a choice. Changes nothing.
    Review {
        id: RequestId,
        revision: NonZeroU64,
        choice: Choice,
    },
    /// Decide exactly what [`Reply::Reviewed`] showed.
    Decide {
        id: RequestId,
        revision: NonZeroU64,
        choice: Choice,
        review: ContentDigest,
    },
    SetDefault {
        role: PermissionTier,
        term: Term,
        /// [`Page::revision`] the owner saw.
        revision: u64,
    },
}

impl Command {
    pub fn validate(&self) -> Result<(), PortError> {
        match self {
            Self::List { limit, .. } => check((1..=MAX_ROWS).contains(&usize::from(*limit))),
            Self::Get { .. } => Ok(()),
            Self::Ask(ask) => ask.validate(),
            Self::Propose(enrollment) => enrollment.validate(),
            Self::Review { choice, .. } | Self::Decide { choice, .. } => choice.validate(),
            Self::SetDefault { role, term, .. } => {
                term.validate()?;
                check(*role != PermissionTier::Owner)
            }
        }
    }

    /// Only an owner device with the approve capability may send this.
    #[must_use]
    pub const fn needs_owner(&self) -> bool {
        matches!(
            self,
            Self::Propose(_) | Self::Review { .. } | Self::Decide { .. } | Self::SetDefault { .. }
        )
    }

    /// The command may change stored state, so its outcome can be uncertain.
    #[must_use]
    pub const fn writes(&self) -> bool {
        matches!(
            self,
            Self::Ask(_) | Self::Propose(_) | Self::Decide { .. } | Self::SetDefault { .. }
        )
    }
}

/// The caller's own access and the requests it may see.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    /// Revision of the defaults, for [`Command::SetDefault`].
    pub revision: u64,
    /// The caller may decide requests on this connection.
    pub owner: bool,
    /// In role order, each role at most once.
    pub defaults: Vec<(PermissionTier, Term)>,
    pub own_role: PermissionTier,
    pub own_role_end: End,
    pub own_assistants: Vec<(AssistantAccess, End)>,
    /// Without `owner` only requests of the caller's own device.
    pub rows: Vec<Row>,
    /// The last row's ID when more rows follow. Pass it as the next `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<RequestId>,
}

impl Page {
    pub fn validate(&self) -> Result<(), PortError> {
        check(
            self.defaults.is_sorted_by(|a, b| a.0 < b.0)
                && self.own_assistants.len() <= MAX_PROFILE_ASSISTANTS
                && self.rows.len() <= MAX_ROWS,
        )?;
        for (role, term) in &self.defaults {
            term.validate()?;
            check(*role != PermissionTier::Owner)?;
        }
        self.own_role_end.validate()?;
        let mut instances = HashSet::new();
        for (assistant, end) in &self.own_assistants {
            assistant.validate()?;
            end.validate()?;
            check(instances.insert(&assistant.instance))?;
        }
        let mut ids = HashSet::new();
        for row in &self.rows {
            row.validate()?;
            check(ids.insert(&row.id))?;
        }
        check(
            self.more
                .as_ref()
                .is_none_or(|more| self.rows.last().is_some_and(|last| last.id == *more)),
        )
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "one short-lived reply per call; boxing would only complicate its users"
)]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Page(Page),
    Row {
        row: Row,
        /// Server profile for a joined device. Only an owner receives it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    Reviewed {
        row: Row,
        /// Pass it unchanged to [`Command::Decide`].
        review: ContentDigest,
        /// Absent when the present access cannot be expressed as an
        /// [`Approval`]: the role Owner or a term outside the limits.
        /// `current_role` and `current_end` of the row carry the truth.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Approval>,
        /// The normalized choice that a decision records.
        after: Choice,
    },
}

impl Reply {
    pub fn validate(&self) -> Result<(), PortError> {
        match self {
            Self::Page(page) => page.validate(),
            Self::Row { row, profile } => {
                row.validate()?;
                check(profile.as_ref().is_none_or(|profile| {
                    !profile.is_empty()
                        && profile.len() <= MAX_PROFILE_BYTES
                        && !profile.chars().any(char::is_control)
                }))
            }
            Self::Reviewed {
                row, before, after, ..
            } => {
                row.validate()?;
                if let Some(before) = before {
                    before.validate()?;
                }
                after.validate()
            }
        }
    }

    /// Check that this reply answers `command`.
    pub fn validate_for(&self, command: &Command) -> Result<(), PortError> {
        self.validate()?;
        let answers = match (command, self) {
            (Command::List { after, limit }, Self::Page(page)) => {
                page.rows.len() <= usize::from(*limit)
                    && after
                        .as_ref()
                        .is_none_or(|after| page.rows.iter().all(|row| row.id != *after))
            }
            (Command::SetDefault { .. }, Self::Page(_)) => true,
            (Command::Get { id }, Self::Row { row, .. }) => row.id == *id,
            (Command::Ask(_), Self::Row { row, .. }) => row.kind != Kind::Join,
            (Command::Propose(enrollment), Self::Row { row, .. }) => {
                row.kind == Kind::Join && row.subject.node == enrollment.node
            }
            (
                Command::Review {
                    id,
                    revision,
                    choice,
                },
                Self::Reviewed { row, after, .. },
            ) => row.id == *id && row.revision == *revision && after.same_kind(choice),
            (Command::Decide { id, choice, .. }, Self::Row { row, .. }) => {
                row.id == *id
                    && row
                        .decision
                        .as_ref()
                        .is_some_and(|decision| decision.choice.same_kind(choice))
            }
            _ => false,
        };
        if answers { Ok(()) } else { Err(mismatch()) }
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Page(page) => f.debug_tuple("Page").field(page).finish(),
            Self::Row { row, profile } => f
                .debug_struct("Row")
                .field("row", row)
                .field("has_profile", &profile.is_some())
                .finish(),
            Self::Reviewed {
                row,
                review,
                before,
                after,
            } => f
                .debug_struct("Reviewed")
                .field("row", row)
                .field("review", review)
                .field("before", before)
                .field("after", after)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::methods::{SESSION_METHODS, TOOL_METHODS};
    use crate::test_support::{TestResult, ctx, missing};

    fn id(digit: char) -> TestResult<RequestId> {
        RequestId::parse(&digit.to_string().repeat(32)).map_err(ctx("request id"))
    }

    fn node(name: &str) -> TestResult<NodeId> {
        NodeId::try_from_str(name).map_err(ctx("node id"))
    }

    fn assistant() -> TestResult<AssistantAccess> {
        Ok(AssistantAccess {
            instance: AssistantInstanceId::parse("uia-1").map_err(ctx("instance"))?,
            name: "Ada".into(),
            permissions: vec![
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
        })
    }

    fn approval() -> TestResult<Approval> {
        Ok(Approval {
            term: Term::Seconds(30 * 86_400),
            role: Some(PermissionTier::Operator),
            approvals: false,
            assistant: Some(assistant()?),
        })
    }

    fn open_row() -> TestResult<Row> {
        Ok(Row {
            id: id('a')?,
            revision: NonZeroU64::MIN,
            kind: Kind::Renewal,
            state: State::Open,
            subject: Subject {
                device: DeviceId::try_from_str("phone-a").map_err(ctx("device id"))?,
                node: node("node-a")?,
                label: "Phone".into(),
                key_code: format!("blake3:{}", "0f".repeat(8)),
            },
            current_role: Some(PermissionTier::Owner),
            requested_role: None,
            assistant: Some(assistant()?),
            current_end: Some(End::At(2_000)),
            proposed: Term::Seconds(MIN_TERM_SECS),
            needs_membership: false,
            created_unix: 1_000,
            closes_unix: 3_000,
            decision: None,
        })
    }

    fn approved() -> TestResult<Decision> {
        Ok(Decision {
            choice: Choice::Approve(approval()?),
            by: DecidedBy::Device(DeviceId::try_from_str("owner-a").map_err(ctx("device id"))?),
            at_unix: 1_500,
            end: Some(End::At(9_000)),
            failure: None,
        })
    }

    fn refused() -> Decision {
        Decision {
            choice: Choice::Refuse,
            by: DecidedBy::Local,
            at_unix: 1_500,
            end: None,
            failure: None,
        }
    }

    fn decided_row(state: State, decision: Decision) -> TestResult<Row> {
        Ok(Row {
            state,
            decision: Some(decision),
            ..open_row()?
        })
    }

    fn enrollment() -> TestResult<Enrollment> {
        Ok(Enrollment {
            label: "New phone".into(),
            node: node("node-new")?,
            public_key_hex: "c3".repeat(1952),
        })
    }

    fn join_row() -> TestResult<Row> {
        let mut row = open_row()?;
        row.kind = Kind::Join;
        row.assistant = None;
        row.current_role = None;
        row.current_end = None;
        row.requested_role = Some(PermissionTier::Observer);
        row.subject.node = node("node-new")?;
        Ok(row)
    }

    fn page() -> TestResult<Page> {
        Ok(Page {
            revision: 3,
            owner: true,
            defaults: vec![
                (PermissionTier::Observer, Term::Seconds(30 * 86_400)),
                (PermissionTier::Operator, Term::UntilRevoked),
            ],
            own_role: PermissionTier::Owner,
            own_role_end: End::UntilRevoked,
            own_assistants: vec![(assistant()?, End::At(5_000))],
            rows: vec![open_row()?],
            more: Some(id('a')?),
        })
    }

    fn reviewed() -> TestResult<Reply> {
        Ok(Reply::Reviewed {
            row: open_row()?,
            review: ContentDigest::of(b"review"),
            before: Some(approval()?),
            after: Choice::Approve(approval()?),
        })
    }

    fn commands() -> TestResult<Vec<Command>> {
        Ok(vec![
            Command::List {
                after: Some(id('b')?),
                limit: 20,
            },
            Command::Get { id: id('a')? },
            Command::Ask(Ask::Assistant {
                instance: None,
                permissions: assistant()?.permissions,
            }),
            Command::Ask(Ask::Role {
                role: PermissionTier::Maintainer,
            }),
            Command::Propose(enrollment()?),
            Command::Review {
                id: id('a')?,
                revision: NonZeroU64::MIN,
                choice: Choice::Approve(approval()?),
            },
            Command::Decide {
                id: id('a')?,
                revision: NonZeroU64::MIN,
                choice: Choice::Refuse,
                review: ContentDigest::of(b"review"),
            },
            Command::SetDefault {
                role: PermissionTier::Operator,
                term: Term::Seconds(MAX_TERM_SECS),
                revision: 0,
            },
        ])
    }

    fn replies() -> TestResult<Vec<Reply>> {
        Ok(vec![
            Reply::Page(page()?),
            Reply::Row {
                row: decided_row(State::Applied, approved()?)?,
                profile: Some("HARW:PROFILE:2:synthetic".into()),
            },
            reviewed()?,
        ])
    }

    fn encode<T: Serialize>(value: &T) -> TestResult<Value> {
        serde_json::to_value(value).map_err(ctx("encode"))
    }

    #[test]
    fn commands_and_replies_round_trip() -> TestResult {
        for command in commands()? {
            command.validate().map_err(ctx("command"))?;
            let back: Command =
                serde_json::from_value(encode(&command)?).map_err(ctx("decode command"))?;
            assert_eq!(back, command);
        }
        for reply in replies()? {
            reply.validate().map_err(ctx("reply"))?;
            let back: Reply =
                serde_json::from_value(encode(&reply)?).map_err(ctx("decode reply"))?;
            assert!(back == reply);
        }
        assert_eq!(
            encode(&Command::List {
                after: None,
                limit: 5
            })?,
            json!({"list": {"limit": 5}})
        );
        assert_eq!(
            encode(&Command::Ask(Ask::Role {
                role: PermissionTier::Observer
            }))?,
            json!({"ask": {"role": {"role": "observer"}}})
        );
        Ok(())
    }

    /// Add one unknown field at `path` and expect a refusal.
    fn refuses_extra<T>(value: &T, path: &str) -> TestResult
    where
        T: Serialize + serde::de::DeserializeOwned,
    {
        let mut encoded = encode(value)?;
        encoded
            .pointer_mut(path)
            .and_then(Value::as_object_mut)
            .ok_or_else(missing("object at path"))?
            .insert("extra".into(), json!(1));
        assert!(serde_json::from_value::<T>(encoded).is_err(), "{path}");
        Ok(())
    }

    #[test]
    fn unknown_fields_are_refused_at_every_level() -> TestResult {
        for command in commands()? {
            let encoded = encode(&command)?;
            let name = encoded
                .as_object()
                .and_then(|map| map.keys().next().cloned())
                .ok_or_else(missing("command name"))?;
            refuses_extra(&command, "")?;
            refuses_extra(&command, &format!("/{name}"))?;
        }
        let review = Command::Review {
            id: id('a')?,
            revision: NonZeroU64::MIN,
            choice: Choice::Approve(approval()?),
        };
        refuses_extra(&review, "/review/choice/approve")?;
        refuses_extra(&review, "/review/choice/approve/assistant")?;
        let ask = Command::Ask(Ask::Role {
            role: PermissionTier::Observer,
        });
        refuses_extra(&ask, "/ask/role")?;
        let listed = Reply::Page(page()?);
        for path in ["/page", "/page/rows/0", "/page/rows/0/subject"] {
            refuses_extra(&listed, path)?;
        }
        let decided = Reply::Row {
            row: decided_row(State::Applied, approved()?)?,
            profile: None,
        };
        for path in ["/row", "/row/row", "/row/row/decision"] {
            refuses_extra(&decided, path)?;
        }
        refuses_extra(&reviewed()?, "/reviewed")
    }

    #[test]
    fn a_missing_required_value_is_never_a_default() -> TestResult {
        let mut encoded = encode(&approval()?)?;
        encoded
            .as_object_mut()
            .ok_or_else(missing("approval object"))?
            .remove("approvals");
        assert!(serde_json::from_value::<Approval>(encoded).is_err());
        let zero = json!({"review": {"id": "a".repeat(32), "revision": 0, "choice": "refuse"}});
        assert!(serde_json::from_value::<Command>(zero).is_err());
        Ok(())
    }

    #[test]
    fn the_owner_role_is_never_requested_or_approved() -> TestResult {
        let owner = PermissionTier::Owner;
        let mut approval = approval()?;
        approval.role = Some(owner);
        assert!(approval.validate().is_err());
        assert!(
            Command::Review {
                id: id('a')?,
                revision: NonZeroU64::MIN,
                choice: Choice::Approve(approval),
            }
            .validate()
            .is_err()
        );
        assert!(Command::Ask(Ask::Role { role: owner }).validate().is_err());
        assert!(
            Command::SetDefault {
                role: owner,
                term: Term::UntilRevoked,
                revision: 1,
            }
            .validate()
            .is_err()
        );
        let mut row = join_row()?;
        row.requested_role = Some(owner);
        assert!(row.validate().is_err());
        let mut page = page()?;
        page.defaults = vec![(owner, Term::UntilRevoked)];
        assert!(page.validate().is_err());
        Ok(())
    }

    #[test]
    fn terms_limits_ids_and_ends_are_bounded() {
        for secs in [0, MIN_TERM_SECS - 1, MAX_TERM_SECS + 1] {
            assert!(Term::Seconds(secs).validate().is_err());
        }
        assert!(Term::Seconds(MIN_TERM_SECS).validate().is_ok());
        assert!(End::At(0).validate().is_err());
        for limit in [0, 21] {
            assert!(Command::List { after: None, limit }.validate().is_err());
        }
        for bad in [
            String::new(),
            "a".repeat(31),
            "a".repeat(33),
            "A".repeat(32),
            "g".repeat(32),
        ] {
            assert!(RequestId::parse(&bad).is_err());
        }
    }

    #[test]
    fn labels_ids_keys_and_permissions_are_bounded() -> TestResult {
        for bad in [
            String::new(),
            "x".repeat(MAX_LABEL_CHARS + 1),
            "line\nbreak".into(),
            "left\u{202e}right".into(),
        ] {
            let mut row = open_row()?;
            row.subject.label.clone_from(&bad);
            assert!(row.validate().is_err());
            let mut enrollment = enrollment()?;
            enrollment.label = bad;
            assert!(enrollment.validate().is_err());
        }
        for bad in ["n".repeat(MAX_ID_BYTES + 1), "node\u{7}".to_owned()] {
            let mut row = open_row()?;
            row.subject.node = node(&bad)?;
            assert!(row.validate().is_err());
        }
        for bad in ["blake3:0f", "0f0f0f0f0f0f0f0f", "blake3:0F0F0F0F0F0F0F0F"] {
            let mut row = open_row()?;
            row.subject.key_code = bad.into();
            assert!(row.validate().is_err());
        }
        for bad in ["c3".repeat(1951), "C3".repeat(1952)] {
            let mut enrollment = enrollment()?;
            enrollment.public_key_hex = bad;
            assert!(enrollment.validate().is_err());
        }
        let send = AssistantCapability::SendMessage;
        for permissions in [
            vec![],
            vec![send, send],
            vec![send, AssistantCapability::ReadConversation],
        ] {
            let mut access = assistant()?;
            access.permissions.clone_from(&permissions);
            assert!(access.validate().is_err());
            let ask = Ask::Assistant {
                instance: None,
                permissions,
            };
            assert!(ask.validate().is_err());
        }
        let mut empty = approval()?;
        empty.role = None;
        empty.assistant = None;
        assert!(empty.validate().is_err());
        Ok(())
    }

    #[test]
    fn states_and_decisions_fit_together() -> TestResult {
        let failed = Decision {
            failure: Some(FailureCode::SubjectChanged),
            ..approved()?
        };
        for (state, decision, valid) in [
            (State::Open, approved()?, false),
            (State::Applying, approved()?, true),
            (State::Applying, failed.clone(), true),
            (State::Applied, approved()?, true),
            (State::Applied, failed.clone(), false),
            (State::Applied, refused(), false),
            (State::Refused, refused(), true),
            (State::Refused, approved()?, false),
            (State::Failed, failed.clone(), true),
            (State::Failed, approved()?, false),
            (State::Superseded, approved()?, true),
            (State::Lapsed, failed, false),
        ] {
            let row = decided_row(state, decision)?;
            assert_eq!(row.validate().is_ok(), valid, "{state:?}");
        }
        for (state, valid) in [
            (State::Open, true),
            (State::Superseded, true),
            (State::Lapsed, true),
            (State::Applying, false),
            (State::Applied, false),
            (State::Refused, false),
            (State::Failed, false),
        ] {
            let mut row = open_row()?;
            row.state = state;
            assert_eq!(row.validate().is_ok(), valid, "{state:?}");
        }
        let mut endless = approved()?;
        endless.end = None;
        assert!(endless.validate().is_err());
        let mut renewal = open_row()?;
        renewal.assistant = None;
        assert!(renewal.validate().is_err());
        let mut closed = open_row()?;
        closed.closes_unix = closed.created_unix;
        assert!(closed.validate().is_err());
        Ok(())
    }

    #[test]
    fn pages_are_sorted_unique_and_continue_at_their_last_row() -> TestResult {
        let mut unsorted = page()?;
        unsorted.defaults.reverse();
        assert!(unsorted.validate().is_err());
        let mut twice = page()?;
        twice.own_assistants.push((assistant()?, End::UntilRevoked));
        assert!(twice.validate().is_err());
        let mut repeated = page()?;
        repeated.rows.push(open_row()?);
        assert!(repeated.validate().is_err());
        let mut foreign = page()?;
        foreign.more = Some(id('b')?);
        assert!(foreign.validate().is_err());
        let mut empty = page()?;
        empty.rows.clear();
        assert!(empty.validate().is_err());
        empty.more = None;
        assert!(empty.validate().is_ok());
        Ok(())
    }

    #[test]
    fn a_profile_is_bounded_text() -> TestResult {
        for bad in [
            String::new(),
            "x".repeat(MAX_PROFILE_BYTES + 1),
            "two\nlines".into(),
        ] {
            let reply = Reply::Row {
                row: open_row()?,
                profile: Some(bad),
            };
            assert!(reply.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn debug_prints_neither_key_nor_profile() -> TestResult {
        let shown = format!("{:?}", Command::Propose(enrollment()?));
        assert!(!shown.contains("c3c3"));
        let shown = format!(
            "{:?}",
            Reply::Row {
                row: open_row()?,
                profile: Some("HARW:PROFILE:2:synthetic".into()),
            }
        );
        assert!(!shown.contains("synthetic"));
        assert!(shown.contains("has_profile: true"));
        assert_eq!(format!("{:?}", id('a')?), "RequestId(..)");
        Ok(())
    }

    #[test]
    fn a_reply_must_answer_its_command() -> TestResult {
        let row = |row: Row| Reply::Row { row, profile: None };
        let list = |after, limit| Command::List { after, limit };
        let get = Command::Get { id: id('a')? };
        let ask = Command::Ask(Ask::Role {
            role: PermissionTier::Observer,
        });
        let propose = Command::Propose(enrollment()?);
        let review = |id, choice| Command::Review {
            id,
            revision: NonZeroU64::MIN,
            choice,
        };
        let decide = |choice| -> TestResult<Command> {
            Ok(Command::Decide {
                id: id('a')?,
                revision: NonZeroU64::MIN,
                choice,
                review: ContentDigest::of(b"review"),
            })
        };
        let approve = || approval().map(Choice::Approve);

        for (command, reply) in [
            (list(None, 1), Reply::Page(page()?)),
            (
                Command::SetDefault {
                    role: PermissionTier::Observer,
                    term: Term::UntilRevoked,
                    revision: 3,
                },
                Reply::Page(page()?),
            ),
            (get.clone(), row(open_row()?)),
            (ask.clone(), row(open_row()?)),
            (propose.clone(), row(join_row()?)),
            (review(id('a')?, approve()?), reviewed()?),
            (
                decide(approve()?)?,
                row(decided_row(State::Applying, approved()?)?),
            ),
            (
                decide(Choice::Refuse)?,
                row(decided_row(State::Refused, refused())?),
            ),
        ] {
            assert!(reply.validate_for(&command).is_ok(), "{command:?}");
        }

        let mut other = open_row()?;
        other.id = id('b')?;
        let mut two = page()?;
        two.rows.push(other.clone());
        two.more = None;
        let mut foreign_join = join_row()?;
        foreign_join.subject.node = node("node-other")?;
        let mut newer = open_row()?;
        newer.revision = NonZeroU64::MAX;
        for (command, reply) in [
            (list(None, 1), Reply::Page(two)),
            (list(Some(id('a')?), 5), Reply::Page(page()?)),
            (list(None, 5), row(open_row()?)),
            (get, row(other)),
            (ask, row(join_row()?)),
            (propose.clone(), row(foreign_join)),
            (propose, row(open_row()?)),
            (review(id('b')?, approve()?), reviewed()?),
            (review(id('a')?, Choice::Refuse), reviewed()?),
            (
                review(id('a')?, approve()?),
                Reply::Reviewed {
                    row: newer,
                    review: ContentDigest::of(b"review"),
                    before: None,
                    after: approve()?,
                },
            ),
            (decide(Choice::Refuse)?, row(open_row()?)),
            (
                decide(Choice::Refuse)?,
                row(decided_row(State::Applying, approved()?)?),
            ),
        ] {
            assert!(reply.validate_for(&command).is_err(), "{command:?}");
        }
        Ok(())
    }

    #[test]
    fn command_classes_are_fixed() -> TestResult {
        let classes: Vec<(bool, bool)> = commands()?
            .iter()
            .map(|command| (command.needs_owner(), command.writes()))
            .collect();
        assert_eq!(
            classes,
            [
                (false, false),
                (false, false),
                (false, true),
                (false, true),
                (true, true),
                (true, false),
                (true, true),
                (true, true),
            ]
        );
        Ok(())
    }

    #[test]
    fn the_method_is_neither_a_basic_session_method_nor_a_tool() {
        assert!(!SESSION_METHODS.contains(&METHOD));
        assert!(!TOOL_METHODS.contains(&METHOD));
    }
}

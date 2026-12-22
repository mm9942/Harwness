//! Pre-approved work between independently pinned coordinators, in two
//! separately negotiated versions. The grant is resolved locally at each end.
//!
//! [`CAPABILITY`] is one text review. Neither evidence bytes nor an arbitrary
//! task, path, lease credential or URL can be sent over it.
//!
//! [`WORK_CAPABILITY`] is one analysis or review by the recipient's own model.
//! Every command repeats the complete [`PeerWorkTerms`], which the recipient
//! compares with its own approved grant. Terms never grant anything, and
//! artifact bytes, paths and credentials are not sent here either. A peer that
//! only knows the first version never sees a field of the second one.

use std::{
    fmt,
    num::{NonZeroU32, NonZeroU64},
};

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::uia::{
    ASSISTANT_CONTRIBUTION_ARTIFACTS, AssistantContributionKind, AssistantContributionResult,
    AssistantContributionSpec, AssistantCooperationChange, AssistantInstanceId,
    AssistantInstanceKey,
};

pub const PATH: &str = "/harw/agent-internal/v1/peer-work";
pub const CAPABILITY_HEADER: &str = "x-harw-internal-peer-work";
pub const CAPABILITY: &str = "text-review-v1";
pub const MEDIA_TYPE: &str = "application/vnd.harw.internal.peer-work-v1+json";
pub const MAX_FRAME: usize = 4096;

pub const WORK_CAPABILITY: &str = "assistant-work-v1";
pub const WORK_MEDIA_TYPE: &str = "application/vnd.harw.internal.assistant-work-v1+json";
pub const MAX_WORK_COMMAND: usize = 32 * 1024;
pub const MAX_WORK_RECEIPT: usize = 96 * 1024;
/// Largest serialized result.
pub const MAX_WORK_RESULT: u32 = 64 * 1024;
/// Most delegations before one request, and the largest depth.
pub const MAX_DELEGATION_DEPTH: u8 = 4;
const MAX_WORK_TOKENS: u64 = 1_000_000;
const MAX_WORK_WALL_SECS: u32 = 3600;

/// The negotiated version. A connection never changes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wire {
    TextReview,
    AssistantWork,
}

impl Wire {
    #[must_use]
    pub const fn capability(self) -> &'static str {
        match self {
            Self::TextReview => CAPABILITY,
            Self::AssistantWork => WORK_CAPABILITY,
        }
    }

    #[must_use]
    pub const fn media_type(self) -> &'static str {
        match self {
            Self::TextReview => MEDIA_TYPE,
            Self::AssistantWork => WORK_MEDIA_TYPE,
        }
    }

    #[must_use]
    pub const fn max_command(self) -> usize {
        match self {
            Self::TextReview => MAX_FRAME,
            Self::AssistantWork => MAX_WORK_COMMAND,
        }
    }

    #[must_use]
    pub const fn max_receipt(self) -> usize {
        match self {
            Self::TextReview => MAX_FRAME,
            Self::AssistantWork => MAX_WORK_RECEIPT,
        }
    }
}

/// The logical key survives retry and reconfiguration. The operation also
/// commits to both grants, principals, epochs, budget, purpose and evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub recipient: AssistantInstanceId,
    pub logical_key: ContentDigest,
    pub operation: ContentDigest,
    pub work_id: WorkId,
    pub attempt: NonZeroU32,
}

/// Issued exclusively from a real target JobStore lease. The nonce never
/// leaves the recipient and cannot be inferred from this commitment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub lease_epoch: NonZeroU64,
    pub lease_commitment: ContentDigest,
    pub expires_at: Timestamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Admit,
    Execute { placement: Placement },
    Inspect,
    Cancel,
}

/// Who receives the brief, the criteria and the artifacts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressTarget {
    /// Only the model that the recipient assistant is configured with.
    RecipientModel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerEgress {
    pub to: EgressTarget,
    pub max_bytes: NonZeroU64,
}

/// One artifact that both owners staged themselves.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerResource {
    pub digest: ContentDigest,
    pub max_bytes: NonZeroU32,
}

/// One earlier request that led to this one. The requester is a commitment,
/// see [`assistant_commitment`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerAncestor {
    pub requester: ContentDigest,
    pub operation: ContentDigest,
    pub depth: u8,
    pub max_tokens: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micro_usd: Option<NonZeroU64>,
    pub wall_secs: NonZeroU32,
    pub deadline: Timestamp,
}

/// The complete terms of one analysis or review.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerWorkTerms {
    pub purpose: AssistantContributionKind,
    pub brief: String,
    /// The result answers each of these exactly once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance: Vec<String>,
    pub resources: Vec<PeerResource>,
    pub egress: PeerEgress,
    pub max_tokens: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micro_usd: Option<NonZeroU64>,
    pub wall_secs: NonZeroU32,
    pub deadline: Timestamp,
    /// How many further delegations may follow. Zero allows none.
    #[serde(default)]
    pub depth: u8,
    /// Root first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestry: Vec<PeerAncestor>,
}

impl fmt::Debug for PeerWorkTerms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerWorkTerms")
            .field("purpose", &self.purpose)
            .finish_non_exhaustive()
    }
}

/// Why a recipient does not take on a request. No further detail is sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclineReason {
    PurposeNotAccepted,
    TokenLimit,
    TimeLimit,
    SizeLimit,
    CostLimit,
    /// A cost limit applies, but the recipient has no price to compare with.
    CostUnknown,
    NoModel,
    Expired,
    /// The recipient already asked for work that led to this request.
    Cycle,
    DepthLimit,
    /// The request asks for more than the one it came from.
    ParentBudget,
}

/// What an attempt consumed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkUse {
    /// None if nobody measured it, which is not the same as zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    pub wall_secs: u64,
}

/// Names one assistant in an ancestry without disclosing it.
pub fn assistant_commitment(
    key: &AssistantInstanceKey,
) -> Result<ContentDigest, serde_json::Error> {
    let material = serde_json::to_vec(&("harw.peer-work.assistant/v1", key))?;
    Ok(ContentDigest::of(&material))
}

/// The part of the terms that a delegated request can only shrink.
#[derive(Clone, Copy)]
struct Share {
    depth: u8,
    max_tokens: NonZeroU64,
    max_cost_micro_usd: Option<NonZeroU64>,
    wall_secs: NonZeroU32,
    deadline: Timestamp,
}

impl From<&PeerAncestor> for Share {
    fn from(step: &PeerAncestor) -> Self {
        Self {
            depth: step.depth,
            max_tokens: step.max_tokens,
            max_cost_micro_usd: step.max_cost_micro_usd,
            wall_secs: step.wall_secs,
            deadline: step.deadline,
        }
    }
}

impl From<&PeerWorkTerms> for Share {
    fn from(terms: &PeerWorkTerms) -> Self {
        Self {
            depth: terms.depth,
            max_tokens: terms.max_tokens,
            max_cost_micro_usd: terms.max_cost_micro_usd,
            wall_secs: terms.wall_secs,
            deadline: terms.deadline,
        }
    }
}

impl Share {
    fn refuses(&self, child: &Self) -> Option<DeclineReason> {
        if child.depth >= self.depth {
            return Some(DeclineReason::DepthLimit);
        }
        let cost = self
            .max_cost_micro_usd
            .is_some_and(|limit| child.max_cost_micro_usd.is_none_or(|cost| cost > limit));
        (cost
            || child.max_tokens > self.max_tokens
            || child.wall_secs > self.wall_secs
            || child.deadline > self.deadline)
            .then_some(DeclineReason::ParentBudget)
    }
}

impl PeerWorkTerms {
    /// Bounds and text rules. The latter are those of a contribution between
    /// assistants of one gateway.
    #[must_use]
    pub fn valid(&self) -> bool {
        let Ok(recipient) = AssistantInstanceId::parse("peer") else {
            return false;
        };
        let request = AssistantCooperationChange::RequestContribution {
            // None of these is part of the terms. Any well-formed value will do.
            request_id: "peer".into(),
            group: "peer".into(),
            grant: ContentDigest::of(b"harw.peer-work.terms-check/v1").to_string(),
            grant_revision: NonZeroU64::MIN,
            recipient,
            kind: self.purpose,
            // This also refuses repeated and all-zero digests.
            spec: Box::new(AssistantContributionSpec {
                brief: self.brief.clone(),
                criteria: self.acceptance.clone(),
                dependencies: Vec::new(),
                artifacts: self.resources.iter().map(|row| row.digest).collect(),
                max_tokens: self.max_tokens,
                wall_secs: self.wall_secs,
                deadline: self.deadline,
            }),
        };
        let bytes = self
            .acceptance
            .iter()
            .map(|text| text.len() as u64)
            .chain(
                self.resources
                    .iter()
                    .map(|row| u64::from(row.max_bytes.get())),
            )
            .try_fold(self.brief.len() as u64, u64::checked_add);
        matches!(
            self.purpose,
            AssistantContributionKind::Analysis | AssistantContributionKind::Review
        ) && (1..=ASSISTANT_CONTRIBUTION_ARTIFACTS).contains(&self.resources.len())
            && self.max_tokens.get() <= MAX_WORK_TOKENS
            && self.wall_secs.get() <= MAX_WORK_WALL_SECS
            && bytes.is_some_and(|bytes| bytes <= self.egress.max_bytes.get())
            && self.ancestry.len() <= usize::from(MAX_DELEGATION_DEPTH)
            && self.depth <= MAX_DELEGATION_DEPTH
            && request.validate().is_ok()
    }

    /// Why the ancestry alone rules out this recipient. The ancestry is a
    /// claim. The requesting side checks it against its own records.
    #[must_use]
    pub fn refusal(&self, recipient: &ContentDigest) -> Option<DeclineReason> {
        let line = &self.ancestry;
        if line.iter().enumerate().any(|(index, step)| {
            step.requester == *recipient
                || line[..index]
                    .iter()
                    .any(|other| other.requester == step.requester)
        }) {
            return Some(DeclineReason::Cycle);
        }
        let children = line
            .iter()
            .skip(1)
            .map(Share::from)
            .chain([Share::from(self)]);
        line.iter()
            .map(Share::from)
            .zip(children)
            .find_map(|(parent, child)| parent.refuses(&child))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub ticket: Ticket,
    pub operation: Action,
    /// Present on every command of [`Wire::AssistantWork`], and only there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terms: Option<Box<PeerWorkTerms>>,
}

impl Command {
    #[must_use]
    pub fn wire(&self) -> Wire {
        if self.terms.is_some() {
            Wire::AssistantWork
        } else {
            Wire::TextReview
        }
    }

    /// An analysis or review has no separate step that a sender could start.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.terms
            .as_deref()
            .is_none_or(|terms| terms.valid() && !matches!(self.operation, Action::Execute { .. }))
    }
}

/// The entire disclosure ceiling of a text review. No text snippets, paths, prompts, model
/// instructions, untrusted explanations or diagnostic details are returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextReview {
    pub artifact: ContentDigest,
    pub bytes: u32,
    pub lines: u32,
    pub longest_line_bytes: u32,
    pub trailing_whitespace_lines: u32,
    pub final_newline: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum State {
    /// An absent snapshot is never a cancellation or a refund.
    Unseen,
    Reserved,
    Placed {
        placement: Placement,
    },
    /// A read may have occurred. Retain the full charge and never repeat it.
    Uncertain {
        placement: Placement,
    },
    CancelledBeforeAdmission,
    Cancelled {
        placement: Option<Placement>,
        started: bool,
    },
    Failed {
        placement: Placement,
        /// Present exactly for an analysis or review.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        used: Option<WorkUse>,
    },
    Reviewed {
        placement: Placement,
        review: TextReview,
    },
    /// Not refused and not admitted. The same request can be sent again.
    Waiting,
    Declined {
        reason: DeclineReason,
    },
    /// The attempt was claimed. It is never started a second time.
    Running {
        placement: Placement,
    },
    /// Commits to the result, which only [`Receipt::output`] carries.
    Completed {
        placement: Placement,
        result: ContentDigest,
        bytes: u32,
        used: WorkUse,
    },
}

impl State {
    #[must_use]
    pub fn placement(self) -> Option<Placement> {
        match self {
            Self::Placed { placement }
            | Self::Uncertain { placement }
            | Self::Reviewed { placement, .. }
            | Self::Failed { placement, .. }
            | Self::Running { placement }
            | Self::Completed { placement, .. } => Some(placement),
            Self::Cancelled { placement, .. } => placement,
            _ => None,
        }
    }

    #[must_use]
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::CancelledBeforeAdmission
                | Self::Cancelled { .. }
                | Self::Failed { .. }
                | Self::Reviewed { .. }
                | Self::Declined { .. }
                | Self::Completed { .. }
        )
    }

    /// Whether this state exists in that version.
    #[must_use]
    pub fn speaks(self, wire: Wire) -> bool {
        match wire {
            Wire::TextReview => !matches!(
                self,
                Self::Waiting
                    | Self::Declined { .. }
                    | Self::Running { .. }
                    | Self::Completed { .. }
                    | Self::Failed { used: Some(_), .. }
            ),
            Wire::AssistantWork => !matches!(
                self,
                Self::Placed { .. } | Self::Reviewed { .. } | Self::Failed { used: None, .. }
            ),
        }
    }
}

/// A durable result is returned only to an authenticated origin. The digest
/// protects comparisons on replay and is not, by itself, authentication.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub ticket: Ticket,
    pub status: State,
    pub digest: ContentDigest,
    /// The untrusted text of a completed analysis or review. The digest covers
    /// it through [`State::Completed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Box<AssistantContributionResult>>,
}

/// The text of a result must not reach a log.
impl fmt::Debug for Receipt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receipt")
            .field("ticket", &self.ticket)
            .field("status", &self.status)
            .field("digest", &self.digest)
            .field("output", &self.output.is_some())
            .finish()
    }
}

impl Receipt {
    pub fn new(ticket: Ticket, status: State) -> Result<Self, serde_json::Error> {
        let material = serde_json::to_vec(&("harw.peer-work.receipt/v1", &ticket, status))?;
        Ok(Self {
            ticket,
            status,
            digest: ContentDigest::of(&material),
            output: None,
        })
    }

    /// Whether the digest is exact and any output is the one it commits to.
    #[must_use]
    pub fn authentic(&self) -> bool {
        let exact = Self::new(self.ticket.clone(), self.status)
            .is_ok_and(|exact| exact.digest == self.digest);
        exact
            && self.output.as_deref().is_none_or(|output| {
                let State::Completed { result, bytes, .. } = self.status else {
                    return false;
                };
                (1..=MAX_WORK_RESULT).contains(&bytes)
                    && serde_json::to_vec(output).is_ok_and(|text| {
                        u32::try_from(text.len()) == Ok(bytes) && ContentDigest::of(&text) == result
                    })
            })
    }

    #[must_use]
    pub fn matches(&self, command: &Command) -> bool {
        self.ticket == command.ticket
            && self.authentic()
            && self.status.speaks(command.wire())
            && self.output.is_some() == matches!(self.status, State::Completed { .. })
            && match command.operation {
                Action::Execute { placement } => self.status.placement() == Some(placement),
                Action::Cancel => self.status.terminal(),
                Action::Admit => !matches!(self.status, State::Unseen),
                Action::Inspect => true,
            }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn ticket() -> Result<Ticket, Box<dyn std::error::Error>> {
        Ok(Ticket {
            recipient: AssistantInstanceId::parse("second")?,
            logical_key: ContentDigest::of(b"key"),
            operation: ContentDigest::of(b"operation"),
            work_id: WorkId::from_str("idem-work"),
            attempt: NonZeroU32::MIN,
        })
    }

    fn placement() -> Placement {
        Placement {
            lease_epoch: NonZeroU64::MIN,
            lease_commitment: ContentDigest::of(b"lease"),
            expires_at: Timestamp::UNIX_EPOCH,
        }
    }

    fn terms() -> Result<PeerWorkTerms, Box<dyn std::error::Error>> {
        Ok(PeerWorkTerms {
            purpose: AssistantContributionKind::Review,
            brief: "Compare both notes.".into(),
            acceptance: vec!["Dates agree".into()],
            resources: vec![PeerResource {
                digest: ContentDigest::of(b"note"),
                max_bytes: NonZeroU32::new(64).ok_or("bytes")?,
            }],
            egress: PeerEgress {
                to: EgressTarget::RecipientModel,
                max_bytes: NonZeroU64::new(94).ok_or("egress")?,
            },
            max_tokens: NonZeroU64::new(4000).ok_or("tokens")?,
            max_cost_micro_usd: None,
            wall_secs: NonZeroU32::new(60).ok_or("wall")?,
            deadline: Timestamp::from_second(4_000_000_000)?,
            depth: 0,
            ancestry: Vec::new(),
        })
    }

    fn ancestor(name: &[u8], depth: u8) -> Result<PeerAncestor, Box<dyn std::error::Error>> {
        Ok(PeerAncestor {
            requester: ContentDigest::of(name),
            operation: ContentDigest::of(b"earlier"),
            depth,
            max_tokens: NonZeroU64::new(4000).ok_or("tokens")?,
            max_cost_micro_usd: None,
            wall_secs: NonZeroU32::new(60).ok_or("wall")?,
            deadline: Timestamp::from_second(4_000_000_000)?,
        })
    }

    fn output() -> AssistantContributionResult {
        AssistantContributionResult {
            findings: vec!["private finding".into()],
            limitations: Vec::new(),
            open_questions: Vec::new(),
            checks: Vec::new(),
        }
    }

    fn completed(used: WorkUse) -> Result<Receipt, Box<dyn std::error::Error>> {
        let text = serde_json::to_vec(&output())?;
        let mut receipt = Receipt::new(
            ticket()?,
            State::Completed {
                placement: placement(),
                result: ContentDigest::of(&text),
                bytes: u32::try_from(text.len())?,
                used,
            },
        )?;
        receipt.output = Some(Box::new(output()));
        Ok(receipt)
    }

    #[test]
    fn the_first_version_keeps_its_exact_fields() -> TestResult {
        let command = Command {
            ticket: ticket()?,
            operation: Action::Admit,
            terms: None,
        };
        let value = serde_json::to_value(&command)?;
        assert_eq!(
            value,
            json!({"ticket": ticket()?, "operation": {"action": "admit"}})
        );
        assert_eq!(serde_json::from_value::<Command>(value)?, command);
        assert_eq!(command.wire(), Wire::TextReview);
        assert!(command.valid());
        let status = State::Failed {
            placement: placement(),
            used: None,
        };
        let receipt = Receipt::new(ticket()?, status)?;
        let value = serde_json::to_value(&receipt)?;
        assert_eq!(
            value,
            json!({
                "ticket": ticket()?,
                "status": {"state": "failed", "placement": placement()},
                "digest": receipt.digest,
            })
        );
        assert_eq!(serde_json::from_value::<Receipt>(value)?, receipt);
        Ok(())
    }

    #[test]
    fn neither_version_accepts_the_states_of_the_other() -> TestResult {
        let review = Command {
            ticket: ticket()?,
            operation: Action::Inspect,
            terms: None,
        };
        let work = Command {
            terms: Some(Box::new(terms()?)),
            ..review.clone()
        };
        let placement = placement();
        let used = Some(WorkUse {
            tokens: None,
            wall_secs: 1,
        });
        for status in [
            State::Waiting,
            State::Declined {
                reason: DeclineReason::NoModel,
            },
            State::Running { placement },
            State::Failed { placement, used },
        ] {
            let receipt = Receipt::new(ticket()?, status)?;
            assert!(!receipt.matches(&review) && receipt.matches(&work));
        }
        for status in [
            State::Placed { placement },
            State::Failed {
                placement,
                used: None,
            },
        ] {
            let receipt = Receipt::new(ticket()?, status)?;
            assert!(receipt.matches(&review) && !receipt.matches(&work));
        }
        let mut done = completed(WorkUse {
            tokens: Some(3),
            wall_secs: 1,
        })?;
        assert!(done.matches(&work) && !done.matches(&review));
        assert!(!format!("{done:?}").contains("private finding"));
        let mut altered = done.clone();
        if let Some(output) = &mut altered.output {
            output.findings.push("another".into());
        }
        assert!(!altered.authentic() && !altered.matches(&work));
        // A ledger keeps the receipt without its text.
        done.output = None;
        assert!(done.authentic() && !done.matches(&work));
        let execute = Command {
            operation: Action::Execute { placement },
            ..work
        };
        assert!(!execute.valid());
        Ok(())
    }

    #[test]
    fn delegated_requests_only_shrink_and_never_return() -> TestResult {
        let recipient = ContentDigest::of(b"recipient");
        let mut request = terms()?;
        assert_eq!(request.refusal(&recipient), None);
        request.ancestry = vec![ancestor(b"root", 2)?, ancestor(b"middle", 1)?];
        assert_eq!(request.refusal(&recipient), None);
        assert_eq!(
            request.refusal(&ContentDigest::of(b"root")),
            Some(DeclineReason::Cycle)
        );
        let mut repeated = request.clone();
        repeated.ancestry[1].requester = repeated.ancestry[0].requester;
        assert_eq!(repeated.refusal(&recipient), Some(DeclineReason::Cycle));
        let mut deep = request.clone();
        deep.depth = 1;
        assert_eq!(deep.refusal(&recipient), Some(DeclineReason::DepthLimit));
        let mut large = request.clone();
        large.max_tokens = NonZeroU64::new(4001).ok_or("tokens")?;
        assert_eq!(large.refusal(&recipient), Some(DeclineReason::ParentBudget));
        // A limit of the parent cannot be dropped.
        request.ancestry[0].max_cost_micro_usd = Some(NonZeroU64::MIN);
        assert_eq!(
            request.refusal(&recipient),
            Some(DeclineReason::ParentBudget)
        );
        Ok(())
    }

    #[test]
    fn everything_sent_to_the_model_counts_against_the_egress_limit() -> TestResult {
        let mut request = terms()?;
        // 19 bytes of brief, 11 of criteria and 64 of artifacts.
        assert!(request.valid());
        request.egress.max_bytes = NonZeroU64::new(93).ok_or("egress")?;
        assert!(!request.valid());
        let mut request = terms()?;
        request.resources.push(request.resources[0]);
        request.egress.max_bytes = NonZeroU64::new(1000).ok_or("egress")?;
        assert!(!request.valid());
        request.resources.clear();
        assert!(!request.valid());
        Ok(())
    }

    #[test]
    fn unknown_use_is_not_zero() -> TestResult {
        let unknown = WorkUse {
            tokens: None,
            wall_secs: 2,
        };
        let zero = WorkUse {
            tokens: Some(0),
            ..unknown
        };
        assert_eq!(serde_json::to_value(unknown)?, json!({"wall_secs": 2}));
        assert_eq!(
            serde_json::to_value(zero)?,
            json!({"tokens": 0, "wall_secs": 2})
        );
        assert_ne!(completed(unknown)?.digest, completed(zero)?.digest);
        Ok(())
    }
}

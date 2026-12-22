//! Direct, attempt-bound Internal channels. Each channel has a distinct
//! negotiated route. None accepts a peer-supplied principal, tool or path.
use std::num::{NonZeroU32, NonZeroU64};

use harw_types::{ContentDigest, SessionId, WorkId};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::{
    channel::InternalChannel,
    e2ee::SEALED_CONTROL_SIGNATURE_BYTES,
    onion_rollover::{ML_DSA_87_SIGNATURE_BYTES, SignedDecision, SignedOffer},
};

pub const HEADER: &str = "x-harw-internal-attempt";
pub const MEDIA: &str = "application/vnd.harw.internal.attempt-v1";
/// Room for one fully escaped [`MESSAGE_BYTES`] text and its bindings.
pub const REQUEST_BYTES: usize = SEALED_CONTROL_SIGNATURE_BYTES + 12 * 1024;
/// A reply echoes the whole request. The reply to a repeated question can
/// carry a second fully escaped text.
pub const RESPONSE_BYTES: usize = SEALED_CONTROL_SIGNATURE_BYTES + 20 * 1024;
pub const ARTIFACT_FRAME_BYTES: usize = 90 * 1024;
pub const CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_ARTIFACT: u32 = 256 * 1024;
pub const MAX_GRANTS: usize = 16;
pub const MAX_EVENTS: usize = 16;
pub const MAX_REQUESTS: usize = 32;
/// Limits of the optional worker messages.
pub const MESSAGE_BYTES: usize = 4096;
pub const TOOL_NAME_BYTES: usize = 128;
pub const MAX_QUESTIONS: u32 = 16;
pub const MAX_QUESTION_SECONDS: u32 = 600;
/// Parent messages one attempt accepts, the same number as in the local
/// mailbox. A worker with one model round never frees a place, so waiting
/// and total messages are the same number.
pub const MAX_MESSAGES: u32 = 16;

/// Bounded text stored inline, so a request stays a plain copyable value.
/// The unused tail is always zero. The escaped JSON form is bounded too.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InlineText<const N: usize> {
    len: u16,
    bytes: [u8; N],
}

pub type WorkerText = InlineText<MESSAGE_BYTES>;
pub type WorkerTool = InlineText<TOOL_NAME_BYTES>;

/// Bytes `serde_json` writes for one character inside a string.
fn escaped(value: char) -> usize {
    match value {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        value if value < ' ' => 6,
        value => value.len_utf8(),
    }
}

impl<const N: usize> InlineText<N> {
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let len = u16::try_from(text.len()).ok()?;
        let mut bytes = [0; N];
        bytes
            .get_mut(..text.len())?
            .copy_from_slice(text.as_bytes());
        (text.chars().map(escaped).sum::<usize>() <= N.saturating_mul(2))
            .then_some(Self { len, bytes })
    }

    /// The longest leading piece that fits, and the rest of the text.
    #[must_use]
    pub fn prefix(text: &str) -> Option<(Self, &str)> {
        let (mut end, mut cost) = (0, 0_usize);
        for (start, value) in text.char_indices() {
            let next = start + value.len_utf8();
            cost += escaped(value);
            if next > N || cost > N.saturating_mul(2) {
                break;
            }
            end = next;
        }
        let (piece, rest) = text.split_at_checked(end)?;
        if piece.is_empty() {
            return None;
        }
        Some((Self::new(piece)?, rest))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..self.len())
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or_default()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Never prints the text itself.
impl<const N: usize> std::fmt::Debug for InlineText<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "InlineText({} bytes)", self.len)
    }
}

impl<const N: usize> Serialize for InlineText<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de, const N: usize> Deserialize<'de> for InlineText<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(&String::deserialize(deserializer)?)
            .ok_or_else(|| D::Error::custom("inline text exceeds its limit"))
    }
}

fn prose(text: &str) -> bool {
    !text.is_empty() && text == text.trim() && !text.contains('\0')
}

/// Text of the parent agent to its running worker. It is never human input,
/// an approval or an answer to a question.
#[must_use]
pub fn parent_message(text: &str) -> Option<WorkerText> {
    prose(text).then(|| WorkerText::new(text))?
}

/// Binds one parent message to its place. The same id with another text has
/// another commitment.
#[must_use]
pub fn message_commitment(id: NonZeroU32, text: &WorkerText) -> Option<ContentDigest> {
    let bytes = serde_json::to_vec(&("harw.internal.worker.message/v1", id, text)).ok()?;
    Some(ContentDigest::of(&bytes))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    PeerControl,
    AgentControl,
    AgentMessages,
    AgentEvents,
    AgentHandoff,
    WorkControl,
    Artifacts,
    OwnerCoordination,
}

impl Route {
    pub const ALL: [Self; 8] = [
        Self::PeerControl,
        Self::AgentControl,
        Self::AgentMessages,
        Self::AgentEvents,
        Self::AgentHandoff,
        Self::WorkControl,
        Self::Artifacts,
        Self::OwnerCoordination,
    ];

    #[must_use]
    pub const fn family(self) -> InternalChannel {
        match self {
            Self::PeerControl => InternalChannel::PeerControl,
            Self::AgentControl => InternalChannel::AgentControl,
            Self::AgentMessages => InternalChannel::AgentMessages,
            Self::AgentEvents => InternalChannel::AgentEvents,
            Self::AgentHandoff => InternalChannel::AgentHandoff,
            Self::WorkControl => InternalChannel::WorkControl,
            Self::Artifacts => InternalChannel::Artifacts,
            Self::OwnerCoordination => InternalChannel::OwnerCoordination,
        }
    }

    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::PeerControl => "/harw/agent-internal/v1/peer-control",
            Self::AgentControl => "/harw/agent-internal/v1/agent-control",
            Self::AgentMessages => "/harw/agent-internal/v1/agent-messages",
            Self::AgentEvents => "/harw/agent-internal/v1/agent-events",
            Self::AgentHandoff => "/harw/agent-internal/v1/agent-handoff",
            Self::WorkControl => "/harw/agent-internal/v1/work-control",
            Self::Artifacts => "/harw/agent-internal/v1/artifacts",
            Self::OwnerCoordination => "/harw/agent-internal/v1/owner-coordination",
        }
    }

    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|route| route.path() == path)
    }

    #[must_use]
    pub const fn response_limit(self) -> usize {
        match self {
            Self::Artifacts => ARTIFACT_FRAME_BYTES,
            _ => RESPONSE_BYTES,
        }
    }
}

/// Independently installed on both nodes, never accepted over the wire.
/// The context includes both credential digests, deployment, tenant,
/// workspace, owner epoch, work ID, attempt and revision.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub revision: NonZeroU64,
    pub context: ContentDigest,
    pub lease_commitment: ContentDigest,
    /// Independent sender-side JobStore attempt, when a separately
    /// admitted worker owns a local lease. Never copy a lease secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeAttempt>,
    pub root: SessionId,
    pub child: SessionId,
    pub parent: SessionId,
    pub work_id: WorkId,
    pub attempt: NonZeroU32,
    pub owner_epoch: NonZeroU64,
    pub valid_until_ms: NonZeroU64,
    pub grants: Vec<Permit>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeAttempt {
    pub work_id: WorkId,
    pub attempt: NonZeroU32,
    pub epoch: NonZeroU64,
    pub lease_commitment: ContentDigest,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "permit", rename_all = "snake_case", deny_unknown_fields)]
pub enum Permit {
    InspectPeer,
    InspectLineage,
    /// One natively hosted, tool-free worker. A worker manifest has only
    /// StartWorker, a lookup of that start, and WorkerResult, in this order.
    /// WorkerBody, WorkerProgress, WorkerQuestions, WorkerMessages and
    /// WorkerAddress may follow, also in this order and each at most once.
    StartWorker {
        profile: WorkerProfile,
        agent: String,
        artifact: ContentDigest,
        task: ContentDigest,
        max_tokens: NonZeroU64,
        max_seconds: NonZeroU32,
    },
    WorkerResult,
    /// The authorized question and reply choices are installed locally;
    /// peers send no free-form instruction or approval.
    AskParent {
        question: String,
        choices: Vec<String>,
    },
    ReadEvents {
        after: u64,
    },
    HandoffDigest {
        result: ContentDigest,
    },
    VerifyArtifact {
        artifact: ContentDigest,
        bytes: NonZeroU32,
    },
    ReadArtifact {
        artifact: ContentDigest,
        bytes: NonZeroU32,
    },
    /// A specific earlier grant, addressed by its one-based sequence.
    Reconcile {
        subject: NonZeroU32,
    },
    /// The worker may deliver the result text itself, up to this size. The
    /// owner uses it only if it matches the digest in the signed handoff.
    WorkerBody {
        bytes: NonZeroU32,
    },
    /// Droppable, rate-limited progress texts.
    WorkerProgress,
    /// Free questions, and approval requests if selected. An answer is only
    /// an answer and never changes the worker's rights.
    WorkerQuestions {
        seconds: NonZeroU32,
        approvals: bool,
    },
    /// The worker may look up messages of its parent agent. They change no
    /// right, lease or budget.
    WorkerMessages,
    /// The worker may look up the next signed address record of its owner.
    /// It changes no right, lease or budget.
    WorkerAddress,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerProfile {
    AgentOutbound,
    AgentPeer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerAsk {
    Question,
    Approval { tool: WorkerTool },
}

// Requests are copied by value, so the text variants cannot be boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerOperation {
    Start {
        nonce: ContentDigest,
    },
    /// Proof of continued ownership on a possibly reused connection.
    /// The signed reply includes this exact fresh challenge, while the
    /// durable observation remains the original start receipt.
    Refresh {
        nonce: ContentDigest,
        challenge: ContentDigest,
    },
    Finish {
        nonce: ContentDigest,
        outcome: ContentDigest,
        tokens: u64,
        completed: bool,
    },
    /// One contiguous piece of the result text. `outcome` and `bytes`
    /// describe the whole text and repeat in every piece.
    Deliver {
        nonce: ContentDigest,
        outcome: ContentDigest,
        bytes: NonZeroU32,
        offset: u32,
        text: WorkerText,
    },
    Progress {
        nonce: ContentDigest,
        cursor: NonZeroU64,
        text: WorkerText,
    },
    Ask {
        nonce: ContentDigest,
        id: NonZeroU32,
        seconds: NonZeroU32,
        kind: WorkerAsk,
        text: WorkerText,
    },
    /// Lookup of an earlier question. It never submits one.
    Answer {
        nonce: ContentDigest,
        id: NonZeroU32,
        ask: ContentDigest,
    },
    /// Lookup of the parent message with the id `after + 1`. It has no
    /// effect and may be repeated.
    Fetch {
        nonce: ContentDigest,
        after: u32,
    },
    /// What the worker did with one parent message. Admitted means stored
    /// with the attempt, not shown to a model.
    Acknowledge {
        nonce: ContentDigest,
        id: NonZeroU32,
        message: ContentDigest,
        stage: Stage,
    },
    /// Lookup of the signed address record that follows the lineage `after`,
    /// which the worker already holds. It has no effect and may be repeated.
    Address {
        nonce: ContentDigest,
        after: ContentDigest,
    },
}

impl WorkerOperation {
    #[must_use]
    pub const fn nonce(&self) -> ContentDigest {
        match self {
            Self::Start { nonce }
            | Self::Refresh { nonce, .. }
            | Self::Finish { nonce, .. }
            | Self::Deliver { nonce, .. }
            | Self::Progress { nonce, .. }
            | Self::Ask { nonce, .. }
            | Self::Answer { nonce, .. }
            | Self::Fetch { nonce, .. }
            | Self::Acknowledge { nonce, .. }
            | Self::Address { nonce, .. } => *nonce,
        }
    }

    /// Messages repeat under one grant and have no attempt journal row.
    #[must_use]
    pub const fn is_message(&self) -> bool {
        matches!(
            self,
            Self::Deliver { .. }
                | Self::Progress { .. }
                | Self::Ask { .. }
                | Self::Answer { .. }
                | Self::Fetch { .. }
                | Self::Acknowledge { .. }
        )
    }

    #[must_use]
    pub fn commitment(&self) -> Option<ContentDigest> {
        let bytes = serde_json::to_vec(&("harw.internal.worker.boot/v1", self)).ok()?;
        Some(ContentDigest::of(&bytes))
    }
}

impl Permit {
    #[must_use]
    pub const fn route(&self) -> Route {
        match self {
            Self::InspectPeer => Route::PeerControl,
            Self::InspectLineage | Self::StartWorker { .. } => Route::AgentControl,
            Self::AskParent { .. } | Self::WorkerQuestions { .. } | Self::WorkerMessages => {
                Route::AgentMessages
            }
            Self::ReadEvents { .. } | Self::WorkerProgress => Route::AgentEvents,
            Self::HandoffDigest { .. } | Self::WorkerResult | Self::WorkerBody { .. } => {
                Route::AgentHandoff
            }
            Self::VerifyArtifact { .. } => Route::WorkControl,
            // Only this route has room for two signatures in one reply.
            Self::ReadArtifact { .. } | Self::WorkerAddress => Route::Artifacts,
            Self::Reconcile { .. } => Route::OwnerCoordination,
        }
    }

    fn valid(&self, sequence: usize) -> bool {
        let text = |value: &str| {
            !value.is_empty()
                && value == value.trim()
                && value.len() <= 4096
                && !value.contains('\0')
        };
        match self {
            Self::StartWorker {
                agent,
                artifact,
                task,
                max_seconds,
                ..
            } => {
                text(agent)
                    && agent.len() <= 256
                    && max_seconds.get() <= 1800
                    && artifact.as_bytes() != &[0; 32]
                    && task.as_bytes() != &[0; 32]
            }
            Self::VerifyArtifact { artifact, bytes } | Self::ReadArtifact { artifact, bytes } => {
                bytes.get() <= MAX_ARTIFACT && artifact.as_bytes() != &[0; 32]
            }
            Self::AskParent { question, choices } => {
                text(question)
                    && (1..=8).contains(&choices.len())
                    && choices
                        .iter()
                        .enumerate()
                        .all(|(i, value)| text(value) && !choices[..i].contains(value))
            }
            Self::HandoffDigest { result } => result.as_bytes() != &[0; 32],
            Self::Reconcile { subject } => (subject.get() as usize) < sequence,
            Self::WorkerBody { bytes } => bytes.get() <= MAX_ARTIFACT,
            Self::WorkerQuestions { seconds, .. } => seconds.get() <= MAX_QUESTION_SECONDS,
            _ => true,
        }
    }
}

impl Policy {
    #[must_use]
    pub fn worker(&self) -> bool {
        let [
            Permit::StartWorker { .. },
            Permit::Reconcile { subject },
            Permit::WorkerResult,
            optional @ ..,
        ] = self.grants.as_slice()
        else {
            return false;
        };
        let mut last = 0;
        *subject == NonZeroU32::MIN
            && optional.iter().all(|permit| {
                let rank = match permit {
                    Permit::WorkerBody { .. } => 1,
                    Permit::WorkerProgress => 2,
                    Permit::WorkerQuestions { .. } => 3,
                    Permit::WorkerMessages => 4,
                    Permit::WorkerAddress => 5,
                    _ => 0,
                };
                let ordered = rank > last;
                last = rank;
                ordered
            })
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        self.child != self.parent && self.child != self.root
            && self.context.as_bytes() != &[0; 32] && self.lease_commitment.as_bytes() != &[0; 32]
            && self.runtime.as_ref().is_none_or(|attempt| {
                !self.worker()
                    && attempt.lease_commitment.as_bytes() != &[0; 32]
                    && attempt.lease_commitment != self.lease_commitment
            })
            && (1..=MAX_GRANTS).contains(&self.grants.len())
            && (self.worker() || !self.grants.iter().any(|grant|
                matches!(grant, Permit::StartWorker { .. } | Permit::WorkerResult
                    | Permit::WorkerBody { .. } | Permit::WorkerProgress
                    | Permit::WorkerQuestions { .. } | Permit::WorkerMessages
                    | Permit::WorkerAddress)))
            && self.grants.iter().enumerate().all(|(i, permit)| {
                permit.valid(i + 1) && !self.grants[..i].contains(permit)
                    && (!matches!(permit, Permit::AskParent { .. } | Permit::VerifyArtifact { .. }
                        | Permit::HandoffDigest { .. } | Permit::ReadArtifact { .. })
                        || self.grants[..i].iter().all(|p| p.route() != permit.route()))
                    && !matches!(permit, Permit::Reconcile { subject }
                        if self.grants.get(subject.get() as usize - 1).is_none_or(|p|
                            matches!(p, Permit::Reconcile { .. } | Permit::ReadEvents { .. } | Permit::ReadArtifact { .. })))
            })
    }

    #[must_use]
    pub fn bind(&self, authenticated_context: ContentDigest) -> Option<ContentDigest> {
        if !self.valid() || self.context != authenticated_context {
            return None;
        }
        let bytes =
            serde_json::to_vec(&("harw.internal.runtime/v1", authenticated_context, self)).ok()?;
        Some(ContentDigest::of(&bytes))
    }

    #[must_use]
    pub fn request(&self, scope: ContentDigest, index: usize, offset: u32) -> Option<Request> {
        let sequence = NonZeroU32::new(index.checked_add(1)?.try_into().ok()?)?;
        let permit = self.grants.get(index)?;
        let route = permit.route();
        match permit {
            Permit::ReadArtifact { bytes, .. }
                if offset >= bytes.get() || !(offset as usize).is_multiple_of(CHUNK_BYTES) =>
            {
                return None;
            }
            Permit::ReadArtifact { .. } => {}
            _ if offset != 0 => return None,
            _ => {}
        }
        let material = serde_json::to_vec(&(
            "harw.internal.attempt.operation/v1",
            scope,
            sequence,
            permit,
        ))
        .ok()?;
        Some(Request {
            scope,
            sequence,
            route,
            offset,
            operation: ContentDigest::of(&material),
            valid_until_ms: self.valid_until_ms,
            worker: None,
        })
    }

    /// The admitted request for one worker operation, or `None` if this
    /// policy has no matching grant.
    #[must_use]
    pub fn worker_request(&self, scope: ContentDigest, op: WorkerOperation) -> Option<Request> {
        let index = self.grants.iter().position(|permit| {
            matches!(
                (permit, &op),
                (Permit::StartWorker { .. }, WorkerOperation::Start { .. })
                    | (Permit::Reconcile { .. }, WorkerOperation::Refresh { .. })
                    | (Permit::WorkerResult, WorkerOperation::Finish { .. })
                    | (Permit::WorkerBody { .. }, WorkerOperation::Deliver { .. })
                    | (Permit::WorkerProgress, WorkerOperation::Progress { .. })
                    | (
                        Permit::WorkerQuestions { .. },
                        WorkerOperation::Ask { .. } | WorkerOperation::Answer { .. }
                    )
                    | (
                        Permit::WorkerMessages,
                        WorkerOperation::Fetch { .. } | WorkerOperation::Acknowledge { .. }
                    )
                    | (Permit::WorkerAddress, WorkerOperation::Address { .. })
            )
        })?;
        let mut request = self.request(scope, index, 0)?;
        request.worker = Some(op);
        self.admits(scope, &request).then_some(request)
    }

    #[must_use]
    pub fn admits(&self, scope: ContentDigest, request: &Request) -> bool {
        let index = request.sequence.get() as usize - 1;
        if self.request(scope, index, request.offset)
            != Some(Request {
                worker: None,
                ..*request
            })
        {
            return false;
        }
        let set = |digest: &ContentDigest| digest.as_bytes() != &[0; 32];
        match (self.grants.get(index), request.worker) {
            (_, None) => true, // Local journal / lookup key.
            (Some(Permit::StartWorker { .. }), Some(WorkerOperation::Start { nonce })) => {
                nonce.as_bytes() != &[0; 32]
            }
            (
                Some(Permit::Reconcile { subject }),
                Some(WorkerOperation::Refresh { nonce, challenge }),
            ) => {
                self.worker()
                    && *subject == NonZeroU32::MIN
                    && nonce.as_bytes() != &[0; 32]
                    && challenge.as_bytes() != &[0; 32]
                    && nonce != challenge
            }
            (
                Some(Permit::WorkerResult),
                Some(WorkerOperation::Finish {
                    nonce,
                    outcome,
                    tokens,
                    ..
                }),
            ) => {
                nonce.as_bytes() != &[0; 32]
                    && outcome.as_bytes() != &[0; 32]
                    && tokens != 0
                    && matches!(self.grants.first(), Some(Permit::StartWorker { max_tokens, .. }) if tokens <= max_tokens.get())
            }
            (
                Some(Permit::WorkerBody { bytes: max }),
                Some(WorkerOperation::Deliver {
                    nonce,
                    outcome,
                    bytes,
                    offset,
                    text,
                }),
            ) => {
                self.worker()
                    && set(&nonce)
                    && set(&outcome)
                    && bytes <= *max
                    && !text.is_empty()
                    && u32::try_from(text.len())
                        .ok()
                        .and_then(|len| offset.checked_add(len))
                        .is_some_and(|end| end <= bytes.get())
            }
            (Some(Permit::WorkerProgress), Some(WorkerOperation::Progress { nonce, text, .. })) => {
                self.worker() && set(&nonce) && prose(text.as_str())
            }
            (
                Some(Permit::WorkerQuestions {
                    seconds: max,
                    approvals,
                }),
                Some(WorkerOperation::Ask {
                    nonce,
                    id,
                    seconds,
                    kind,
                    text,
                }),
            ) => {
                self.worker()
                    && set(&nonce)
                    && id.get() <= MAX_QUESTIONS
                    && seconds <= *max
                    && prose(text.as_str())
                    && match kind {
                        WorkerAsk::Question => true,
                        WorkerAsk::Approval { tool } => {
                            *approvals
                                && prose(tool.as_str())
                                && !tool.as_str().contains(char::is_control)
                        }
                    }
            }
            (
                Some(Permit::WorkerQuestions { .. }),
                Some(WorkerOperation::Answer { nonce, id, ask }),
            ) => self.worker() && set(&nonce) && id.get() <= MAX_QUESTIONS && set(&ask),
            (Some(Permit::WorkerMessages), Some(WorkerOperation::Fetch { nonce, after })) => {
                self.worker() && set(&nonce) && after <= MAX_MESSAGES
            }
            (
                Some(Permit::WorkerMessages),
                Some(WorkerOperation::Acknowledge {
                    nonce,
                    id,
                    message,
                    stage,
                }),
            ) => {
                self.worker()
                    && set(&nonce)
                    && id.get() <= MAX_MESSAGES
                    && set(&message)
                    && matches!(stage, Stage::Admitted | Stage::Delivered | Stage::Consumed)
            }
            (Some(Permit::WorkerAddress), Some(WorkerOperation::Address { nonce, after })) => {
                self.worker() && set(&nonce) && set(&after)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub scope: ContentDigest,
    pub operation: ContentDigest,
    pub sequence: NonZeroU32,
    pub valid_until_ms: NonZeroU64,
    pub route: Route,
    pub offset: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerOperation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Queued,
    Admitted,
    Delivered,
    Consumed,
    Declined,
    Uncertain,
    Expired,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub operation: ContentDigest,
    pub stage: Stage,
    pub evidence: Option<ContentDigest>,
    pub work: Option<WorkProof>,
    pub choice: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkProof {
    pub id: WorkId,
    pub attempt: NonZeroU32,
    pub lease_epoch: NonZeroU64,
    pub lease_commitment: ContentDigest,
    pub verified_bytes: NonZeroU32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub cursor: u64,
    pub operation: ContentDigest,
    pub stage: Stage,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResultBody {
    Receipt {
        observation: Observation,
    },
    Events {
        through: u64,
        events: Vec<Event>,
    },
    Gap {
        first_retained: u64,
        through: u64,
    },
    Chunk {
        artifact: ContentDigest,
        bytes: NonZeroU32,
        base64: String,
    },
    /// Contiguous body bytes stored, or the newest progress cursor accepted.
    /// Zero means nothing is stored. For a message lookup it repeats `after`,
    /// so no further parent message waits.
    Cursor {
        through: u64,
    },
    /// State of one question or approval request, bound to its full
    /// commitment.
    Question {
        ask: ContentDigest,
        stage: Stage,
        reply: Option<String>,
    },
    /// One parent message and its state, bound to its commitment. Only a
    /// lookup returns the text.
    Message {
        id: NonZeroU32,
        message: ContentDigest,
        stage: Stage,
        text: Option<String>,
    },
    /// Exactly one signed step of the owner's address chain. The worker
    /// verifies it with its own pinned authority. It is no grant.
    Address {
        offer: Box<SignedOffer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<Box<SignedDecision>>,
    },
    Unknown,
}

/// Shows only the byte count of an answer or a message, never its text. An
/// address record shows its generation, never a locator, node or signature.
impl std::fmt::Debug for ResultBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Receipt { observation } => f
                .debug_struct("Receipt")
                .field("observation", observation)
                .finish(),
            Self::Events { through, events } => f
                .debug_struct("Events")
                .field("through", through)
                .field("events", events)
                .finish(),
            Self::Gap {
                first_retained,
                through,
            } => f
                .debug_struct("Gap")
                .field("first_retained", first_retained)
                .field("through", through)
                .finish(),
            Self::Chunk {
                artifact,
                bytes,
                base64,
            } => f
                .debug_struct("Chunk")
                .field("artifact", artifact)
                .field("bytes", bytes)
                .field("base64", base64)
                .finish(),
            Self::Cursor { through } => f.debug_struct("Cursor").field("through", through).finish(),
            Self::Question { ask, stage, reply } => f
                .debug_struct("Question")
                .field("ask", ask)
                .field("stage", stage)
                .field("reply_bytes", &reply.as_ref().map(String::len))
                .finish(),
            Self::Message {
                id,
                message,
                stage,
                text,
            } => f
                .debug_struct("Message")
                .field("id", id)
                .field("message", message)
                .field("stage", stage)
                .field("text_bytes", &text.as_ref().map(String::len))
                .finish(),
            Self::Address { offer, decision } => f
                .debug_struct("Address")
                .field("generation", &offer.offer.candidate.generation)
                .field("decided", &decision.is_some())
                .finish(),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub request: Request,
    pub body: ResultBody,
}

impl Reply {
    #[must_use]
    pub fn matches(&self, request: &Request) -> bool {
        if &self.request != request {
            return false;
        }
        match (&self.body, request.route) {
            (ResultBody::Events { events, through }, Route::AgentEvents) => {
                events.len() <= MAX_EVENTS
                    && events.last().is_none_or(|e| e.cursor <= *through)
                    && events
                        .windows(2)
                        .all(|pair| pair[0].cursor.checked_add(1) == Some(pair[1].cursor))
            }
            (
                ResultBody::Gap {
                    first_retained,
                    through,
                },
                Route::AgentEvents,
            ) => *first_retained > 0 && *first_retained <= through.saturating_add(1),
            (ResultBody::Chunk { bytes, base64, .. }, Route::Artifacts) => {
                bytes.get() <= MAX_ARTIFACT
                    && request.offset < bytes.get()
                    && !base64.is_empty()
                    && base64.len() <= CHUNK_BYTES.div_ceil(3) * 4
            }
            (ResultBody::Cursor { through }, Route::AgentHandoff) => {
                matches!(request.worker, Some(WorkerOperation::Deliver { bytes, .. })
                    if *through <= u64::from(bytes.get()))
            }
            (ResultBody::Cursor { through }, Route::AgentEvents) => {
                matches!(request.worker, Some(WorkerOperation::Progress { cursor, .. })
                    if *through <= cursor.get())
            }
            (ResultBody::Cursor { through }, Route::AgentMessages) => {
                matches!(request.worker, Some(WorkerOperation::Fetch { after, .. })
                    if *through == u64::from(after))
            }
            (
                ResultBody::Message {
                    id,
                    message,
                    stage,
                    text,
                },
                Route::AgentMessages,
            ) => match request.worker {
                Some(WorkerOperation::Fetch { after, .. }) => {
                    after.checked_add(1) == Some(id.get())
                        && matches!(
                            stage,
                            Stage::Queued | Stage::Admitted | Stage::Delivered | Stage::Consumed
                        )
                        && text
                            .as_deref()
                            .and_then(parent_message)
                            .and_then(|text| message_commitment(*id, &text))
                            == Some(*message)
                }
                Some(WorkerOperation::Acknowledge {
                    id: own,
                    message: bound,
                    ..
                }) => {
                    own == *id
                        && bound == *message
                        && text.is_none()
                        && matches!(stage, Stage::Admitted | Stage::Delivered | Stage::Consumed)
                }
                _ => false,
            },
            (ResultBody::Question { ask, stage, reply }, Route::AgentMessages) => {
                let expected = match request.worker {
                    Some(op @ WorkerOperation::Ask { .. }) => op.commitment(),
                    Some(WorkerOperation::Answer { ask, .. }) => Some(ask),
                    _ => None,
                };
                expected == Some(*ask)
                    && match stage {
                        Stage::Consumed | Stage::Declined => reply
                            .as_deref()
                            .is_none_or(|text| WorkerText::new(text).is_some()),
                        Stage::Delivered | Stage::Expired => reply.is_none(),
                        _ => false,
                    }
            }
            (ResultBody::Address { offer, decision }, Route::Artifacts) => {
                matches!(request.worker, Some(WorkerOperation::Address { after, .. })
                    if address_step(offer, decision.as_deref(), after))
            }
            (ResultBody::Unknown, Route::OwnerCoordination) => true,
            // The owner's signed statement that no newer record exists.
            (ResultBody::Unknown, Route::Artifacts) => {
                matches!(request.worker, Some(WorkerOperation::Address { .. }))
            }
            (ResultBody::Receipt { observation }, Route::OwnerCoordination) => {
                observation.stage != Stage::Queued
            }
            (
                ResultBody::Receipt { observation },
                Route::PeerControl
                | Route::AgentControl
                | Route::AgentMessages
                | Route::AgentHandoff
                | Route::WorkControl,
            ) => observation.operation == request.operation && observation.stage != Stage::Queued,
            _ => false,
        }
    }
}

/// Whether this is one well-formed step after the lineage `after`. The
/// signatures are verified later, with the worker's own pinned authority.
fn address_step(
    offer: &SignedOffer,
    decision: Option<&SignedDecision>,
    after: ContentDigest,
) -> bool {
    let Ok(commitment) = offer.offer.commitment() else {
        return false;
    };
    offer.offer.prior_lineage == *after.as_bytes()
        && offer.signature.len() == ML_DSA_87_SIGNATURE_BYTES
        && decision.is_none_or(|signed| {
            signed.signature.len() == ML_DSA_87_SIGNATURE_BYTES
                && signed.decision.offer_digest == commitment
                && signed.decision.rotation_id == offer.offer.rotation_id
                && signed.decision.candidate_generation == offer.offer.candidate.generation
        })
}

/// Bounded wire envelope. Successful parsing alone does not establish
/// authenticity. Endpoints also verify the proof on the current channel.
pub struct Signed<T> {
    pub payload: T,
    pub signature: Box<[u8; SEALED_CONTROL_SIGNATURE_BYTES]>,
}

impl<T: Serialize + serde::de::DeserializeOwned> Signed<T> {
    #[must_use]
    pub fn encode(&self, limit: usize) -> Option<Vec<u8>> {
        let mut bytes = self.signature.to_vec();
        serde_json::to_writer(&mut bytes, &self.payload).ok()?;
        (bytes.len() <= limit).then_some(bytes)
    }

    #[must_use]
    pub fn decode(bytes: &[u8], limit: usize) -> Option<Self> {
        if bytes.len() > limit {
            return None;
        }
        let (proof, body) = bytes.split_at_checked(SEALED_CONTROL_SIGNATURE_BYTES)?;
        let payload = serde_json::from_slice::<T>(body).ok()?;
        if serde_json::to_vec(&payload).ok()?.as_slice() != body {
            return None;
        }
        Some(Self {
            payload,
            signature: Box::new(proof.try_into().ok()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn policy() -> Policy {
        Policy {
            revision: NonZeroU64::MIN,
            context: ContentDigest::of(b"authenticated enrollment"),
            lease_commitment: ContentDigest::of(b"exact lease"),
            runtime: None,
            root: SessionId::from_str("parent"),
            child: SessionId::from_str("child"),
            parent: SessionId::from_str("parent"),
            work_id: WorkId::from_str("work"),
            attempt: NonZeroU32::MIN,
            owner_epoch: NonZeroU64::MIN,
            valid_until_ms: NonZeroU64::MAX,
            grants: vec![
                Permit::InspectPeer,
                Permit::InspectLineage,
                Permit::AskParent {
                    question: "ready?".into(),
                    choices: vec!["yes".into(), "no".into()],
                },
                Permit::ReadEvents { after: 0 },
                Permit::HandoffDigest {
                    result: ContentDigest::of(b"summary"),
                },
                Permit::VerifyArtifact {
                    artifact: ContentDigest::of(b"a"),
                    bytes: NonZeroU32::MIN,
                },
                Permit::ReadArtifact {
                    artifact: ContentDigest::of(b"a"),
                    bytes: NonZeroU32::MIN,
                },
                Permit::Reconcile {
                    subject: NonZeroU32::MIN,
                },
            ],
        }
    }

    #[test]
    fn both_independent_leases_bind_the_same_operation() -> TestResult {
        let mut grants = policy();
        let baseline = grants.bind(grants.context).ok_or("baseline")?;
        let runtime = RuntimeAttempt {
            work_id: WorkId::from_str("separate-job"),
            attempt: NonZeroU32::MIN,
            epoch: NonZeroU64::MIN,
            lease_commitment: ContentDigest::of(b"separate runtime"),
        };
        grants.runtime = Some(runtime.clone());
        let scope = grants.bind(grants.context).ok_or("two leases")?;
        let op = grants.request(scope, 0, 0).ok_or("approved operation")?;
        assert_ne!(scope, baseline);
        assert!(grants.admits(scope, &op));
        grants.runtime = Some(RuntimeAttempt {
            epoch: NonZeroU64::new(2).ok_or("next epoch")?,
            ..runtime.clone()
        });
        let rotated = grants.bind(grants.context).ok_or("replacement")?;
        assert_ne!(scope, rotated);
        assert!(!grants.admits(rotated, &op));
        grants.runtime = Some(RuntimeAttempt {
            lease_commitment: grants.lease_commitment,
            ..runtime
        });
        assert!(grants.bind(grants.context).is_none());
        Ok(())
    }

    #[test]
    fn one_enrollment_is_not_a_blanket_channel_grant() -> TestResult {
        let policy = policy();
        let scope = policy.bind(policy.context).ok_or("scope")?;
        assert!(
            policy
                .bind(ContentDigest::of(b"different tenant"))
                .is_none()
        );
        for (i, route) in Route::ALL.into_iter().enumerate() {
            assert_eq!(Route::from_path(route.path()), Some(route));
            let original = policy.request(scope, i, 0).ok_or("command")?;
            assert_eq!(original.route, route);
            assert!(policy.admits(scope, &original));
            assert!(!policy.admits(
                scope,
                &Request {
                    route: Route::ALL[(i + 1) % Route::ALL.len()],
                    ..original
                }
            ));
            assert!(!policy.admits(
                scope,
                &Request {
                    offset: 1,
                    ..original
                }
            ));
            assert!(!policy.admits(
                scope,
                &Request {
                    valid_until_ms: NonZeroU64::MIN,
                    ..original
                }
            ));
        }
        let mut changed = policy.clone();
        changed.lease_commitment = ContentDigest::of(b"new lease");
        assert_ne!(changed.bind(policy.context), Some(scope));
        changed = policy.clone();
        changed.owner_epoch = NonZeroU64::MAX;
        assert_ne!(changed.bind(policy.context), Some(scope));
        changed = policy.clone();
        changed.grants[2] = Permit::AskParent {
            question: "other?".into(),
            choices: vec!["no".into()],
        };
        assert_ne!(changed.bind(policy.context), Some(scope));
        changed.child = changed.parent.clone();
        assert!(!changed.valid());
        Ok(())
    }

    #[test]
    fn native_boot_is_exact_per_attempt_and_handoff_cannot_extend_the_budget() -> TestResult {
        let mut set = policy();
        set.grants = vec![
            Permit::StartWorker {
                profile: WorkerProfile::AgentPeer,
                agent: "worker@1".into(),
                artifact: ContentDigest::of(b"worker"),
                task: ContentDigest::of(b"task"),
                max_tokens: NonZeroU64::MIN,
                max_seconds: NonZeroU32::MIN,
            },
            Permit::Reconcile {
                subject: NonZeroU32::MIN,
            },
            Permit::WorkerResult,
        ];
        let scope = set.bind(set.context).ok_or("bind")?;
        let start = set.request(scope, 0, 0).ok_or("start")?;
        let handoff = set.request(scope, 2, 0).ok_or("handoff")?;
        let nonce = ContentDigest::of(b"one process");
        let op = WorkerOperation::Start { nonce };
        let lookup = set.request(scope, 1, 0).ok_or("lookup")?;
        let refresh = |challenge| Some(WorkerOperation::Refresh { nonce, challenge });
        let fresh = refresh(ContentDigest::of(b"fresh challenge"));
        assert!(set.admits(
            scope,
            &Request {
                worker: fresh,
                ..lookup
            }
        ));
        assert!(!set.admits(
            scope,
            &Request {
                worker: refresh(nonce),
                ..lookup
            }
        ));
        assert!(!set.admits(
            scope,
            &Request {
                worker: fresh,
                ..start
            }
        ));
        assert!(set.admits(
            scope,
            &Request {
                worker: Some(op),
                ..start
            }
        ));
        assert!(!set.admits(
            scope,
            &Request {
                worker: Some(op),
                ..handoff
            }
        ));
        let finish = |tokens| WorkerOperation::Finish {
            nonce,
            outcome: ContentDigest::of(b"result"),
            tokens,
            completed: true,
        };
        assert!(!set.admits(
            scope,
            &Request {
                worker: Some(finish(0)),
                ..handoff
            }
        ));
        assert!(set.admits(
            scope,
            &Request {
                worker: Some(finish(1)),
                ..handoff
            }
        ));
        assert!(!set.admits(
            scope,
            &Request {
                worker: Some(finish(2)),
                ..handoff
            }
        ));
        assert_ne!(finish(0).commitment(), finish(1).commitment());
        let mut changed = set.clone();
        changed.attempt = NonZeroU32::new(2).ok_or("attempt")?;
        assert_ne!(changed.bind(set.context), Some(scope));
        changed = set.clone();
        changed.grants.push(Permit::InspectLineage);
        assert!(!changed.valid());
        set.grants.swap(0, 1);
        assert!(!set.valid());
        Ok(())
    }

    #[test]
    fn direct_policy_rejects_approval_fields_oversized_text_and_recursive_recovery() -> TestResult {
        let mut set = policy();
        set.grants[2] = Permit::AskParent {
            question: "x".repeat(4096),
            choices: vec!["yes".into()],
        };
        assert!(set.valid());
        set.grants[2] = Permit::AskParent {
            question: "x".repeat(4097),
            choices: vec!["yes".into()],
        };
        assert!(!set.valid());
        let mut set = policy();
        set.grants.push(Permit::Reconcile {
            subject: NonZeroU32::new(8).ok_or("index")?,
        });
        assert!(!set.valid());
        assert!(
            serde_json::from_str::<Permit>(
                r#"{"permit":"ask_parent","question":"hello?","choices":["yes"],"approve":true}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<Permit>(r#"{"permit":"run_tool","tool":"shell"}"#).is_err());
        Ok(())
    }

    #[test]
    fn signed_frames_are_canonical_bounded_and_correlated() -> TestResult {
        let set = policy();
        let scope = set.bind(set.context).ok_or("binding")?;
        let command = set.request(scope, 0, 0).ok_or("command")?;
        let frame = Signed {
            payload: command,
            signature: Box::new([1; SEALED_CONTROL_SIGNATURE_BYTES]),
        };
        let mut bytes = frame.encode(REQUEST_BYTES).ok_or("frame")?;
        assert!(frame.encode(bytes.len() - 1).is_none());
        assert_eq!(
            Signed::<Request>::decode(&bytes, REQUEST_BYTES)
                .ok_or("decoded")?
                .payload,
            command
        );
        bytes.push(b' ');
        assert!(Signed::<Request>::decode(&bytes, REQUEST_BYTES).is_none());
        assert!(Signed::<Request>::decode(&bytes[..22], REQUEST_BYTES).is_none());
        assert!(
            !Reply {
                request: command,
                body: ResultBody::Unknown
            }
            .matches(&command)
        );
        let query = set.request(scope, 7, 0).ok_or("lookup")?;
        assert!(
            Reply {
                request: query,
                body: ResultBody::Unknown
            }
            .matches(&query)
        );
        Ok(())
    }

    fn worker_policy() -> Policy {
        let mut set = policy();
        set.grants = vec![
            Permit::StartWorker {
                profile: WorkerProfile::AgentPeer,
                agent: "worker@1".into(),
                artifact: ContentDigest::of(b"worker"),
                task: ContentDigest::of(b"task"),
                max_tokens: NonZeroU64::MIN,
                max_seconds: NonZeroU32::MIN,
            },
            Permit::Reconcile {
                subject: NonZeroU32::MIN,
            },
            Permit::WorkerResult,
            Permit::WorkerBody {
                bytes: NonZeroU32::MAX,
            },
            Permit::WorkerProgress,
            Permit::WorkerQuestions {
                seconds: NonZeroU32::MIN,
                approvals: false,
            },
        ];
        if let Some(Permit::WorkerBody { bytes }) = set.grants.get_mut(3)
            && let Some(limit) = NonZeroU32::new(MAX_ARTIFACT)
        {
            *bytes = limit;
        }
        set
    }

    fn deliver(text: &str) -> Option<WorkerOperation> {
        Some(WorkerOperation::Deliver {
            nonce: ContentDigest::of(b"boot"),
            outcome: ContentDigest::of(text.as_bytes()),
            bytes: NonZeroU32::new(text.len().try_into().ok()?)?,
            offset: 0,
            text: WorkerText::new(text)?,
        })
    }

    fn ask(kind: WorkerAsk, text: &str) -> Option<WorkerOperation> {
        Some(WorkerOperation::Ask {
            nonce: ContentDigest::of(b"boot"),
            id: NonZeroU32::MIN,
            seconds: NonZeroU32::MIN,
            kind,
            text: WorkerText::new(text)?,
        })
    }

    #[test]
    fn worker_messages_need_their_own_ordered_grant() -> TestResult {
        let full = worker_policy();
        assert!(full.worker() && full.valid());
        let question = ask(WorkerAsk::Question, "Which table?").ok_or("ask")?;
        let messages = [
            deliver("result").ok_or("deliver")?,
            WorkerOperation::Progress {
                nonce: ContentDigest::of(b"boot"),
                cursor: NonZeroU64::MIN,
                text: WorkerText::new("half done").ok_or("progress")?,
            },
            question,
            WorkerOperation::Answer {
                nonce: ContentDigest::of(b"boot"),
                id: NonZeroU32::MIN,
                ask: question.commitment().ok_or("commitment")?,
            },
        ];
        let scope = full.bind(full.context).ok_or("scope")?;
        for op in messages {
            assert!(op.is_message());
            assert!(full.worker_request(scope, op).is_some());
        }
        // Each optional grant stands alone. Without it nothing is admitted.
        for index in 3..6 {
            let mut one = full.clone();
            one.grants = full.grants[..3].to_vec();
            one.grants.push(full.grants[index].clone());
            assert!(one.valid());
        }
        let mut plain = full.clone();
        plain.grants.truncate(3);
        let old = plain.bind(plain.context).ok_or("plain scope")?;
        assert_ne!(old, scope);
        assert!(
            messages
                .into_iter()
                .all(|op| plain.worker_request(old, op).is_none())
        );
        let mut swapped = full.clone();
        swapped.grants.swap(3, 4);
        assert!(!swapped.valid());
        let mut twice = full.clone();
        twice.grants.push(Permit::WorkerQuestions {
            seconds: NonZeroU32::MIN,
            approvals: true,
        });
        assert!(!twice.valid());
        for grant in &full.grants[3..] {
            let mut ordinary = policy();
            ordinary.grants.push(grant.clone());
            assert!(!ordinary.valid());
        }
        Ok(())
    }

    #[test]
    fn approval_requests_and_question_bounds_follow_the_grant() -> TestResult {
        let mut set = worker_policy();
        let scope = set.bind(set.context).ok_or("scope")?;
        let kind = WorkerAsk::Approval {
            tool: WorkerTool::new("fs.write").ok_or("tool")?,
        };
        let approval = ask(kind, "write one file").ok_or("approval")?;
        assert!(set.worker_request(scope, approval).is_none());
        for text in ["", " padded", "a\0b"] {
            let op = ask(WorkerAsk::Question, text).ok_or("text")?;
            assert!(set.worker_request(scope, op).is_none());
        }
        let mut late = ask(WorkerAsk::Question, "ready?").ok_or("question")?;
        if let WorkerOperation::Ask { id, .. } = &mut late {
            *id = NonZeroU32::new(MAX_QUESTIONS + 1).ok_or("id")?;
        }
        assert!(set.worker_request(scope, late).is_none());
        set.grants[5] = Permit::WorkerQuestions {
            seconds: NonZeroU32::MIN,
            approvals: true,
        };
        let scope = set.bind(set.context).ok_or("approval scope")?;
        assert!(set.worker_request(scope, approval).is_some());
        let multiline = ask(
            WorkerAsk::Approval {
                tool: WorkerTool::new("fs\nwrite").ok_or("tool")?,
            },
            "write one file",
        )
        .ok_or("control character")?;
        assert!(set.worker_request(scope, multiline).is_none());
        set.grants[5] = Permit::WorkerQuestions {
            seconds: NonZeroU32::new(MAX_QUESTION_SECONDS + 1).ok_or("seconds")?,
            approvals: true,
        };
        assert!(!set.valid());
        Ok(())
    }

    #[test]
    fn inline_text_is_bounded_round_trips_and_is_never_printed() -> TestResult {
        let source = "\u{1}\u{1f}\"\\\n\u{8}\u{c}\u{e4}\u{20ac}\u{1f980}plain".repeat(900);
        let (mut rest, mut joined) = (source.as_str(), String::new());
        while !rest.is_empty() {
            let (piece, tail) = WorkerText::prefix(rest).ok_or("piece")?;
            let encoded = serde_json::to_string(&piece)?;
            assert!(encoded.len() <= 2 * MESSAGE_BYTES + 2);
            assert!(serde_json::from_str::<WorkerText>(&encoded)? == piece);
            joined.push_str(piece.as_str());
            rest = tail;
        }
        assert!(joined == source);
        assert!(WorkerText::prefix("").is_none());
        assert!(WorkerText::new(&"x".repeat(MESSAGE_BYTES)).is_some());
        assert!(WorkerText::new(&"x".repeat(MESSAGE_BYTES + 1)).is_none());
        assert!(WorkerText::new(&"\u{1}".repeat(MESSAGE_BYTES)).is_none());
        let oversized = serde_json::to_string(&"x".repeat(MESSAGE_BYTES + 1))?;
        assert!(serde_json::from_str::<WorkerText>(&oversized).is_err());
        let private = ask(WorkerAsk::Question, "private wording").ok_or("question")?;
        assert!(!format!("{private:?}").contains("private wording"));
        let answer = ResultBody::Question {
            ask: ContentDigest::of(b"ask"),
            stage: Stage::Consumed,
            reply: Some("private answer".into()),
        };
        let shown = format!("{answer:?}");
        assert!(!shown.contains("private answer") && shown.contains("Some(14)"));
        Ok(())
    }

    #[test]
    fn worst_case_messages_and_their_replies_fit_the_frames() -> TestResult {
        let mut set = worker_policy();
        set.grants[5] = Permit::WorkerQuestions {
            seconds: NonZeroU32::MIN,
            approvals: true,
        };
        let scope = set.bind(set.context).ok_or("scope")?;
        let quotes = "\"".repeat(MESSAGE_BYTES);
        let kind = WorkerAsk::Approval {
            tool: WorkerTool::new(&"\"".repeat(TOOL_NAME_BYTES)).ok_or("tool")?,
        };
        let piece = deliver(&"\"\n".repeat(MESSAGE_BYTES / 2)).ok_or("deliver")?;
        let question = ask(kind, &quotes).ok_or("question")?;
        let bodies = [
            (
                piece,
                ResultBody::Cursor {
                    through: MESSAGE_BYTES as u64,
                },
            ),
            (
                question,
                ResultBody::Question {
                    ask: question.commitment().ok_or("commitment")?,
                    stage: Stage::Declined,
                    reply: Some(quotes.clone()),
                },
            ),
        ];
        for (op, body) in bodies {
            let request = set.worker_request(scope, op).ok_or("request")?;
            let signature = Box::new([1; SEALED_CONTROL_SIGNATURE_BYTES]);
            let frame = Signed {
                payload: request,
                signature: signature.clone(),
            }
            .encode(REQUEST_BYTES)
            .ok_or("request frame")?;
            let decoded = Signed::<Request>::decode(&frame, REQUEST_BYTES).ok_or("decode")?;
            assert!(decoded.payload == request);
            let reply = Reply { request, body };
            assert!(reply.matches(&request));
            let frame = Signed {
                payload: reply,
                signature,
            }
            .encode(RESPONSE_BYTES)
            .ok_or("reply frame")?;
            assert!(Signed::<Reply>::decode(&frame, RESPONSE_BYTES).is_some());
        }
        Ok(())
    }

    #[test]
    fn message_replies_are_bound_to_the_exact_request() -> TestResult {
        let set = worker_policy();
        let scope = set.bind(set.context).ok_or("scope")?;
        let matches = |request: Request, body| Reply { request, body }.matches(&request);
        let piece = deliver("result").ok_or("deliver")?;
        let piece = set.worker_request(scope, piece).ok_or("piece")?;
        assert!(matches(piece, ResultBody::Cursor { through: 6 }));
        assert!(!matches(piece, ResultBody::Cursor { through: 7 }));
        let op = ask(WorkerAsk::Question, "ready?").ok_or("ask")?;
        let request = set.worker_request(scope, op).ok_or("question")?;
        assert!(!matches(request, ResultBody::Cursor { through: 0 }));
        let state = |ask, stage, reply: Option<&str>| ResultBody::Question {
            ask,
            stage,
            reply: reply.map(str::to_owned),
        };
        let own = op.commitment().ok_or("commitment")?;
        assert!(matches(request, state(own, Stage::Delivered, None)));
        assert!(matches(request, state(own, Stage::Consumed, Some("yes"))));
        assert!(!matches(request, state(own, Stage::Delivered, Some("yes"))));
        assert!(!matches(request, state(own, Stage::Admitted, None)));
        assert!(!matches(
            request,
            state(own, Stage::Consumed, Some(&"x".repeat(MESSAGE_BYTES + 1)))
        ));
        assert!(!matches(
            request,
            state(ContentDigest::of(b"other"), Stage::Delivered, None)
        ));
        Ok(())
    }

    /// The three required grants and the lookup of parent messages.
    fn message_policy() -> Policy {
        let mut set = worker_policy();
        set.grants.truncate(3);
        set.grants.push(Permit::WorkerMessages);
        set
    }

    fn fetch(after: u32) -> WorkerOperation {
        WorkerOperation::Fetch {
            nonce: ContentDigest::of(b"boot"),
            after,
        }
    }

    fn acknowledge(id: u32, message: ContentDigest, stage: Stage) -> Option<WorkerOperation> {
        Some(WorkerOperation::Acknowledge {
            nonce: ContentDigest::of(b"boot"),
            id: NonZeroU32::new(id)?,
            message,
            stage,
        })
    }

    #[test]
    fn parent_messages_need_the_last_ordered_grant() -> TestResult {
        let digest = ContentDigest::of(b"message");
        let messages = [
            fetch(0),
            acknowledge(1, digest, Stage::Admitted).ok_or("acknowledge")?,
        ];
        let alone = message_policy();
        let mut last = worker_policy();
        last.grants.push(Permit::WorkerMessages);
        for set in [&alone, &last] {
            assert!(set.worker() && set.valid());
            let scope = set.bind(set.context).ok_or("scope")?;
            for op in messages {
                assert!(op.is_message());
                let request = set.worker_request(scope, op).ok_or("request")?;
                assert_eq!(request.route, Route::AgentMessages);
            }
        }
        let mut twice = last.clone();
        twice.grants.push(Permit::WorkerMessages);
        assert!(!twice.valid());
        let mut early = last.clone();
        early.grants.swap(5, 6);
        assert!(!early.valid());
        let mut ordinary = policy();
        ordinary.grants.push(Permit::WorkerMessages);
        assert!(!ordinary.valid());

        // Nothing changes for a policy without the grant.
        let without = worker_policy();
        let scope = without.bind(without.context).ok_or("scope without")?;
        assert_ne!(last.bind(last.context), Some(scope));
        assert!(
            messages
                .into_iter()
                .all(|op| without.worker_request(scope, op).is_none())
        );
        assert!(!serde_json::to_string(&without)?.contains("worker_messages"));
        assert!(serde_json::to_string(&last)?.ends_with(r#"{"permit":"worker_messages"}]}"#));
        last.grants.pop();
        assert_eq!(last.bind(last.context), Some(scope));
        Ok(())
    }

    #[test]
    fn parent_messages_are_bounded_and_report_only_worker_stages() -> TestResult {
        let set = message_policy();
        let scope = set.bind(set.context).ok_or("scope")?;
        let digest = ContentDigest::of(b"message");
        assert!(set.worker_request(scope, fetch(MAX_MESSAGES)).is_some());
        assert!(set.worker_request(scope, fetch(MAX_MESSAGES + 1)).is_none());
        let admits =
            |id, stage| acknowledge(id, digest, stage).and_then(|op| set.worker_request(scope, op));
        assert!(admits(MAX_MESSAGES, Stage::Admitted).is_some());
        assert!(admits(MAX_MESSAGES + 1, Stage::Admitted).is_none());
        assert!(admits(1, Stage::Delivered).is_some());
        assert!(admits(1, Stage::Consumed).is_some());
        for stage in [
            Stage::Queued,
            Stage::Declined,
            Stage::Uncertain,
            Stage::Expired,
        ] {
            assert!(admits(1, stage).is_none());
        }
        for text in ["", " padded", "a\0b"] {
            assert!(parent_message(text).is_none());
        }
        assert!(parent_message(&"x".repeat(MESSAGE_BYTES + 1)).is_none());
        Ok(())
    }

    #[test]
    fn parent_message_replies_are_bound_and_never_printed() -> TestResult {
        let set = message_policy();
        let scope = set.bind(set.context).ok_or("scope")?;
        let second = NonZeroU32::new(2).ok_or("id")?;
        let text = parent_message("private wording").ok_or("text")?;
        let own = message_commitment(second, &text).ok_or("commitment")?;
        let state = |id, message, stage, text: Option<&str>| ResultBody::Message {
            id,
            message,
            stage,
            text: text.map(str::to_owned),
        };
        let matches = |request: Request, body| Reply { request, body }.matches(&request);
        let lookup = set.worker_request(scope, fetch(1)).ok_or("lookup")?;
        let full = state(second, own, Stage::Queued, Some("private wording"));
        assert!(matches(lookup, full.clone()));
        assert!(matches(lookup, ResultBody::Cursor { through: 1 }));
        assert!(!matches(lookup, ResultBody::Cursor { through: 0 }));
        assert!(!matches(lookup, ResultBody::Cursor { through: 2 }));
        for body in [
            state(second, own, Stage::Queued, Some("other wording")),
            state(second, own, Stage::Queued, None),
            state(second, own, Stage::Expired, Some("private wording")),
            state(
                NonZeroU32::MIN,
                message_commitment(NonZeroU32::MIN, &text).ok_or("first commitment")?,
                Stage::Queued,
                Some("private wording"),
            ),
        ] {
            assert!(!matches(lookup, body));
        }
        let op = acknowledge(2, own, Stage::Admitted).ok_or("acknowledge")?;
        let request = set.worker_request(scope, op).ok_or("receipt")?;
        assert!(matches(request, state(second, own, Stage::Admitted, None)));
        for body in [
            state(second, own, Stage::Admitted, Some("private wording")),
            state(second, own, Stage::Queued, None),
            state(NonZeroU32::MIN, own, Stage::Admitted, None),
            state(second, ContentDigest::of(b"other"), Stage::Admitted, None),
            ResultBody::Cursor { through: 1 },
        ] {
            assert!(!matches(request, body));
        }
        let shown = format!("{full:?}");
        assert!(!shown.contains("private wording") && shown.contains("Some(15)"));
        Ok(())
    }

    #[test]
    fn worst_case_parent_message_fits_the_reply_frame() -> TestResult {
        let set = message_policy();
        let scope = set.bind(set.context).ok_or("scope")?;
        let quotes = "\"".repeat(MESSAGE_BYTES);
        let text = parent_message(&quotes).ok_or("text")?;
        let request = set.worker_request(scope, fetch(0)).ok_or("lookup")?;
        let reply = Reply {
            request,
            body: ResultBody::Message {
                id: NonZeroU32::MIN,
                message: message_commitment(NonZeroU32::MIN, &text).ok_or("commitment")?,
                stage: Stage::Queued,
                text: Some(quotes),
            },
        };
        assert!(reply.matches(&request));
        let frame = Signed {
            payload: reply,
            signature: Box::new([1; SEALED_CONTROL_SIGNATURE_BYTES]),
        }
        .encode(RESPONSE_BYTES)
        .ok_or("reply frame")?;
        assert!(Signed::<Reply>::decode(&frame, RESPONSE_BYTES).is_some());
        Ok(())
    }

    fn address(after: &[u8]) -> WorkerOperation {
        WorkerOperation::Address {
            nonce: ContentDigest::of(b"boot"),
            after: ContentDigest::of(after),
        }
    }

    fn address_policy() -> Policy {
        let mut set = worker_policy();
        set.grants
            .extend([Permit::WorkerMessages, Permit::WorkerAddress]);
        set
    }

    /// One signed step with the longest values its fields can hold.
    fn address_record() -> Result<(SignedOffer, SignedDecision), Box<dyn std::error::Error>> {
        use crate::onion_rollover::{
            DecisionKind, MAX_OFFER_LIFETIME_MS, RolloverPlane, RouteDecision, RouteOffer,
            RouteScope, RouteVersion, VERSION,
        };
        let name = |lead: &str| format!("{lead:x<128}");
        let expires = u64::MAX - 2 * MAX_OFFER_LIFETIME_MS;
        let offer = RouteOffer {
            version: VERSION,
            scope: RouteScope {
                deployment: name("deployment"),
                service: name("service"),
                plane: RolloverPlane::Internal,
                node: name("node"),
                transport_fingerprint: [251; 32],
                tenant: name("tenant"),
                recipient_node: name("worker"),
                recipient_fingerprint: [252; 32],
                enrollment_revision: u64::MAX,
                policy_revision: u64::MAX,
                authority_id: name("authority"),
                authority_version: u32::MAX,
            },
            prior: RouteVersion {
                generation: u64::MAX - 2,
                locator: "a".repeat(68),
            },
            prior_record: [253; 32],
            prior_lineage: *ContentDigest::of(b"held").as_bytes(),
            prior_high_water: u64::MAX - 2,
            candidate: RouteVersion {
                generation: u64::MAX - 1,
                locator: "b".repeat(68),
            },
            rotation_id: [254; 16],
            probe_nonce: [255; 32],
            not_before_ms: expires - MAX_OFFER_LIFETIME_MS,
            expires_at_ms: expires,
        };
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.commitment()?,
            rotation_id: offer.rotation_id,
            candidate_generation: offer.candidate.generation,
            decided_at_ms: expires,
            decision_epoch: u64::MAX,
            kind: DecisionKind::Commit {
                drain_until_ms: expires + MAX_OFFER_LIFETIME_MS,
            },
        };
        decision.commitment()?;
        let signature = vec![255; ML_DSA_87_SIGNATURE_BYTES];
        Ok((
            SignedOffer {
                offer,
                signature: signature.clone(),
            },
            SignedDecision {
                decision,
                signature,
            },
        ))
    }

    #[test]
    fn address_lookups_need_the_last_ordered_grant() -> TestResult {
        let op = address(b"held");
        assert!(!op.is_message());
        assert_eq!(op.nonce(), ContentDigest::of(b"boot"));
        let mut alone = worker_policy();
        alone.grants.truncate(3);
        alone.grants.push(Permit::WorkerAddress);
        let mut last = address_policy();
        for set in [&alone, &last] {
            assert!(set.worker() && set.valid());
            let scope = set.bind(set.context).ok_or("scope")?;
            let request = set.worker_request(scope, op).ok_or("request")?;
            assert_eq!(request.route, Route::Artifacts);
            let zero: ContentDigest = "0".repeat(64).parse()?;
            for op in [
                WorkerOperation::Address {
                    nonce: zero,
                    after: ContentDigest::of(b"held"),
                },
                WorkerOperation::Address {
                    nonce: ContentDigest::of(b"boot"),
                    after: zero,
                },
            ] {
                assert!(set.worker_request(scope, op).is_none());
            }
            // The grant admits no other operation.
            assert!(!set.admits(
                scope,
                &Request {
                    worker: Some(fetch(0)),
                    ..request
                }
            ));
        }
        let mut twice = last.clone();
        twice.grants.push(Permit::WorkerAddress);
        assert!(!twice.valid());
        let mut early = last.clone();
        early.grants.swap(6, 7);
        assert!(!early.valid());
        let mut ordinary = policy();
        ordinary.grants.push(Permit::WorkerAddress);
        assert!(!ordinary.valid());

        // Nothing changes for a policy without the grant.
        let mut without = worker_policy();
        without.grants.push(Permit::WorkerMessages);
        let scope = without.bind(without.context).ok_or("scope without")?;
        assert_ne!(last.bind(last.context), Some(scope));
        assert!(without.worker_request(scope, op).is_none());
        assert!(!serde_json::to_string(&without)?.contains("worker_address"));
        assert!(serde_json::to_string(&last)?.ends_with(r#"{"permit":"worker_address"}]}"#));
        last.grants.pop();
        assert_eq!(serde_json::to_vec(&last)?, serde_json::to_vec(&without)?);
        assert_eq!(last.bind(last.context), Some(scope));
        Ok(())
    }

    #[test]
    fn address_replies_carry_only_the_next_step_of_the_asked_lineage() -> TestResult {
        let set = address_policy();
        let scope = set.bind(set.context).ok_or("scope")?;
        let request = set
            .worker_request(scope, address(b"held"))
            .ok_or("request")?;
        let (offer, decision) = address_record()?;
        let body = |offer: &SignedOffer, decision: Option<&SignedDecision>| ResultBody::Address {
            offer: Box::new(offer.clone()),
            decision: decision.map(|signed| Box::new(signed.clone())),
        };
        let matches = |request: Request, body| Reply { request, body }.matches(&request);
        assert!(matches(request, body(&offer, None)));
        assert!(matches(request, body(&offer, Some(&decision))));
        assert!(matches(request, ResultBody::Unknown));

        let other = set
            .worker_request(scope, address(b"another lineage"))
            .ok_or("other request")?;
        assert!(!matches(other, body(&offer, Some(&decision))));
        let mut short = offer.clone();
        short.signature.pop();
        assert!(!matches(request, body(&short, Some(&decision))));
        let mut broken = offer.clone();
        broken.offer.version += 1;
        assert!(!matches(request, body(&broken, None)));
        let mut unsigned = decision.clone();
        unsigned.signature.pop();
        assert!(!matches(request, body(&offer, Some(&unsigned))));
        let mut foreign = decision.clone();
        foreign.decision.offer_digest = [7; 32];
        assert!(!matches(request, body(&offer, Some(&foreign))));
        let mut foreign = decision.clone();
        foreign.decision.rotation_id = [7; 16];
        assert!(!matches(request, body(&offer, Some(&foreign))));
        let mut foreign = decision.clone();
        foreign.decision.candidate_generation -= 1;
        assert!(!matches(request, body(&offer, Some(&foreign))));

        // An artifact read gets neither the record nor an Unknown.
        let artifacts = policy();
        let scope = artifacts.bind(artifacts.context).ok_or("artifact scope")?;
        let read = artifacts.request(scope, 6, 0).ok_or("artifact read")?;
        assert_eq!(read.route, Route::Artifacts);
        assert!(!matches(read, ResultBody::Unknown));
        assert!(!matches(read, body(&offer, Some(&decision))));
        Ok(())
    }

    #[test]
    fn a_full_address_step_fits_the_frame_and_is_never_printed() -> TestResult {
        let set = address_policy();
        let scope = set.bind(set.context).ok_or("scope")?;
        let request = set
            .worker_request(scope, address(b"held"))
            .ok_or("request")?;
        let (offer, decision) = address_record()?;
        let printed = |body: &ResultBody| format!("{body:?}");
        let open = Reply {
            request,
            body: ResultBody::Address {
                offer: Box::new(offer.clone()),
                decision: None,
            },
        };
        assert!(!serde_json::to_string(&open)?.contains("decision"));
        let full = Signed {
            payload: Reply {
                request,
                body: ResultBody::Address {
                    offer: Box::new(offer.clone()),
                    decision: Some(Box::new(decision)),
                },
            },
            signature: Box::new([0; SEALED_CONTROL_SIGNATURE_BYTES]),
        };
        assert!(full.payload.matches(&request));
        let bytes = full
            .encode(Route::Artifacts.response_limit())
            .ok_or("full step does not fit")?;
        let decoded = Signed::<Reply>::decode(&bytes, ARTIFACT_FRAME_BYTES).ok_or("decode")?;
        assert!(decoded.payload == full.payload);

        for (body, decided) in [(&open.body, false), (&full.payload.body, true)] {
            let text = printed(body);
            assert_eq!(
                text,
                format!(
                    "Address {{ generation: {}, decided: {decided} }}",
                    offer.offer.candidate.generation
                )
            );
            for private in [
                &offer.offer.prior.locator,
                &offer.offer.candidate.locator,
                &offer.offer.scope.node,
                &offer.offer.scope.recipient_node,
            ] {
                assert!(!text.contains(private.as_str()));
            }
        }
        Ok(())
    }
}

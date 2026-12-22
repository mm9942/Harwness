//! Direct, attempt-bound Internal channels. Each channel has a distinct
//! negotiated route. None accepts a peer-supplied principal, tool or path.
use std::num::{NonZeroU32, NonZeroU64};

use harw_types::{ContentDigest, SessionId, WorkId};
use serde::{Deserialize, Serialize};

use crate::{channel::InternalChannel, e2ee::SEALED_CONTROL_SIGNATURE_BYTES};

pub const HEADER: &str = "x-harw-internal-attempt";
pub const MEDIA: &str = "application/vnd.harw.internal.attempt-v1";
pub const REQUEST_BYTES: usize = SEALED_CONTROL_SIGNATURE_BYTES + 2048;
pub const RESPONSE_BYTES: usize = SEALED_CONTROL_SIGNATURE_BYTES + 8192;
pub const ARTIFACT_FRAME_BYTES: usize = 90 * 1024;
pub const CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_ARTIFACT: u32 = 256 * 1024;
pub const MAX_GRANTS: usize = 16;
pub const MAX_EVENTS: usize = 16;
pub const MAX_REQUESTS: usize = 32;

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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerProfile {
    AgentOutbound,
    AgentPeer,
}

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
}

impl WorkerOperation {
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
            Self::AskParent { .. } => Route::AgentMessages,
            Self::ReadEvents { .. } => Route::AgentEvents,
            Self::HandoffDigest { .. } | Self::WorkerResult => Route::AgentHandoff,
            Self::VerifyArtifact { .. } => Route::WorkControl,
            Self::ReadArtifact { .. } => Route::Artifacts,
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
            _ => true,
        }
    }
}

impl Policy {
    #[must_use]
    pub fn worker(&self) -> bool {
        matches!(self.grants.as_slice(), [
            Permit::StartWorker { .. }, Permit::Reconcile { subject }, Permit::WorkerResult
        ] if *subject == NonZeroU32::MIN)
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
                matches!(grant, Permit::StartWorker { .. } | Permit::WorkerResult)))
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
    Unknown,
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
            (ResultBody::Unknown, Route::OwnerCoordination) => true,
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
}

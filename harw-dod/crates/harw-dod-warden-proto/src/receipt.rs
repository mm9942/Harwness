//! Exact read-only query on the existing authenticated Escalator connection.

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    AuthorizationBody, Denial, WARDEN_PROTOCOL_VERSION, WardenAction, WardenReply, WardenResponse,
};
use harw_types::ApprovalActor;
use jiff::Timestamp;

/// The bound of the existing Warden datagram receiver.
pub const MAX_RECEIPT_MESSAGE_BYTES: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QueryKind {
    FreezeReceiptV1,
    ThawReceiptV1,
    TimedFreezeStatusV1,
    IsolateReceiptV1,
    LiftReceiptV1,
    KillReceiptV1,
}

/// Query the recorded disposition of one already submitted approval: Freeze,
/// Thaw, isolation, its lift or a process-tree kill. The name is historical.
/// The unsigned body here is lookup material only. A lookup never executes,
/// repeats or authorizes an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreezeReceiptQuery {
    query: QueryKind,
    expected: AuthorizationBody,
}

impl FreezeReceiptQuery {
    /// Decode an exact read-only query. No signed action envelope is accepted.
    ///
    /// The caller applies the existing Warden peer authorization before
    /// reading any evidence.
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        check_length(bytes)?;
        let query: Self = serde_json::from_slice(bytes).map_err(invalid)?;
        query
            .expected()
            .ok_or_else(|| invalid("invalid Warden receipt scope"))?;
        Ok(query)
    }

    /// Builds a lookup with every signed field of the original request.
    #[must_use]
    pub fn new(expected: AuthorizationBody) -> Self {
        let query = match &expected.action {
            WardenAction::ThawCgroup { .. } => QueryKind::ThawReceiptV1,
            WardenAction::IsolateNetwork { .. } => QueryKind::IsolateReceiptV1,
            WardenAction::LiftIsolation { .. } => QueryKind::LiftReceiptV1,
            WardenAction::KillProcessTree { .. } => QueryKind::KillReceiptV1,
            // The retired ReleaseCgroup keeps this kind and is refused by `expected`.
            #[allow(deprecated)]
            WardenAction::FreezeCgroup { .. } | WardenAction::ReleaseCgroup { .. } => {
                QueryKind::FreezeReceiptV1
            }
        };
        Self { query, expected }
    }

    /// Queries whether the exact executed Freeze still owns its timed hold.
    #[must_use]
    pub fn timed_status(expected: AuthorizationBody) -> Self {
        Self {
            query: QueryKind::TimedFreezeStatusV1,
            expected,
        }
    }

    /// Whether this query requests the live hold's state rather than a historical result.
    #[must_use]
    pub fn wants_timed_status(&self) -> bool {
        self.query == QueryKind::TimedFreezeStatusV1
    }

    /// Returns the exact scope of a timed Freeze, its independently approved early
    /// Thaw, an isolation, its lift or a kill. Every kind matches its own action
    /// only, and only a Freeze has a timed status.
    #[must_use]
    pub fn expected(&self) -> Option<&AuthorizationBody> {
        let body = &self.expected;
        let valid = match (&body.action, self.query) {
            (
                WardenAction::FreezeCgroup { .. },
                QueryKind::FreezeReceiptV1 | QueryKind::TimedFreezeStatusV1,
            ) => body.hold_secs.is_some_and(|duration| duration != 0),
            (WardenAction::ThawCgroup { .. }, QueryKind::ThawReceiptV1) => {
                body.hold_secs.is_none()
                    && matches!(&body.approver, ApprovalActor::Operator { id }
                    if crate::thaw_binding::original_nonce(id).is_some())
            }
            (WardenAction::IsolateNetwork { .. }, QueryKind::IsolateReceiptV1)
            | (WardenAction::LiftIsolation { .. }, QueryKind::LiftReceiptV1)
            | (WardenAction::KillProcessTree { .. }, QueryKind::KillReceiptV1) => {
                body.hold_secs.is_none()
            }
            _ => false,
        };
        (valid
            && body.action.cgroup() == &body.target.path
            && body.irreversible_ack == body.action.requires_irreversible_ack())
        .then_some(body)
    }
}

/// Warden-confirmed state of a single original timed Freeze.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum TimedFreezeStatus {
    /// The original timed hold still has its exact live cgroup and owned freeze bit.
    Active {
        /// Deadline of the original Warden timer.
        thaw_at: Timestamp,
    },
    /// An exact durable release was recorded for the original hold.
    Released,
    /// The Warden discarded the original hold after its cgroup disappeared.
    Dropped,
    /// Another signed Warden action ended this exact timer's ownership.
    Settled,
    /// There is insufficient evidence to authorize early Thaw or report release.
    Unknown,
}

/// Durable terminal execution record, or insufficient evidence to determine it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FreezeReceipt {
    /// The Warden recorded successful execution. The target may have thawed since.
    Executed,
    /// The Warden recorded a failure. The action may have had a partial effect.
    Failed,
    /// No exact, durable terminal record was available. A queued proof may still execute.
    Unknown,
}

/// The result of decoding a response from an authenticated Warden socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptResponse<T> {
    /// The Warden replied using the read-only protocol.
    Report(T),
    /// An older or unavailable Warden returned its existing refusal envelope.
    Unavailable(Denial),
}

impl FreezeReceipt {
    /// Decode a historical receipt or an explicit Warden refusal.
    pub fn decode_reply(bytes: &[u8]) -> io::Result<ReceiptResponse<Self>> {
        decode_reply(bytes)
    }
}

impl TimedFreezeStatus {
    /// Decode a timed-hold state or an explicit Warden refusal.
    pub fn decode_reply(bytes: &[u8]) -> io::Result<ReceiptResponse<Self>> {
        decode_reply(bytes)
    }
}

fn decode_reply<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<ReceiptResponse<T>> {
    check_length(bytes)?;
    if let Ok(status) = serde_json::from_slice::<T>(bytes) {
        return Ok(ReceiptResponse::Report(status));
    }
    let reply: WardenReply = serde_json::from_slice(bytes).map_err(invalid)?;
    if reply.version == WARDEN_PROTOCOL_VERSION
        && let WardenResponse::Denied { reason } = reply.outcome
    {
        return Ok(ReceiptResponse::Unavailable(reason));
    }
    Err(invalid("unexpected Warden reply to read-only query"))
}

fn check_length(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_RECEIPT_MESSAGE_BYTES {
        return Err(invalid("invalid Warden receipt message size"));
    }
    Ok(())
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{FreezeReceipt, FreezeReceiptQuery, QueryKind, ReceiptResponse};
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::{
        AuthorizationBody, CgroupKernelId, CgroupTarget, Denial, EscalationStage, WardenAction,
        WardenReply, WardenRequest, WardenResponse,
    };
    use harw_types::{ApprovalActor, CgroupId, FindingId};
    use jiff::Timestamp;

    const JOB: &str = "harw.slice/job-1";

    fn cgroup(id: &str) -> TestResult<CgroupId> {
        CgroupId::try_from_str(id).map_err(ctx("cgroup id"))
    }

    fn at(second: i64) -> TestResult<Timestamp> {
        Timestamp::from_second(second).map_err(ctx("timestamp"))
    }

    fn body(action: WardenAction, hold_secs: Option<u32>) -> TestResult<AuthorizationBody> {
        Ok(AuthorizationBody {
            finding_id: FindingId::try_from_str("finding-1").map_err(ctx("finding id"))?,
            approver: ApprovalActor::Operator {
                id: "operator-1".to_owned(),
            },
            irreversible_ack: action.requires_irreversible_ack(),
            action,
            stage: EscalationStage::Escalated,
            target: CgroupTarget::new(
                cgroup(JOB)?,
                CgroupKernelId::new(4242).map_err(ctx("kernel id"))?,
                at(1_799_000_000)?,
            ),
            hold_secs,
            nonce: [0x42; 16],
            issued_at: at(1_800_000_000)?,
            expires_at: at(1_800_000_015)?,
        })
    }

    fn freeze() -> TestResult<AuthorizationBody> {
        body(
            WardenAction::FreezeCgroup {
                cgroup: cgroup(JOB)?,
            },
            Some(30),
        )
    }

    fn thaw() -> TestResult<AuthorizationBody> {
        let mut release = body(
            WardenAction::ThawCgroup {
                cgroup: cgroup(JOB)?,
            },
            None,
        )?;
        let id = crate::thaw_binding::operator_id(1002, &"2a".repeat(16), &"ab".repeat(32))
            .ok_or(TestError::Missing("early thaw binding"))?;
        release.approver = ApprovalActor::Operator { id };
        Ok(release)
    }

    // The actions without a timer, each with its own kind and wire name.
    fn untimed() -> TestResult<[(AuthorizationBody, QueryKind, &'static str); 3]> {
        Ok([
            (
                body(
                    WardenAction::IsolateNetwork {
                        cgroup: cgroup(JOB)?,
                    },
                    None,
                )?,
                QueryKind::IsolateReceiptV1,
                "isolate_receipt_v1",
            ),
            (
                body(
                    WardenAction::LiftIsolation {
                        cgroup: cgroup(JOB)?,
                    },
                    None,
                )?,
                QueryKind::LiftReceiptV1,
                "lift_receipt_v1",
            ),
            (
                body(
                    WardenAction::KillProcessTree {
                        cgroup: cgroup(JOB)?,
                    },
                    None,
                )?,
                QueryKind::KillReceiptV1,
                "kill_receipt_v1",
            ),
        ])
    }

    // Refused by the builder's own check and again when read from the wire.
    fn assert_refused(query: &FreezeReceiptQuery) -> TestResult {
        assert_eq!(query.expected(), None);
        let bytes = serde_json::to_vec(query).map_err(ctx("serialize query"))?;
        assert_eq!(
            FreezeReceiptQuery::decode(&bytes)
                .err()
                .map(|error| error.to_string()),
            Some("invalid Warden receipt scope".to_owned())
        );
        Ok(())
    }

    #[test]
    fn test_isolate_lift_and_kill_queries_roundtrip_with_their_own_kind() -> TestResult {
        for (expected, _, name) in untimed()? {
            let bytes = serde_json::to_vec(&FreezeReceiptQuery::new(expected.clone()))
                .map_err(ctx("serialize query"))?;
            let prefix = format!(r#"{{"query":"{name}","expected":{{"#);
            assert!(bytes.starts_with(prefix.as_bytes()));
            let decoded = FreezeReceiptQuery::decode(&bytes).map_err(ctx("decode query"))?;
            assert_eq!(decoded.expected(), Some(&expected));
            assert!(!decoded.wants_timed_status());
        }
        Ok(())
    }

    #[test]
    fn test_freeze_thaw_and_timed_status_bytes_are_unchanged() -> TestResult {
        for (query, expected, name) in [
            (
                FreezeReceiptQuery::new(freeze()?),
                freeze()?,
                "freeze_receipt_v1",
            ),
            (FreezeReceiptQuery::new(thaw()?), thaw()?, "thaw_receipt_v1"),
            (
                FreezeReceiptQuery::timed_status(freeze()?),
                freeze()?,
                "timed_freeze_status_v1",
            ),
        ] {
            let scope = serde_json::to_string(&expected).map_err(ctx("serialize body"))?;
            let wire = serde_json::to_string(&query).map_err(ctx("serialize query"))?;
            assert_eq!(wire, format!(r#"{{"query":"{name}","expected":{scope}}}"#));
            let decoded =
                FreezeReceiptQuery::decode(wire.as_bytes()).map_err(ctx("decode query"))?;
            assert_eq!(decoded.expected(), Some(&expected));
        }
        Ok(())
    }

    #[test]
    fn test_queries_with_a_hold_a_wrong_ack_or_another_target_are_refused() -> TestResult {
        for (expected, ..) in untimed()? {
            let mut held = expected.clone();
            held.hold_secs = Some(30);
            assert_refused(&FreezeReceiptQuery::new(held))?;
            assert_refused(&FreezeReceiptQuery::timed_status(expected))?;
        }
        let mut all = vec![freeze()?, thaw()?];
        all.extend(untimed()?.into_iter().map(|(expected, ..)| expected));
        for expected in all {
            let mut flipped = expected.clone();
            flipped.irreversible_ack = !flipped.irreversible_ack;
            assert_refused(&FreezeReceiptQuery::new(flipped))?;
            let mut moved = expected;
            moved.target.path = cgroup("harw.slice/job-2")?;
            assert_refused(&FreezeReceiptQuery::new(moved))?;
        }
        Ok(())
    }

    #[test]
    fn test_every_kind_matches_its_own_action_only() -> TestResult {
        for (expected, own, _) in untimed()? {
            for query in [
                QueryKind::FreezeReceiptV1,
                QueryKind::ThawReceiptV1,
                QueryKind::TimedFreezeStatusV1,
                QueryKind::IsolateReceiptV1,
                QueryKind::LiftReceiptV1,
                QueryKind::KillReceiptV1,
            ] {
                if query != own {
                    assert_refused(&FreezeReceiptQuery {
                        query,
                        expected: expected.clone(),
                    })?;
                }
            }
            for original in [freeze()?, thaw()?] {
                assert_refused(&FreezeReceiptQuery {
                    query: own,
                    expected: original,
                })?;
            }
        }
        Ok(())
    }

    #[test]
    #[allow(deprecated)]
    fn test_retired_release_cannot_be_queried() -> TestResult {
        let release = WardenAction::ReleaseCgroup {
            cgroup: cgroup(JOB)?,
        };
        assert_refused(&FreezeReceiptQuery::new(body(release.clone(), None)?))?;
        assert_refused(&FreezeReceiptQuery::new(body(release, Some(30))?))
    }

    #[test]
    fn test_older_peers_refuse_the_new_kinds_cleanly() -> TestResult {
        for (expected, _, name) in untimed()? {
            let wire = serde_json::to_string(&FreezeReceiptQuery::new(expected))
                .map_err(ctx("serialize query"))?;
            // An older Warden falls through to its action path, which reads no
            // authorization from these bytes.
            assert_eq!(
                WardenRequest::decode(wire.as_bytes())
                    .err()
                    .map(|error| error.as_denial()),
                Some(Denial::Malformed)
            );
            let unknown = wire.replacen(name, "future_receipt_v1", 1);
            assert_ne!(unknown, wire);
            assert!(FreezeReceiptQuery::decode(unknown.as_bytes()).is_err());
        }
        let refusal = serde_json::to_vec(&WardenReply::new(WardenResponse::Denied {
            reason: Denial::Malformed,
        }))
        .map_err(ctx("serialize refusal"))?;
        assert_eq!(
            FreezeReceipt::decode_reply(&refusal).map_err(ctx("decode refusal"))?,
            ReceiptResponse::Unavailable(Denial::Malformed)
        );
        Ok(())
    }
}

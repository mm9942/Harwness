//! Durable teams of the owner's assistants, with their existing grants and
//! contributions. Receipts and result texts are untrusted data of another
//! assistant. They never accept a result, start work or grant a right.
//!
//! A proposed plan step is approved by sending its `approval()` through a
//! preview and an apply over the assistant that coordinates the team.

use std::{num::NonZeroU64, time::Duration};

use harw_protocol::uia::{
    ASSISTANT_COOPERATION_ROWS, AssistantComparedTask, AssistantComparisonRow,
    AssistantContribution, AssistantContributionReceipt, AssistantCooperationAction,
    AssistantCooperationGrant, AssistantCooperationReply, AssistantCooperationRequest,
    AssistantCooperationResult, AssistantGroup, AssistantStepEvidence, AssistantStepProposal,
};
use harw_session_remote::ConnectCancellation;
use harw_types::ContentDigest;
use jiff::Timestamp;

use super::AssistantPresentationClient;
use crate::{PersonalUiaSelection, RemoteCallErrorKind, RemoteConnectError, SdkError};

/// All sections of one state on the coordinator. The receipt, like every text
/// in it, is untrusted data of another assistant.
pub struct AssistantCooperationView {
    /// Teams in the order of their names.
    pub groups: Vec<AssistantGroup>,
    /// Existing grants of every team, open ones first.
    pub grants: Vec<AssistantCooperationGrant>,
    /// Contributions of every team, the latest first.
    pub contributions: Vec<AssistantContribution>,
    /// Suggested plan steps of every team, open ones first. They grant nothing.
    pub proposals: Vec<AssistantStepProposal>,
    /// Finished contributions with the plan steps they belong to.
    pub evidence: Vec<AssistantStepEvidence>,
    /// Only if a receipt was asked for.
    pub receipt: Option<AssistantContributionReceipt>,
    /// Binds a later preview or change to this release of the device.
    pub sharing_revision: NonZeroU64,
    /// Digest of the state that all sections were taken from.
    pub snapshot: ContentDigest,
    /// Whether the release of this device allows changes.
    pub writable: bool,
    /// Time of the oldest section.
    pub checked_at: Timestamp,
    /// Earliest end of a section.
    pub expires_at: Timestamp,
    /// A section reached its listing limit, so older rows may be missing.
    pub limited: bool,
}

/// The answers of several assistants to one task. They are unverified
/// statements of their authors. Differences are named and never settled.
pub struct ResultComparison {
    /// The task that all of them were given.
    pub task: AssistantComparedTask,
    /// Every answer with its author, also those that failed or are missing.
    pub rows: Vec<AssistantComparisonRow>,
    /// Existing review grants that share one of these results.
    pub critiques: Vec<AssistantCooperationGrant>,
    /// Criteria of the task, by index, that one answer calls met and another
    /// one not met.
    pub disagreements: Vec<usize>,
    /// Criteria of the task, by index, that some answer leaves open.
    pub unresolved: Vec<usize>,
    /// Answers without a result.
    pub missing: usize,
    /// More answers exist than are listed here.
    pub limited: bool,
    /// Binds a later preview or change to this release of the device.
    pub sharing_revision: NonZeroU64,
    /// Digest of the state that the answers were taken from.
    pub snapshot: ContentDigest,
    /// Whether the release of this device allows changes.
    pub writable: bool,
    /// Time of the oldest answer state.
    pub checked_at: Timestamp,
    /// Earliest end of these answers.
    pub expires_at: Timestamp,
}

impl ResultComparison {
    fn of(reply: AssistantCooperationReply) -> crate::Result<Self> {
        let other = || SdkError::invalid("assistant", "another cooperation reply");
        let snapshot = reply.snapshot.ok_or_else(other)?;
        let AssistantCooperationResult::Comparison { comparison } = reply.result else {
            return Err(other());
        };
        let criteria = 0..comparison.task.criteria.len();
        Ok(Self {
            disagreements: criteria
                .clone()
                .filter(|index| comparison.disagreement(*index))
                .collect(),
            unresolved: criteria
                .filter(|index| comparison.unresolved(*index))
                .collect(),
            missing: comparison.missing(),
            task: comparison.task,
            rows: comparison.rows,
            critiques: comparison.critiques,
            limited: comparison.limited,
            sharing_revision: reply.sharing_revision,
            snapshot,
            writable: reply.writable,
            checked_at: reply.checked_at,
            expires_at: reply.expires_at,
        })
    }
}

impl AssistantPresentationClient {
    /// Read one section, preview a change or apply exactly a reviewed one.
    /// Keep the returned sharing revision through preview and confirmation.
    /// An uncertain change needs a new read. Never replay it automatically.
    ///
    /// # Errors
    /// Refuses older peers, stale epochs, changed grants and foreign selections.
    pub async fn cooperation(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantCooperationAction,
    ) -> crate::Result<AssistantCooperationReply> {
        self.cooperation_if_current(selection, grant_revision, sharing_revision, action, || true)
            .await
    }

    /// Recheck the caller's review deadline, session and selection after
    /// negotiation, immediately before dispatching the one request. The
    /// coordinator also enforces a local release for this device.
    ///
    /// # Errors
    /// A rejected local preflight closes this visit without sending the
    /// operation. All normal validation and transport errors apply.
    pub async fn cooperation_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantCooperationAction,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<AssistantCooperationReply> {
        let view = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&view.instance)?;
        let request = AssistantCooperationRequest {
            instance: view.instance.clone(),
            definition: view.definition.clone(),
            config_revision: view.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request
            .validate()
            .map_err(|_| SdkError::invalid("assistant", "invalid cooperation request"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_cooperation(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_assistant_cooperation(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        if channel.coordinator_epoch() != request.instance.coordinator.epoch.get() {
            return Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged,
            ));
        }
        if !current()
            || matches!(&request.action,
                AssistantCooperationAction::Apply { review_until, .. } if Timestamp::now() >= *review_until
            )
        {
            return Err(SdkError::invalid("assistant", "cooperation review expired"));
        }
        let sent = std::time::Instant::now();
        let reply = channel
            .cooperation(request, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        if Timestamp::now() >= reply.expires_at
            || !jiff::SignedDuration::try_from(sent.elapsed())
                .is_ok_and(|age| age < reply.expires_at.duration_since(reply.checked_at))
        {
            return Err(SdkError::invalid("assistant", "cooperation reply expired"));
        }
        Ok(reply)
    }

    /// Read all sections one after another and join them. Every section has to
    /// come from the same state under the same release. If the state changes
    /// in between, there is neither a partial view nor an automatic restart.
    /// `current` is checked before each request.
    ///
    /// # Errors
    /// All errors of [`Self::cooperation_if_current`], a change of the state
    /// while reading, and a view that expired before it was complete.
    pub async fn cooperation_view_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        archived: bool,
        receipt: Option<String>,
        current: impl Fn() -> bool,
    ) -> crate::Result<AssistantCooperationView> {
        let mut assembly = Assembly::default();
        for section in [
            Section::Groups,
            Section::Grants,
            Section::Contributions,
            Section::Proposals,
            Section::Evidence,
        ] {
            let mut next = Some(0);
            while let Some(offset) = next {
                let action = section.action(archived, offset);
                let reply = self
                    .cooperation_if_current(
                        selection,
                        grant_revision,
                        assembly.sharing_revision(),
                        action,
                        &current,
                    )
                    .await?;
                next = assembly.add(reply)?;
            }
        }
        if let Some(contribution) = receipt {
            let reply = self
                .cooperation_if_current(
                    selection,
                    grant_revision,
                    assembly.sharing_revision(),
                    AssistantCooperationAction::Receipt { contribution },
                    &current,
                )
                .await?;
            assembly.add(reply)?;
        }
        assembly.finish(Timestamp::now())
    }

    /// Every answer to the task of one contribution, next to each other. This
    /// is one read, so all answers belong to the same state.
    ///
    /// # Errors
    /// All errors of [`Self::cooperation_if_current`], and a reply that is not
    /// a comparison.
    pub async fn compare_results_if_current(
        &self,
        selection: &PersonalUiaSelection,
        grant_revision: NonZeroU64,
        sharing_revision: NonZeroU64,
        contribution: String,
        current: impl FnOnce() -> bool,
    ) -> crate::Result<ResultComparison> {
        let reply = self
            .cooperation_if_current(
                selection,
                grant_revision,
                Some(sharing_revision),
                AssistantCooperationAction::Compare { contribution },
                current,
            )
            .await?;
        ResultComparison::of(reply)
    }
}

#[derive(Clone, Copy)]
enum Section {
    Groups,
    Grants,
    Contributions,
    Proposals,
    Evidence,
}

impl Section {
    fn action(self, archived: bool, offset: u16) -> AssistantCooperationAction {
        match self {
            Self::Groups => AssistantCooperationAction::Groups { archived, offset },
            Self::Grants => AssistantCooperationAction::Grants {
                group: None,
                offset,
            },
            Self::Contributions => AssistantCooperationAction::Contributions {
                group: None,
                offset,
            },
            Self::Proposals => AssistantCooperationAction::Proposals {
                group: None,
                offset,
            },
            Self::Evidence => AssistantCooperationAction::Evidence {
                group: None,
                offset,
            },
        }
    }
}

/// Joins sections that belong to exactly one state.
#[derive(Default)]
struct Assembly(Option<AssistantCooperationView>);

impl Assembly {
    fn sharing_revision(&self) -> Option<NonZeroU64> {
        self.0.as_ref().map(|view| view.sharing_revision)
    }

    /// Add one page and return the offset of the next one. The first reply
    /// fixes the state, the release and the right to change.
    fn add(&mut self, reply: AssistantCooperationReply) -> crate::Result<Option<u16>> {
        let changed = || SdkError::invalid("assistant", "cooperation changed while reading");
        let snapshot = reply.snapshot.ok_or_else(changed)?;
        let view = self.0.get_or_insert_with(|| AssistantCooperationView {
            groups: Vec::new(),
            grants: Vec::new(),
            contributions: Vec::new(),
            proposals: Vec::new(),
            evidence: Vec::new(),
            receipt: None,
            sharing_revision: reply.sharing_revision,
            snapshot,
            writable: reply.writable,
            checked_at: reply.checked_at,
            expires_at: reply.expires_at,
            limited: false,
        });
        if view.snapshot != snapshot
            || view.sharing_revision != reply.sharing_revision
            || view.writable != reply.writable
        {
            return Err(changed());
        }
        view.checked_at = view.checked_at.min(reply.checked_at);
        view.expires_at = view.expires_at.min(reply.expires_at);
        let (listed, next) = match reply.result {
            AssistantCooperationResult::Groups { rows, next_offset } => {
                view.groups.extend(rows);
                (view.groups.len(), next_offset)
            }
            AssistantCooperationResult::Grants { rows, next_offset } => {
                view.grants.extend(rows);
                (view.grants.len(), next_offset)
            }
            AssistantCooperationResult::Contributions { rows, next_offset } => {
                view.contributions.extend(rows);
                (view.contributions.len(), next_offset)
            }
            AssistantCooperationResult::Proposals { rows, next_offset } => {
                view.proposals.extend(rows);
                (view.proposals.len(), next_offset)
            }
            AssistantCooperationResult::Evidence { rows, next_offset } => {
                view.evidence.extend(rows);
                (view.evidence.len(), next_offset)
            }
            AssistantCooperationResult::Receipt { receipt } => {
                view.receipt = Some(*receipt);
                (0, None)
            }
            _ => return Err(changed()),
        };
        view.limited |= listed >= usize::from(ASSISTANT_COOPERATION_ROWS);
        Ok(next)
    }

    fn finish(self, now: Timestamp) -> crate::Result<AssistantCooperationView> {
        self.0
            .filter(|view| now < view.expires_at)
            .ok_or_else(|| SdkError::invalid("assistant", "cooperation view expired"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn reply(checked_at: i64, result: serde_json::Value) -> TestResult<AssistantCooperationReply> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "issuer", "issuer_key_fingerprint": vec![1u8; 32],
                        "tenant": "t", "user_id": "account",
                    },
                    "instance_id": "one",
                },
                "coordinator": {"node": "host", "key_fingerprint": vec![2u8; 32], "epoch": 1},
            },
            "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 5, "grant_revision": 2, "sharing_revision": 7,
            "checked_at": at(checked_at)?, "expires_at": at(checked_at + 90)?,
            "writable": true, "snapshot": ContentDigest::of(b"state"), "result": result,
        }))?)
    }

    fn groups(first: u16, count: u16, next: Option<u16>) -> TestResult<serde_json::Value> {
        let deadline = at(5000)?;
        let rows: Vec<_> = (first..first + count)
            .map(|index| {
                json!({
                    "id": format!("team-{index}"), "revision": 1, "archived": false,
                    "content": {
                        "name": "Team", "coordinator": "one", "deadline": deadline,
                        "members": [{"instance": "one", "role": "contributor"}],
                        "goal": {"kind": "text", "text": "Plan"},
                        "budget": {"max_tokens": 1, "wall_secs": 1},
                    },
                })
            })
            .collect();
        let mut result = json!({"kind": "groups", "rows": rows});
        if let Some(next) = next {
            result["next_offset"] = json!(next);
        }
        Ok(result)
    }

    fn grants() -> serde_json::Value {
        json!({"kind": "grants", "rows": []})
    }

    fn proposals(first: u16, count: u16, next: Option<u16>) -> TestResult<serde_json::Value> {
        let deadline = at(5000)?;
        let rows: Vec<_> = (first..first + count)
            .map(|index| {
                json!({
                    "group": "travel", "project": "trip", "plan": "p-1", "plan_revision": 4,
                    "step": format!("step-{index}"), "revision": 1,
                    "request_id": format!("proposal-{index}"), "participant": "two",
                    "kind": "analysis", "blocked": "grant_missing", "stale": false,
                    "spec": {
                        "brief": "Compare", "max_tokens": 1, "wall_secs": 1,
                        "deadline": deadline,
                    },
                })
            })
            .collect();
        let mut result = json!({"kind": "proposals", "rows": rows});
        if let Some(next) = next {
            result["next_offset"] = json!(next);
        }
        Ok(result)
    }

    fn evidence() -> serde_json::Value {
        json!({"kind": "evidence", "rows": [{
            "contribution": "12".repeat(32), "work": "work:1", "project": "trip",
            "plan": "p-1", "plan_revision": 4, "step": "step-0",
            "result": ContentDigest::of(b"result"),
        }]})
    }

    #[test]
    fn pages_join_in_order_and_the_earliest_expiry_counts() -> TestResult {
        let mut assembly = Assembly::default();
        assert!(assembly.sharing_revision().is_none());
        assert_eq!(assembly.add(reply(20, groups(0, 8, Some(8))?)?)?, Some(8));
        assert_eq!(assembly.sharing_revision(), NonZeroU64::new(7));
        assert_eq!(assembly.add(reply(10, groups(8, 1, None)?)?)?, None);
        assert_eq!(assembly.add(reply(30, grants())?)?, None);
        assert_eq!(
            assembly.add(reply(40, proposals(0, 4, Some(4))?)?)?,
            Some(4)
        );
        assert_eq!(assembly.add(reply(50, proposals(4, 1, None)?)?)?, None);
        assert_eq!(assembly.add(reply(60, evidence())?)?, None);
        let view = assembly.finish(at(99)?)?;
        let ids: Vec<_> = view.groups.iter().map(|row| row.id.clone()).collect();
        let expected: Vec<_> = (0..9).map(|index| format!("team-{index}")).collect();
        assert_eq!(ids, expected);
        assert!(view.grants.is_empty() && view.receipt.is_none());
        let steps: Vec<_> = view.proposals.iter().map(|row| row.step.clone()).collect();
        let expected: Vec<_> = (0..5).map(|index| format!("step-{index}")).collect();
        assert_eq!(steps, expected);
        assert!(view.proposals.iter().all(|row| row.approval().is_none()));
        // An unknown state of the plan is not reported as unlinked or fresh.
        let [found] = view.evidence.as_slice() else {
            return Err("one piece of evidence".into());
        };
        assert_eq!((found.linked, found.stale), (None, None));
        assert!(view.writable && !view.limited);
        assert_eq!((view.checked_at, view.expires_at), (at(10)?, at(100)?));
        Ok(())
    }

    #[test]
    fn sections_of_different_states_are_never_joined() -> TestResult {
        for (field, value) in [
            ("snapshot", json!(ContentDigest::of(b"later"))),
            ("snapshot", json!(null)),
            ("sharing_revision", json!(8)),
            ("writable", json!(false)),
        ] {
            let mut assembly = Assembly::default();
            assembly.add(reply(10, groups(0, 1, None)?)?)?;
            let mut other = json!(reply(10, grants())?);
            other[field] = value;
            assert!(assembly.add(serde_json::from_value(other)?).is_err());
        }
        let mut unbound = reply(10, grants())?;
        unbound.snapshot = None;
        assert!(Assembly::default().add(unbound).is_err());
        assert!(
            Assembly::default()
                .add(reply(10, json!({"kind": "protected"}))?)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn an_expired_or_empty_view_is_refused() -> TestResult {
        let mut assembly = Assembly::default();
        assembly.add(reply(10, grants())?)?;
        assert!(assembly.finish(at(100)?).is_err());
        assert!(Assembly::default().finish(at(0)?).is_err());
        Ok(())
    }

    #[test]
    fn a_section_at_its_listing_limit_is_marked() -> TestResult {
        for (count, limited) in [(255, false), (256, true)] {
            let mut assembly = Assembly::default();
            assembly.add(reply(10, groups(0, count, None)?)?)?;
            assert_eq!(assembly.finish(at(20)?)?.limited, limited);
        }
        Ok(())
    }

    #[test]
    fn differences_come_only_from_the_typed_answers() -> TestResult {
        let row = |member: usize, checks: Option<[&str; 2]>| {
            let mut row = json!({
                "contribution": {
                    "id": ContentDigest::of(format!("answer-{member}").as_bytes()).to_string(),
                    "revision": 3, "work": format!("work:{member}"), "group": "travel",
                    "issuer": "one", "recipient": format!("member-{member}"),
                    "kind": "analysis", "can_cancel": false,
                    "state": if checks.is_some() { "completed" } else { "cancelled" },
                },
                "omitted": checks.is_some(),
            });
            if let Some(checks) = checks {
                row["outcomes"] = json!(checks);
            }
            row
        };
        let comparison = json!({
            "kind": "comparison",
            "comparison": {
                "task": {
                    "issuer": "one", "group": "travel", "kind": "analysis",
                    "brief": "Compare both routes", "criteria": ["Times fit", "Costs fit"],
                },
                "rows": [
                    row(1, Some(["met", "met"])),
                    row(2, Some(["not_met", "unresolved"])),
                    row(3, None),
                ],
                "limited": true,
            },
        });
        let found = ResultComparison::of(reply(10, comparison)?)?;
        assert_eq!(found.disagreements, [0]);
        assert_eq!(found.unresolved, [1]);
        assert_eq!((found.missing, found.rows.len()), (1, 3));
        assert!(found.limited && found.writable && found.critiques.is_empty());
        assert_eq!(found.rows[0].tokens, None);
        assert_eq!((found.checked_at, found.expires_at), (at(10)?, at(100)?));
        assert!(ResultComparison::of(reply(10, grants())?).is_err());
        Ok(())
    }
}

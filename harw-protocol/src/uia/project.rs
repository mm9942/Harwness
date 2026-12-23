//! List and open the conversations of one assistant in projects with their own
//! memory. All IDs are selections and no grant. The channel is not bound to a
//! project: submit, history and live view select the conversation by
//! `thread_id`. A refusal never falls back to the canonical conversation.

use std::{collections::HashSet, num::NonZeroU64};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, AssistantThreadId, DefinitionRef, UiaProtocolError, persona_editor::fresh,
};
use crate::project_memory::{
    MAX_ISOLATED_PROJECTS, PartId, ProjectId, ProjectMemorySettings, ProjectMemoryState,
};

/// In bytes, so that a full list always fits into one review message.
const MAX_LABEL_BYTES: usize = 256;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantProjectAction {
    List {},
    /// Idempotent. The host resolves the part itself.
    Open {
        project_id: ProjectId,
    },
    /// Starts an empty memory and conversation after a delete.
    StartEmpty {
        project_id: ProjectId,
        expected_revision: u64,
    },
}

impl AssistantProjectAction {
    /// Whether the action needs the right to send.
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Open { .. } | Self::StartEmpty { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProjectRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantProjectAction,
}

impl AssistantProjectRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        match &self.action {
            AssistantProjectAction::StartEmpty {
                expected_revision, ..
            } if !(1..u64::MAX).contains(expected_revision) => Err(UiaProtocolError::Project),
            _ => Ok(()),
        }
    }
}

/// One project with its own memory, as the host verified it.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProjectRow {
    pub project_id: ProjectId,
    pub part_id: PartId,
    /// Always the thread of exactly this part.
    pub thread: AssistantThreadId,
    pub label: String,
    pub revision: u64,
    pub state: ProjectMemoryState,
    /// Exactly for an isolated memory the host verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<ProjectMemorySettings>,
}

impl AssistantProjectRow {
    fn valid(&self) -> bool {
        self.thread == AssistantThreadId::for_project(&self.part_id)
            && self.label.len() <= MAX_LABEL_BYTES
            && super::safe_text(&self.label, MAX_LABEL_BYTES)
            && self.revision >= 1
            && self.state != ProjectMemoryState::Ordinary
            && self.settings.is_some() == (self.state == ProjectMemoryState::Isolated)
            && self.settings.is_none_or(|settings| settings.valid())
    }

    /// The usable conversation of the requested project.
    fn opens(&self, project: &ProjectId) -> bool {
        self.valid() && self.project_id == *project && self.state == ProjectMemoryState::Isolated
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantProjectRefusal {
    /// The one answer for unknown and foreign projects.
    Unknown,
    Locked,
    Deleting,
    Deleted,
    Unavailable,
    TooMany,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantProjectResult {
    View {
        rows: Vec<AssistantProjectRow>,
    },
    Opened {
        row: AssistantProjectRow,
    },
    Started {
        row: AssistantProjectRow,
    },
    /// Nothing changed. `revision` is the current one.
    Conflict {
        revision: u64,
    },
    Refused {
        reason: AssistantProjectRefusal,
    },
    /// This device may read but not send here.
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProjectReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    /// Whether this device may send.
    pub writable: bool,
    pub result: AssistantProjectResult,
}

impl AssistantProjectReply {
    pub fn validate_for(&self, request: &AssistantProjectRequest) -> Result<(), UiaProtocolError> {
        use AssistantProjectAction as A;
        use AssistantProjectRefusal as Refusal;
        use AssistantProjectResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || !fresh(self.checked_at, self.expires_at)
        {
            return Err(UiaProtocolError::Project);
        }
        let valid = if request.action.writes() && !self.writable {
            matches!(self.result, R::Protected {})
        } else {
            match (&request.action, &self.result) {
                (A::List {}, R::View { rows }) => {
                    let mut projects = HashSet::new();
                    let mut parts = HashSet::new();
                    rows.len() <= MAX_ISOLATED_PROJECTS
                        && rows.iter().all(|row| {
                            row.valid()
                                && projects.insert(&row.project_id)
                                && parts.insert(&row.part_id)
                        })
                }
                (A::List {}, R::Refused { reason }) => {
                    matches!(reason, Refusal::Unavailable | Refusal::TooMany)
                }
                (A::Open { project_id }, R::Opened { row }) => row.opens(project_id),
                (
                    A::StartEmpty {
                        project_id,
                        expected_revision,
                    },
                    R::Started { row },
                ) => row.opens(project_id) && row.revision > *expected_revision,
                (
                    A::StartEmpty {
                        expected_revision, ..
                    },
                    R::Conflict { revision },
                ) => *revision >= 1 && revision != expected_revision,
                (A::Open { .. } | A::StartEmpty { .. }, R::Refused { .. }) => true,
                _ => false,
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Project)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::{Value, json};

    fn request(action: Value) -> Value {
        json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "action":action
        })
    }

    fn reply(result: Value) -> Value {
        let mut reply = request(Value::Null);
        if let Some(fields) = reply.as_object_mut() {
            fields.remove("action");
        }
        reply["checked_at"] = json!("2026-01-02T10:00:00Z");
        reply["expires_at"] = json!("2026-01-02T10:01:30Z");
        reply["writable"] = json!(true);
        reply["result"] = result;
        reply
    }

    fn read_only(result: Value) -> Value {
        let mut reply = reply(result);
        reply["writable"] = json!(false);
        reply
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantProjectRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantProjectReply = serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    fn list() -> Value {
        request(json!({"kind":"list"}))
    }

    fn open() -> Value {
        request(json!({"kind":"open","project_id":format!("{:032x}", 1)}))
    }

    fn start(expected: u64) -> Value {
        request(
            json!({"kind":"start_empty","project_id":format!("{:032x}", 1),
                       "expected_revision":expected}),
        )
    }

    /// Project and part number `n`.
    fn row(n: usize) -> Value {
        json!({
            "project_id":format!("{n:032x}"), "part_id":format!("{n:064x}"),
            "thread":format!("project-{n:064x}"), "label":"Notes", "revision":3,
            "state":"isolated",
            "settings":{"read_general":false,"include_unknown_origin":false,
                        "read_projects":false,"released":false}
        })
    }

    fn in_state(n: usize, state: &str) -> Value {
        let mut row = row(n);
        row["state"] = json!(state);
        if let Some(fields) = row.as_object_mut() {
            fields.remove("settings");
        }
        row
    }

    fn view(rows: Vec<Value>) -> Value {
        json!({"kind":"view","rows":rows})
    }

    fn with_row(kind: &str, row: Value) -> Value {
        json!({"kind":kind,"row":row})
    }

    fn refused(reason: &str) -> Value {
        json!({"kind":"refused","reason":reason})
    }

    fn conflict(revision: u64) -> Value {
        json!({"kind":"conflict","revision":revision})
    }

    fn protected() -> Value {
        json!({"kind":"protected"})
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        for (sent, answer) in [
            (list(), reply(view(vec![row(1), in_state(2, "locked")]))),
            (open(), reply(with_row("opened", row(1)))),
            (start(2), reply(with_row("started", row(1)))),
            (start(2), reply(conflict(3))),
            (open(), reply(refused("too_many"))),
            (open(), read_only(protected())),
        ] {
            let typed: AssistantProjectRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantProjectReply =
                serde_json::from_value(answer.clone()).map_err(ctx("reply"))?;
            bound.validate_for(&typed).map_err(ctx("valid reply"))?;
            assert_eq!(
                serde_json::to_value(&bound).map_err(ctx("encode reply"))?,
                answer
            );
        }
        Ok(())
    }

    #[test]
    fn unknown_keys_and_the_old_bind_are_refused() {
        let asks = |value: Value| serde_json::from_value::<AssistantProjectRequest>(value).is_ok();
        let answers = |value: Value| serde_json::from_value::<AssistantProjectReply>(value).is_ok();
        for good in [list(), open(), start(2)] {
            assert!(asks(good.clone()));
            let mut top = good.clone();
            top["part_id"] = json!("b2".repeat(32));
            assert!(!asks(top));
            let mut action = good;
            action["action"]["path"] = json!("x");
            assert!(!asks(action));
        }
        let mut old = json!({"project_id":"a1".repeat(16)});
        old["instance"] = list()["instance"].clone();
        assert!(!asks(old));

        assert!(answers(reply(view(vec![row(1)]))));
        let mut top = reply(view(vec![row(1)]));
        top["path"] = json!("x");
        assert!(!answers(top));
        let mut inner = row(1);
        inner["path"] = json!("x");
        assert!(!answers(reply(view(vec![inner]))));
        assert!(answers(reply(protected())));
        let mut empty = protected();
        empty["reason"] = json!("unknown");
        assert!(!answers(reply(empty)));
    }

    #[test]
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        let good = || reply(view(vec![row(1)]));
        assert!(accepts(list(), good())?);
        let mut instance = good();
        instance["instance"]["key"]["instance_id"] = json!("assistant-2");
        assert!(!accepts(list(), instance)?);
        let mut epoch = good();
        epoch["instance"]["coordinator"]["epoch"] = json!(2);
        assert!(!accepts(list(), epoch)?);
        let mut definition = good();
        definition["definition"]["digest"] = json!("ac".repeat(32));
        assert!(!accepts(list(), definition)?);
        for (field, value) in [
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
            ("expires_at", json!("2026-01-02T10:00:00Z")),
        ] {
            let mut other = good();
            other[field] = value;
            assert!(!accepts(list(), other)?, "{field}");
        }
        Ok(())
    }

    #[test]
    fn a_row_is_complete_and_names_its_own_thread() -> TestResult {
        let shown = |row: Value| accepts(list(), reply(view(vec![row])));
        assert!(shown(row(1))?);
        for state in ["locked", "deleting", "deleted", "unavailable", "later"] {
            assert!(shown(in_state(1, state))?, "{state}");
        }
        assert!(!shown(in_state(1, "ordinary"))?);
        assert!(!shown(in_state(1, "isolated"))?);
        let mut locked = row(1);
        locked["state"] = json!("locked");
        assert!(!shown(locked)?);
        let mut origin = row(1);
        origin["settings"]["include_unknown_origin"] = json!(true);
        assert!(!shown(origin)?);
        for (field, value) in [
            ("thread", row(2)["thread"].clone()),
            ("thread", json!("thread-1")),
            ("label", json!("two\nlines")),
            ("label", json!("")),
            ("label", json!("\u{e4}".repeat(129))),
            ("revision", json!(0)),
        ] {
            let mut wrong = row(1);
            wrong[field] = value;
            assert!(!shown(wrong)?, "{field}");
        }
        Ok(())
    }

    #[test]
    fn a_list_is_unique_and_bounded() -> TestResult {
        let shown = |rows: Vec<Value>| accepts(list(), reply(view(rows)));
        assert!(shown(Vec::new())?);
        assert!(shown((1..=64).map(row).collect())?);
        assert!(!shown((1..=65).map(row).collect())?);
        let mut project = row(2);
        project["project_id"] = row(1)["project_id"].clone();
        assert!(!shown(vec![row(1), project])?);
        let mut part = row(1);
        part["project_id"] = row(2)["project_id"].clone();
        assert!(!shown(vec![row(1), part])?);
        assert!(accepts(list(), read_only(view(vec![row(1)])))?);
        for (reason, valid) in [
            ("unavailable", true),
            ("too_many", true),
            ("unknown", false),
            ("locked", false),
            ("deleting", false),
            ("deleted", false),
        ] {
            assert_eq!(accepts(list(), reply(refused(reason)))?, valid, "{reason}");
        }
        Ok(())
    }

    #[test]
    fn only_a_writable_reply_opens_or_starts() -> TestResult {
        for (action, results) in [
            (
                open(),
                vec![with_row("opened", row(1)), refused("unavailable")],
            ),
            (
                start(2),
                vec![with_row("started", row(1)), conflict(3), refused("locked")],
            ),
        ] {
            for result in results {
                assert!(accepts(action.clone(), reply(result.clone()))?);
                assert!(!accepts(action.clone(), read_only(result))?);
            }
            assert!(accepts(action.clone(), read_only(protected()))?);
            assert!(!accepts(action, reply(protected()))?);
        }
        assert!(!accepts(list(), read_only(protected()))?);
        assert!(!accepts(list(), reply(protected()))?);
        Ok(())
    }

    #[test]
    fn a_result_fits_exactly_its_action() -> TestResult {
        // Another project, or a project without a usable memory.
        for wrong in [row(2), in_state(1, "locked"), in_state(1, "deleted")] {
            assert!(!accepts(open(), reply(with_row("opened", wrong.clone())))?);
            assert!(!accepts(start(2), reply(with_row("started", wrong)))?);
        }
        assert!(!accepts(open(), reply(with_row("started", row(1))))?);
        assert!(!accepts(start(2), reply(with_row("opened", row(1))))?);
        assert!(!accepts(open(), reply(view(vec![row(1)])))?);
        assert!(!accepts(list(), reply(with_row("opened", row(1))))?);
        assert!(!accepts(open(), reply(conflict(3)))?);
        assert!(!accepts(list(), reply(conflict(3)))?);
        // The row has revision 3.
        assert!(!accepts(start(3), reply(with_row("started", row(1))))?);
        assert!(!accepts(start(2), reply(conflict(2)))?);
        assert!(!accepts(start(2), reply(conflict(0)))?);
        for expected in [0, u64::MAX] {
            let request: AssistantProjectRequest =
                serde_json::from_value(start(expected)).map_err(ctx("request"))?;
            assert_eq!(request.validate(), Err(UiaProtocolError::Project));
        }
        Ok(())
    }

    #[test]
    fn a_full_list_fits_into_one_review_message() -> TestResult {
        let rows = (1..=64).map(|n| {
            let mut row = row(n);
            row["label"] = json!("\"".repeat(MAX_LABEL_BYTES));
            row["revision"] = json!(u64::MAX);
            row
        });
        let full = reply(view(rows.collect()));
        assert!(accepts(list(), full.clone())?);
        let bytes = serde_json::to_vec(&full).map_err(ctx("encode"))?;
        assert!(bytes.len() < crate::channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES);
        Ok(())
    }
}

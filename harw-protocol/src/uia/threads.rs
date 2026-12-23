//! Additional named conversations of one assistant. No message, transcript,
//! session, path or authority can cross this boundary. A thread ID is a
//! selection and never a grant. A missing ID always means the canonical
//! conversation. A page can be short, because the carrier limits its bytes.

use std::num::NonZeroU64;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError, is_safe_display_name, opaque_token,
    persona_editor::{fresh, page, token},
    submit_wire::valid_request_id,
};
use crate::project_memory::PartId;

pub const ASSISTANT_THREADS_PAGE: usize = 32;
const MAX_THREADS: u16 = 256;
const MAX_THREAD_ID_BYTES: usize = 96;
const PROJECT_PREFIX: &str = "project-";

/// Stable identifier assigned by the host. The name is presentation.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct AssistantThreadId(String);

impl AssistantThreadId {
    pub fn parse(value: &str) -> Result<Self, UiaProtocolError> {
        Self::try_from(value.to_owned())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The conversation of one isolated project part. As every thread ID it is
    /// a selection and never a grant.
    #[must_use]
    pub fn for_project(part: &PartId) -> Self {
        Self(format!("{PROJECT_PREFIX}{}", part.as_str()))
    }

    /// Only the exact form that [`Self::for_project`] writes.
    #[must_use]
    pub fn project_part(&self) -> Option<PartId> {
        PartId::parse(self.0.strip_prefix(PROJECT_PREFIX)?).ok()
    }
}

impl TryFrom<String> for AssistantThreadId {
    type Error = UiaProtocolError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() > MAX_THREAD_ID_BYTES || !opaque_token(&value) {
            return Err(UiaProtocolError::Capabilities);
        }
        Ok(Self(value))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantThreadRow {
    /// None is the canonical conversation. It has no name of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<AssistantThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub revision: u64,
    /// None means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<Timestamp>,
    /// None means that no message time is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_at: Option<Timestamp>,
    pub archived: bool,
}

impl AssistantThreadRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.created_at.is_none_or(|time| time <= checked_at)
            && self.last_message_at.is_none_or(|time| time <= checked_at)
            && match (&self.thread, &self.name) {
                (None, None) => !self.archived,
                (Some(_), Some(name)) => is_safe_display_name(name) && self.revision >= 1,
                _ => false,
            }
    }
}

/// `expected` is the revision of this one thread.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantThreadChange {
    Create {
        name: String,
    },
    Rename {
        thread: AssistantThreadId,
        expected: u64,
        name: String,
    },
    /// Archiving hides a conversation and deletes nothing.
    SetArchived {
        thread: AssistantThreadId,
        expected: u64,
        archived: bool,
    },
}

impl AssistantThreadChange {
    fn valid(&self) -> bool {
        match self {
            Self::Create { name } => is_safe_display_name(name),
            Self::Rename { expected, name, .. } => {
                (1..u64::MAX).contains(expected) && is_safe_display_name(name)
            }
            Self::SetArchived { expected, .. } => (1..u64::MAX).contains(expected),
        }
    }

    /// Whether the row is the outcome of this change. A replay can show a
    /// later state of the same thread.
    fn produced(&self, row: &AssistantThreadRow, replayed: bool) -> bool {
        let (thread, revision, requested) = match self {
            Self::Create { name } => (None, 1, !row.archived && row.name.as_ref() == Some(name)),
            Self::Rename {
                thread,
                expected,
                name,
            } => (Some(thread), expected + 1, row.name.as_ref() == Some(name)),
            Self::SetArchived {
                thread,
                expected,
                archived,
            } => (Some(thread), expected + 1, row.archived == *archived),
        };
        row.thread
            .as_ref()
            .is_some_and(|found| thread.is_none_or(|thread| thread == found))
            && ((row.revision == revision && requested) || (replayed && row.revision > revision))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantThreadsAction {
    /// Later pages need the list revision of the first page.
    List {
        archived: bool,
        offset: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<u64>,
    },
    Preview {
        change: AssistantThreadChange,
    },
    Apply {
        change: AssistantThreadChange,
        review: String,
        review_until: Timestamp,
        request_id: String,
    },
    /// The one write without a review. It is idempotent, moves only the
    /// pointer of this device and changes no conversation.
    Select {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<AssistantThreadId>,
    },
}

impl AssistantThreadsAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. } | Self::Select { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantThreadsRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantThreadsAction,
}

impl AssistantThreadsRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantThreadsAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            A::List {
                offset, expected, ..
            } => *offset < MAX_THREADS && (*offset == 0 || expected.is_some()),
            A::Preview { change } => change.valid(),
            A::Apply {
                change,
                review,
                request_id,
                ..
            } => change.valid() && token(review) && valid_request_id(request_id),
            A::Select { .. } => true,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantThreadRefusal {
    TooMany,
    Unknown,
    Archived,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantThreadsResult {
    View {
        rows: Vec<AssistantThreadRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
        /// Last selection of this device. None is the canonical conversation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active: Option<AssistantThreadId>,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        row: AssistantThreadRow,
        /// The host found the stored outcome of this request ID and did not
        /// act again.
        replayed: bool,
    },
    Selected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<AssistantThreadId>,
    },
    Refused {
        reason: AssistantThreadRefusal,
    },
    Conflict {},
    /// This device may read but not write here.
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantThreadsReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Revision of the whole list.
    pub revision: u64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantThreadsResult,
}

impl AssistantThreadsReply {
    pub fn validate_for(&self, request: &AssistantThreadsRequest) -> Result<(), UiaProtocolError> {
        use AssistantThreadsAction as A;
        use AssistantThreadsResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || !fresh(self.checked_at, self.expires_at)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::List {
                    archived,
                    offset,
                    expected,
                },
                R::View {
                    rows, next_offset, ..
                },
            ) => {
                expected.is_none_or(|expected| expected == self.revision)
                    && page(
                        *offset,
                        rows.len(),
                        *next_offset,
                        ASSISTANT_THREADS_PAGE,
                        MAX_THREADS,
                    )
                    && (*offset != 0 || !rows.is_empty())
                    && rows.iter().enumerate().all(|(i, row)| {
                        row.valid(self.checked_at)
                            && row.thread.is_none() == (*offset == 0 && i == 0)
                            && (*archived || !row.archived)
                            && !rows[..i].iter().any(|other| other.thread == row.thread)
                    })
            }
            (A::List { expected, .. }, R::Conflict {}) => {
                expected.is_some_and(|expected| expected != self.revision)
            }
            (
                A::Preview { .. },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                self.writable
                    && token(review)
                    && fresh(self.checked_at, *review_until)
                    && *review_until <= self.expires_at
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { row, replayed },
            ) => {
                self.writable
                    && row.valid(self.checked_at)
                    && change.produced(row, *replayed)
                    && (*replayed || fresh(self.checked_at, *review_until))
            }
            (A::Select { thread }, R::Selected { thread: selected }) => thread == selected,
            (A::Preview { .. } | A::Apply { .. }, R::Conflict {}) => true,
            (
                A::Preview { .. } | A::Apply { .. } | A::Select { .. },
                R::Refused { .. } | R::Protected {},
            ) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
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
        reply["revision"] = json!(9);
        reply["checked_at"] = json!("2026-01-02T10:00:00Z");
        reply["expires_at"] = json!("2026-01-02T10:01:30Z");
        reply["writable"] = json!(true);
        reply["result"] = result;
        reply
    }

    fn valid(request: Value) -> TestResult<bool> {
        let request: AssistantThreadsRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        Ok(request.validate().is_ok())
    }

    fn accepts(request: Value, reply: Value) -> TestResult<bool> {
        let request: AssistantThreadsRequest =
            serde_json::from_value(request).map_err(ctx("request"))?;
        let reply: AssistantThreadsReply = serde_json::from_value(reply).map_err(ctx("reply"))?;
        Ok(reply.validate_for(&request).is_ok())
    }

    fn list(offset: u16, expected: Option<u64>) -> Value {
        let mut action = json!({"kind":"list","archived":false,"offset":offset});
        if let Some(expected) = expected {
            action["expected"] = json!(expected);
        }
        request(action)
    }

    fn canonical() -> Value {
        json!({"revision":0,"archived":false})
    }

    fn named(id: &str, name: &str, revision: u64) -> Value {
        json!({"thread":id,"name":name,"revision":revision,"archived":false})
    }

    fn view(rows: Vec<Value>, next: Option<u16>) -> Value {
        let mut view = json!({"kind":"view","rows":rows});
        if let Some(next) = next {
            view["next_offset"] = json!(next);
        }
        view
    }

    fn create() -> Value {
        json!({"kind":"create","name":"Garden"})
    }

    fn rename(expected: u64) -> Value {
        json!({"kind":"rename","thread":"thread-1","expected":expected,"name":"Garden"})
    }

    fn apply(change: Value) -> Value {
        request(json!({
            "kind":"apply","change":change,"review":"cd".repeat(32),
            "review_until":"2026-01-02T10:01:00Z","request_id":"request-1"
        }))
    }

    fn applied(row: Value, replayed: bool) -> Value {
        reply(json!({"kind":"applied","row":row,"replayed":replayed}))
    }

    #[test]
    fn messages_round_trip_with_their_exact_bytes() -> TestResult {
        let mut dated = named("thread-1", "Garden", 2);
        dated["created_at"] = json!("2026-01-01T10:00:00Z");
        dated["last_message_at"] = json!("2026-01-02T10:00:00Z");
        let mut shown = view(vec![canonical(), dated], Some(2));
        shown["active"] = json!("thread-1");
        for (sent, answer) in [
            (list(0, None), reply(shown)),
            (
                request(json!({"kind":"preview","change":create()})),
                reply(json!({"kind":"review","review":"cd".repeat(32),
                             "review_until":"2026-01-02T10:01:00Z"})),
            ),
            (
                apply(create()),
                applied(named("thread-2", "Garden", 1), false),
            ),
            (
                request(json!({"kind":"select","thread":"thread-1"})),
                reply(json!({"kind":"selected","thread":"thread-1"})),
            ),
            (
                request(json!({"kind":"select"})),
                reply(json!({"kind":"selected"})),
            ),
            (
                apply(
                    json!({"kind":"set_archived","thread":"thread-1","expected":1,
                             "archived":true}),
                ),
                reply(json!({"kind":"refused","reason":"unknown"})),
            ),
        ] {
            let typed: AssistantThreadsRequest =
                serde_json::from_value(sent.clone()).map_err(ctx("request"))?;
            assert_eq!(
                serde_json::to_value(&typed).map_err(ctx("encode request"))?,
                sent
            );
            let bound: AssistantThreadsReply =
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
    fn a_reply_is_bound_to_its_exact_selection_and_time() -> TestResult {
        let good = || reply(view(vec![canonical()], None));
        assert!(accepts(list(0, None), good())?);
        let mut foreign = good();
        foreign["instance"]["key"]["scope"]["user_id"] = json!("other");
        assert!(!accepts(list(0, None), foreign)?);
        let mut definition = good();
        definition["definition"]["digest"] = json!("ac".repeat(32));
        assert!(!accepts(list(0, None), definition)?);
        for (field, value) in [
            ("config_revision", json!(6)),
            ("grant_revision", json!(3)),
            ("expires_at", json!("2026-01-02T10:01:31Z")),
        ] {
            let mut other = good();
            other[field] = value;
            assert!(!accepts(list(0, None), other)?);
        }
        Ok(())
    }

    #[test]
    fn unknown_keys_are_refused_even_in_an_empty_variant() {
        let decoded =
            |value: Value| serde_json::from_value::<AssistantThreadsRequest>(value).is_ok();
        assert!(decoded(apply(create())));
        let mut top = apply(create());
        top["actor"] = json!("owner");
        assert!(!decoded(top));
        let mut action = apply(create());
        action["action"]["session"] = json!("x");
        assert!(!decoded(action));
        let mut change = apply(create());
        change["action"]["change"]["text"] = json!("x");
        assert!(!decoded(change));
        assert!(
            serde_json::from_value::<AssistantThreadsReply>(reply(
                json!({"kind":"conflict","revision":4})
            ))
            .is_err()
        );
    }

    #[test]
    fn an_apply_needs_an_exact_review_and_request_id() -> TestResult {
        assert!(valid(apply(create()))?);
        assert!(valid(apply(rename(1)))?);
        assert!(!valid(apply(rename(0)))?);
        assert!(!valid(apply(rename(u64::MAX)))?);
        for (field, value) in [
            ("review", json!("cd".repeat(33))),
            ("request_id", json!("")),
        ] {
            let mut wrong = apply(create());
            wrong["action"][field] = value;
            assert!(!valid(wrong)?);
        }
        let mut missing = apply(create());
        if let Some(action) = missing["action"].as_object_mut() {
            action.remove("request_id");
        }
        assert!(serde_json::from_value::<AssistantThreadsRequest>(missing).is_err());
        let mut name = create();
        name["name"] = json!("two\nlines");
        assert!(!valid(apply(name))?);
        Ok(())
    }

    #[test]
    fn a_change_moves_exactly_one_thread_by_one_revision() -> TestResult {
        let row = |revision: u64| named("thread-1", "Garden", revision);
        assert!(accepts(apply(rename(4)), applied(row(5), false))?);
        assert!(!accepts(apply(rename(4)), applied(row(6), false))?);
        assert!(!accepts(apply(rename(4)), applied(row(4), true))?);
        assert!(!accepts(
            apply(rename(4)),
            applied(named("thread-1", "Other", 5), false)
        )?);
        assert!(!accepts(
            apply(rename(4)),
            applied(named("thread-2", "Garden", 5), false)
        )?);
        // A later rename does not hide the outcome of the first request.
        assert!(accepts(
            apply(rename(4)),
            applied(named("thread-1", "Other", 7), true)
        )?);
        let archive = json!({"kind":"set_archived","thread":"thread-1","expected":4,
                             "archived":true});
        assert!(!accepts(apply(archive.clone()), applied(row(5), false))?);
        let mut archived = row(5);
        archived["archived"] = json!(true);
        assert!(accepts(apply(archive), applied(archived, false))?);

        assert!(!accepts(apply(create()), applied(row(2), false))?);
        assert!(accepts(apply(create()), applied(row(2), true))?);
        assert!(!accepts(apply(create()), applied(canonical(), false))?);
        let mut stale = apply(create());
        stale["action"]["review_until"] = json!("2026-01-02T09:59:00Z");
        assert!(!accepts(stale.clone(), applied(row(1), false))?);
        assert!(accepts(stale, applied(row(1), true))?);
        Ok(())
    }

    #[test]
    fn the_canonical_conversation_is_first_and_only_on_the_first_page() -> TestResult {
        let first = |rows: Vec<Value>| reply(view(rows, None));
        let row = named("thread-1", "Garden", 1);
        assert!(accepts(
            list(0, None),
            first(vec![canonical(), row.clone()])
        )?);
        for wrong in [
            vec![],
            vec![row.clone()],
            vec![row.clone(), canonical()],
            vec![canonical(), canonical()],
            vec![canonical(), row.clone(), row.clone()],
        ] {
            assert!(!accepts(list(0, None), first(wrong))?);
        }
        let mut name = canonical();
        name["name"] = json!("Main");
        assert!(!accepts(list(0, None), first(vec![name]))?);
        let mut archived = canonical();
        archived["archived"] = json!(true);
        assert!(!accepts(list(0, None), first(vec![archived]))?);
        let mut unnamed = row.clone();
        if let Some(fields) = unnamed.as_object_mut() {
            fields.remove("name");
        }
        assert!(!accepts(list(0, None), first(vec![canonical(), unnamed]))?);
        let mut hidden = row.clone();
        hidden["archived"] = json!(true);
        assert!(!accepts(
            list(0, None),
            first(vec![canonical(), hidden.clone()])
        )?);
        let mut all = list(0, None);
        all["action"]["archived"] = json!(true);
        assert!(accepts(all, first(vec![canonical(), hidden]))?);
        assert!(accepts(list(32, Some(9)), first(vec![row]))?);
        assert!(!accepts(list(32, Some(9)), first(vec![canonical()]))?);
        Ok(())
    }

    #[test]
    fn pages_are_bounded_and_follow_one_list_revision() -> TestResult {
        let rows = |count: usize| {
            let mut rows = vec![canonical()];
            rows.extend((1..count).map(|i| named(&format!("thread-{i}"), "Garden", 1)));
            rows
        };
        assert!(accepts(list(0, None), reply(view(rows(32), Some(32))))?);
        assert!(!accepts(list(0, None), reply(view(rows(33), None)))?);
        assert!(!valid(list(32, None))?);
        assert!(!valid(list(MAX_THREADS, Some(9)))?);
        let conflict = || reply(json!({"kind":"conflict"}));
        assert!(accepts(list(32, Some(8)), conflict())?);
        assert!(!accepts(list(32, Some(9)), conflict())?);
        assert!(!accepts(list(0, None), conflict())?);
        assert!(!accepts(
            list(32, Some(8)),
            reply(view(vec![named("thread-1", "Garden", 1)], None))
        )?);
        Ok(())
    }

    #[test]
    fn a_selection_confirms_exactly_the_requested_thread() -> TestResult {
        let select = request(json!({"kind":"select","thread":"thread-1"}));
        assert!(!accepts(select.clone(), reply(json!({"kind":"selected"})))?);
        assert!(!accepts(
            request(json!({"kind":"select"})),
            reply(json!({"kind":"selected","thread":"thread-1"}))
        )?);
        assert!(accepts(select, reply(json!({"kind":"protected"})))?);
        assert!(AssistantThreadId::parse("thread_1").is_ok());
        for wrong in ["", "a/b", "a.b"] {
            assert!(AssistantThreadId::parse(wrong).is_err());
        }
        assert!(AssistantThreadId::parse(&"a".repeat(97)).is_err());
        Ok(())
    }

    #[test]
    fn a_project_thread_names_exactly_its_part() -> TestResult {
        let hex = "b2".repeat(32);
        let part = PartId::parse(&hex).map_err(ctx("part"))?;
        let thread = AssistantThreadId::for_project(&part);
        assert_eq!(thread.as_str(), format!("project-{hex}"));
        assert!(thread.as_str().len() <= MAX_THREAD_ID_BYTES);
        let wire = serde_json::to_value(&thread).map_err(ctx("encode"))?;
        assert_eq!(wire, json!(format!("project-{hex}")));
        let back: AssistantThreadId = serde_json::from_value(wire).map_err(ctx("decode"))?;
        assert_eq!(back, thread);
        assert_eq!(back.project_part(), Some(part));
        Ok(())
    }

    #[test]
    fn a_near_miss_is_an_ordinary_thread() -> TestResult {
        let hex = "b2".repeat(32);
        for other in [
            format!("project-{}", &hex[1..]),
            format!("project-{hex}b"),
            format!("project-B{}", &hex[1..]),
            format!("Project-{hex}"),
            format!("project_{hex}"),
            format!("project-{hex}-1"),
            hex.clone(),
            format!("thread-{}", "a1".repeat(16)),
        ] {
            let thread = AssistantThreadId::parse(&other).map_err(ctx("thread"))?;
            assert_eq!(thread.project_part(), None, "{other}");
        }
        Ok(())
    }
}

//! Durable notices of one assistant for its owner: requested reminders,
//! research, watches, approvals and security. Text crosses only for a source
//! that is still authorized. No address, transcript or answer to an approval
//! enters this channel, and the chat read marker is separate.

use std::{collections::HashSet, num::NonZeroU64};

use harw_types::ItemId;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, MAX_CURSOR_BYTES, UiaProtocolError, activity_work_id,
    approvals, opaque_token,
    submit_wire::valid_item,
    work_list::work_handle,
    workbench::{id_valid, text_valid},
};

pub const ASSISTANT_NOTICES_PAGE: u8 = 20;
pub const ASSISTANT_NOTICE_TEXT_BYTES: usize = 4096;
/// Titles, texts and web sources of one page together. JSON escaping can
/// double them, and the whole message stays within the review limit.
pub const ASSISTANT_NOTICES_PAGE_TEXT_BYTES: usize = 16 * 1024;
const MAX_ID_BYTES: usize = 128;
const MAX_LABEL_BYTES: usize = 256;
const MAX_URL_BYTES: usize = 2048;
const REVIEW_SECS: i64 = 90;

// Bounds shared by the sibling kinds that page, preview or show private text.

pub(super) fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

pub(super) fn token(value: &str) -> bool {
    value.len() == 64 && lower_hex(value)
}

pub(super) fn cursor(value: &str) -> bool {
    value.len() <= MAX_CURSOR_BYTES && opaque_token(value)
}

pub(super) fn label(text: &str) -> bool {
    !text.is_empty() && text.trim() == text && text_valid(text, MAX_LABEL_BYTES, false)
}

pub(super) fn body(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text_valid(text, max, true)
}

pub(super) fn zone(name: &str) -> bool {
    (1..=96).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'+' | b'-'))
}

/// A link for display. Neither side fetches it because of this check.
pub(super) fn web_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    url.len() <= MAX_URL_BYTES
        && url
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'<' | b'>' | b'\\' | b'`'))
        && !authority.is_empty()
        && !authority.contains('@')
}

pub(super) fn reviewable(until: Timestamp, checked_at: Timestamp, expires_at: Timestamp) -> bool {
    checked_at < until
        && until <= expires_at
        && until.duration_since(checked_at) <= SignedDuration::from_secs(REVIEW_SECS)
}

/// A short page can still have a successor, because a text bound may cut it.
pub(super) fn page(rows: usize, limit: usize, after: Option<&str>, next: Option<&str>) -> bool {
    rows <= limit && next.is_none_or(|next| rows > 0 && cursor(next) && after != Some(next))
}

pub(super) fn unique<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantNoticeKind {
    Reminder,
    Research,
    Outreach,
    Watch,
    Briefing,
    Proposal,
    Work,
    Approval,
    Security,
}

/// What caused a notice. A reference opens the matching view and grants
/// nothing there.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantNoticeSource {
    Schedule {
        id: String,
    },
    Watch {
        id: String,
    },
    Proposal {
        id: String,
    },
    Incident {
        id: String,
    },
    Work {
        work: String,
        /// None means the attempt was not reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u64>,
    },
    Approval {
        approval_id: String,
    },
    Message {
        item: ItemId,
    },
    Web {
        name: String,
        url: String,
    },
}

impl AssistantNoticeSource {
    /// Whether the reference fits the wire. A writer checks it before storing.
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::Schedule { id } | Self::Watch { id } => id_valid(id),
            Self::Proposal { id } | Self::Incident { id } => {
                id.len() <= MAX_ID_BYTES && opaque_token(id)
            }
            Self::Work { work, .. } => work_handle(work),
            Self::Approval { approval_id } => approvals::approval_id(approval_id),
            Self::Message { item } => valid_item(item),
            Self::Web { name, url } => label(name) && web_url(url),
        }
    }

    fn text_bytes(&self) -> usize {
        match self {
            Self::Web { name, url } => name.len() + url.len(),
            _ => 0,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoticeRow {
    pub id: String,
    /// Revision of the content. Acknowledging does not change it.
    pub revision: u64,
    pub kind: AssistantNoticeKind,
    pub created_at: Timestamp,
    /// None means the notice has no due time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<Timestamp>,
    /// None means no expiry was reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// None means unread on every device of the owner, or never acknowledged
    /// when protected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_at: Option<Timestamp>,
    /// The grant or source was withdrawn, so no content is delivered.
    pub protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Always present unless the notice is protected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// None means the source is unknown or protected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<AssistantNoticeSource>,
}

impl AssistantNoticeRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        notice_id(&self.id)
            && self.revision > 0
            && self.created_at <= checked_at
            && self
                .acknowledged_at
                .is_none_or(|time| (self.created_at..=checked_at).contains(&time))
            && self.expires_at.is_none_or(|time| time > self.created_at)
            && if self.protected {
                self.title.is_none() && self.text.is_none() && self.source.is_none()
            } else {
                self.title.as_deref().is_none_or(label)
                    && self
                        .text
                        .as_deref()
                        .is_some_and(|text| body(text, ASSISTANT_NOTICE_TEXT_BYTES))
                    && self
                        .source
                        .as_ref()
                        .is_none_or(AssistantNoticeSource::valid)
            }
    }

    fn text_bytes(&self) -> usize {
        self.title.as_deref().map_or(0, str::len)
            + self.text.as_deref().map_or(0, str::len)
            + self
                .source
                .as_ref()
                .map_or(0, AssistantNoticeSource::text_bytes)
    }
}

fn notice_id(id: &str) -> bool {
    id.len() <= MAX_ID_BYTES && activity_work_id(id)
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantNoticesAction {
    /// Newest first.
    Page {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        limit: u8,
        #[serde(default)]
        unread_only: bool,
    },
    /// Applies to all devices of the owner. Idempotent, so it needs no preview.
    Acknowledge { id: String, revision: u64 },
}

impl AssistantNoticesAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Acknowledge { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoticesRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtain the local owner's sharing revision on the first page, then bind
    /// it to each further page and acknowledgement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantNoticesAction,
}

impl AssistantNoticesRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantNoticesAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Page { after, limit, .. } => {
                (1..=ASSISTANT_NOTICES_PAGE).contains(limit)
                    && after
                        .as_deref()
                        .is_none_or(|after| self.sharing_revision.is_some() && cursor(after))
            }
            Acknowledge { id, revision } => {
                self.sharing_revision.is_some() && notice_id(id) && (1..u64::MAX).contains(revision)
            }
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantNoticesResult {
    Page {
        rows: Vec<AssistantNoticeRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        /// Readable notices without an acknowledgement in total. Protected ones
        /// are not counted. None means they could not be counted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unread: Option<u32>,
    },
    Acknowledged {
        id: String,
        revision: u64,
        acknowledged_at: Timestamp,
        /// The notice was already acknowledged, possibly on another device.
        replay: bool,
    },
    /// Nothing was changed.
    Conflict {
        id: String,
        /// None means the notice is gone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_revision: Option<u64>,
    },
    Protected {
        id: String,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoticesReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub result: AssistantNoticesResult,
}

impl AssistantNoticesReply {
    pub fn validate_for(&self, request: &AssistantNoticesRequest) -> Result<(), UiaProtocolError> {
        use AssistantNoticesAction as A;
        use AssistantNoticesResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Page {
                    after,
                    limit,
                    unread_only,
                },
                R::Page { rows, next, unread },
            ) => {
                let mut ids = HashSet::new();
                // A protected notice cannot be acknowledged, so it is not open.
                let open = rows
                    .iter()
                    .filter(|row| !row.protected && row.acknowledged_at.is_none())
                    .count();
                page(
                    rows.len(),
                    usize::from(*limit),
                    after.as_deref(),
                    next.as_deref(),
                ) && rows
                    .iter()
                    .all(|row| row.valid(self.checked_at) && ids.insert(row.id.as_str()))
                    && rows.is_sorted_by(|newer, older| newer.created_at >= older.created_at)
                    && (!*unread_only || open == rows.len())
                    && rows
                        .iter()
                        .map(AssistantNoticeRow::text_bytes)
                        .sum::<usize>()
                        <= ASSISTANT_NOTICES_PAGE_TEXT_BYTES
                    && unread
                        .is_none_or(|count| usize::try_from(count).is_ok_and(|count| count >= open))
            }
            (
                A::Acknowledge { id, revision },
                R::Acknowledged {
                    id: found,
                    revision: shown,
                    acknowledged_at,
                    ..
                },
            ) => found == id && shown == revision && *acknowledged_at <= self.checked_at,
            (
                A::Acknowledge { id, revision },
                R::Conflict {
                    id: found,
                    current_revision,
                },
            ) => {
                found == id
                    && current_revision.is_none_or(|current| current > 0 && current != *revision)
            }
            (A::Acknowledge { id, .. }, R::Protected { id: found }) => found == id,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// Fixtures shared by the tests of the kinds that use the bounds above.
#[cfg(test)]
pub(super) mod fixture {
    use super::*;
    use crate::channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    pub fn at(seconds: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::UNIX_EPOCH.checked_add(SignedDuration::from_secs(seconds))?)
    }

    pub fn request(sharing: Option<u64>, action: &impl Serialize) -> Value {
        let mut request = json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "action":action
        });
        if let Some(revision) = sharing {
            request["sharing_revision"] = json!(revision);
        }
        request
    }

    /// The longest valid identity, for the size tests.
    pub fn wide(mut request: Value) -> Value {
        let name = json!("\"".repeat(192));
        request["instance"]["key"] = json!({
            "scope":{
                "issuer":name,"issuer_key_fingerprint":vec![255u8;32],"tenant":name,"user_id":name
            },
            "instance_id":"i".repeat(96)
        });
        request["instance"]["coordinator"] =
            json!({"node":name,"key_fingerprint":vec![255u8;32],"epoch":u64::MAX});
        request["definition"]["id"] = name;
        request["config_revision"] = json!(u64::MAX);
        request
    }

    /// A reply for another selection, revision or an ended grant is refused.
    pub fn bindings(reply: &impl Serialize, accepts: impl Fn(Value) -> bool) -> TestResult {
        let reply = serde_json::to_value(reply)?;
        assert!(accepts(reply.clone()));
        let mut changes = vec![
            ("/instance/key/scope/user_id", json!("other")),
            ("/instance/coordinator/epoch", json!(2)),
            ("/definition/revision", json!(2)),
            ("/config_revision", json!(6)),
            ("/grant_revision", json!(3)),
            ("/expires_at", reply["checked_at"].clone()),
        ];
        if reply["sharing_revision"].is_u64() {
            changes.push(("/sharing_revision", json!(8)));
        }
        for (pointer, value) in changes {
            let mut changed = reply.clone();
            *changed.pointer_mut(pointer).ok_or("missing field")? = value;
            assert!(!accepts(changed), "{pointer}");
        }
        Ok(())
    }

    /// Unknown fields and tags at each named object must not decode.
    pub fn strict<T: Serialize + DeserializeOwned>(value: &T, objects: &[&str]) -> TestResult {
        let value = serde_json::to_value(value)?;
        serde_json::from_value::<T>(value.clone())?;
        for pointer in objects {
            for field in ["actor", "path", "tenant"] {
                let mut injected = value.clone();
                injected
                    .pointer_mut(pointer)
                    .and_then(Value::as_object_mut)
                    .ok_or("missing object")?
                    .insert(field.into(), json!("arbitrary"));
                assert!(
                    serde_json::from_value::<T>(injected).is_err(),
                    "{pointer} {field}"
                );
            }
            let mut altered = value.clone();
            if let Some(kind) = altered.pointer_mut(&format!("{pointer}/kind")) {
                *kind = json!("arbitrary");
                assert!(serde_json::from_value::<T>(altered).is_err(), "{pointer}");
            }
        }
        Ok(())
    }

    pub fn round<T: Serialize + DeserializeOwned + PartialEq>(value: &T) -> TestResult {
        assert!(serde_json::from_str::<T>(&serde_json::to_string(value)?)? == *value);
        Ok(())
    }

    /// Leaves room for the response frame around the message.
    pub fn fits(value: &impl Serialize) -> TestResult {
        assert!(serde_json::to_vec(value)?.len() < MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 1024);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        fixture::{TestResult, at, bindings, fits, request, round, strict, wide},
        *,
    };
    use serde_json::Value;

    fn select(action: AssistantNoticesAction) -> TestResult<AssistantNoticesRequest> {
        Ok(serde_json::from_value(request(Some(7), &action))?)
    }

    fn list(unread_only: bool) -> AssistantNoticesAction {
        AssistantNoticesAction::Page {
            after: None,
            limit: ASSISTANT_NOTICES_PAGE,
            unread_only,
        }
    }

    fn row(id: &str, created: i64) -> TestResult<AssistantNoticeRow> {
        Ok(AssistantNoticeRow {
            id: id.into(),
            revision: 1,
            kind: AssistantNoticeKind::Reminder,
            created_at: at(created)?,
            due_at: None,
            expires_at: None,
            acknowledged_at: None,
            protected: false,
            title: None,
            text: Some("Call back".into()),
            source: Some(AssistantNoticeSource::Schedule { id: "trip".into() }),
        })
    }

    fn reply(
        request: &AssistantNoticesRequest,
        result: AssistantNoticesResult,
    ) -> TestResult<AssistantNoticesReply> {
        Ok(AssistantNoticesReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: at(100)?,
            expires_at: at(1000)?,
            result,
        })
    }

    fn rows_valid(
        request: &AssistantNoticesRequest,
        rows: Vec<AssistantNoticeRow>,
        unread: Option<u32>,
    ) -> TestResult<bool> {
        let result = AssistantNoticesResult::Page {
            rows,
            next: None,
            unread,
        };
        Ok(reply(request, result)?.validate_for(request).is_ok())
    }

    #[test]
    fn a_notice_page_is_bound_ordered_and_free_of_unknown_fields() -> TestResult {
        let request = select(list(false))?;
        let answer = reply(
            &request,
            AssistantNoticesResult::Page {
                rows: vec![row("b", 20)?, row("a", 10)?],
                next: Some("more".into()),
                unread: Some(2),
            },
        )?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action"])?;
        strict(
            &answer,
            &["", "/result", "/result/rows/0", "/result/rows/0/source"],
        )?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantNoticesReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;

        let (newer, older) = (row("b", 20)?, row("a", 10)?);
        assert!(!rows_valid(
            &request,
            vec![older.clone(), newer.clone()],
            None
        )?);
        assert!(!rows_valid(
            &request,
            vec![older.clone(), older.clone()],
            None
        )?);
        assert!(!rows_valid(
            &request,
            vec![newer.clone(), older.clone()],
            Some(1)
        )?);
        let mut hidden = older.clone();
        hidden.protected = true;
        assert!(!rows_valid(&request, vec![hidden.clone()], None)?);
        hidden.title = None;
        hidden.text = None;
        hidden.source = None;
        assert!(rows_valid(&request, vec![hidden.clone()], None)?);
        assert!(rows_valid(&request, vec![hidden.clone()], Some(0))?);
        assert!(!rows_valid(&select(list(true))?, vec![hidden], Some(0))?);
        let mut empty = older.clone();
        empty.text = None;
        assert!(!rows_valid(&request, vec![empty], None)?);

        let mut read = newer.clone();
        read.acknowledged_at = Some(at(50)?);
        assert!(rows_valid(&request, vec![read.clone()], Some(0))?);
        assert!(!rows_valid(&select(list(true))?, vec![read], None)?);

        let mut full = Vec::new();
        for index in 0..5 {
            let mut large = row(&format!("n{index}"), 10)?;
            large.text = Some("a".repeat(ASSISTANT_NOTICE_TEXT_BYTES));
            full.push(large);
        }
        assert!(!rows_valid(&request, full.clone(), None)?);
        full.truncate(4);
        assert!(rows_valid(&request, full, None)?);
        Ok(())
    }

    #[test]
    fn acknowledging_is_repeatable_and_bound_to_one_revision() -> TestResult {
        let request = select(AssistantNoticesAction::Acknowledge {
            id: "a".into(),
            revision: 2,
        })?;
        assert!(request.action.writes());
        let done = |id: &str, revision, replay| -> TestResult<bool> {
            let result = AssistantNoticesResult::Acknowledged {
                id: id.into(),
                revision,
                acknowledged_at: at(50)?,
                replay,
            };
            Ok(reply(&request, result)?.validate_for(&request).is_ok())
        };
        assert!(done("a", 2, false)?);
        assert!(done("a", 2, true)?);
        assert!(!done("b", 2, false)?);
        assert!(!done("a", 3, false)?);
        for (current_revision, valid) in [
            (None, true),
            (Some(3), true),
            (Some(2), false),
            (Some(0), false),
        ] {
            let result = AssistantNoticesResult::Conflict {
                id: "a".into(),
                current_revision,
            };
            let answer = reply(&request, result)?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid);
        }
        assert!(!rows_valid(&request, Vec::new(), None)?);

        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        unbound.action = list(false);
        unbound.validate()?;
        unbound.action = AssistantNoticesAction::Page {
            after: Some("more".into()),
            limit: 1,
            unread_only: false,
        };
        assert!(unbound.validate().is_err());
        Ok(())
    }

    #[test]
    fn web_sources_are_plain_links() {
        assert!(web_url("https://example.org/a?b=c#d"));
        assert!(web_url("http://example.org"));
        for url in [
            "javascript:alert(1)",
            "https://user@example.org/",
            "https://example.org/a b",
            "https:///path",
            "https://example.org/\"",
            "ftp://example.org",
        ] {
            assert!(!web_url(url), "{url}");
        }
    }

    #[test]
    fn a_full_escaped_page_fits_one_message() -> TestResult {
        let request: AssistantNoticesRequest =
            serde_json::from_value(wide(request(Some(7), &list(false))))?;
        let count = usize::from(ASSISTANT_NOTICES_PAGE);
        let bytes = ASSISTANT_NOTICES_PAGE_TEXT_BYTES / count;
        let mut rows = Vec::new();
        for index in 0..count {
            let mut full = row(&format!("{index:0>128}"), 10)?;
            full.due_at = Some(at(20)?);
            full.expires_at = Some(at(900)?);
            full.acknowledged_at = Some(at(30)?);
            full.title = Some("\"".repeat(200));
            full.text = Some("\"\n".repeat((bytes - 200) / 2));
            full.source = Some(AssistantNoticeSource::Approval {
                approval_id: format!("{}@{}", "w".repeat(128), "a".repeat(64)),
            });
            rows.push(full);
        }
        let answer = reply(
            &request,
            AssistantNoticesResult::Page {
                rows,
                next: Some("n".repeat(MAX_CURSOR_BYTES)),
                unread: Some(u32::MAX),
            },
        )?;
        answer.validate_for(&request)?;
        fits(&answer)
    }
}

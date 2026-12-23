//! Opt-in copy of the newest messages for reading without a connection. This
//! only encodes and checks the document. The app switches it on, seals it for
//! this installation and deletes it. A copy is read only and grants nothing.
//! It comes only from a verified newest page and never contains live text,
//! proposals, tools or files.

use super::super::{MobilePersonalUiaMessageRole, MobilePersonalUiaSelection};
use super::MobilePersonalUiaVisit;
use crate::{MobileCore, ServerProfile};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{
        MobilePersonalUiaSettingsStatus as Status, PersonalUiaLane,
        recovery::{device_digest, profile_digest},
        valid_interval,
    },
    harw_protocol::uia::{
        AssistantCapability, AssistantHistoryMessage, AssistantHistoryRole, AssistantInstanceRef,
        AssistantPermissionsRequest, AssistantThreadId, DefinitionRef,
        MAX_ASSISTANT_HISTORY_PAGE_MESSAGES, MAX_ASSISTANT_HISTORY_TEXT_BYTES,
        is_personal_interaction_item_id, is_safe_display_name,
    },
    harw_types::{ContentDigest, ItemId, ThreadId},
    jiff::{SignedDuration, Timestamp},
    serde::{Deserialize, Serialize},
    std::{cmp::Reverse, collections::HashSet, num::NonZeroU64},
};

#[cfg(feature = "onion")]
const VERSION: u8 = 1;
#[cfg(feature = "onion")]
const MAX_CONVERSATIONS: usize = 8;
#[cfg(feature = "onion")]
const MAX_DOCUMENT_BYTES: usize = 512 * 1024;
#[cfg(feature = "onion")]
const MAX_AGE: SignedDuration = SignedDuration::from_hours(7 * 24);
/// A clock set back further than this closes the copy.
#[cfg(feature = "onion")]
const CLOCK_SLACK: SignedDuration = SignedDuration::from_mins(5);

/// Whoever may read the conversation may keep this copy of it.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaTranscriptMessage {
    pub role: MobilePersonalUiaMessageRole,
    pub text: String,
    pub truncated: bool,
    /// Display only.
    pub assistant_initiated: bool,
    /// None means unknown.
    pub recorded_at: Option<String>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaTranscriptConversation {
    /// None is the main conversation.
    pub thread: Option<String>,
    /// None for the main conversation or if the name is not known.
    pub name: Option<String>,
    /// When the page was asked for that these messages come from.
    pub confirmed_at: String,
    pub valid_for_millis: u64,
    pub messages: Vec<MobilePersonalUiaTranscriptMessage>,
}

/// A saved state and never the current one.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaTranscript {
    pub display_name: String,
    /// The main conversation first, then the last confirmed ones.
    pub conversations: Vec<MobilePersonalUiaTranscriptConversation>,
    /// Replaces the saved document because an expired conversation was dropped.
    pub trimmed: Option<Vec<u8>>,
}

/// What the app does with the saved document.
#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaTranscriptStep {
    Keep,
    /// Could not be checked now. The app may ask again.
    Later,
    Write {
        document: Vec<u8>,
    },
    Erase,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Check the saved copy against the current grant and take over the visible
    /// page if it is the newest one of exactly this conversation. A missing
    /// `thread` is the main conversation. The caller must seal the document for
    /// this installation before writing it to disk.
    pub async fn update_transcript(
        &self,
        previous: Option<Vec<u8>>,
        thread: Option<String>,
        name: Option<String>,
    ) -> MobilePersonalUiaTranscriptStep {
        #[cfg(feature = "onion")]
        {
            self.step_transcript(previous, thread, name).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (previous, thread, name);
            MobilePersonalUiaTranscriptStep::Erase
        }
    }
}

#[uniffi::export]
impl MobileCore {
    /// Local inspection only. This never opens a visit or authorizes a request.
    /// None means that the caller deletes the document and shows nothing.
    pub fn open_personal_uia_transcript(
        &self,
        expected_profile: ServerProfile,
        instance_id: String,
        selections: Vec<Arc<MobilePersonalUiaSelection>>,
        document: Vec<u8>,
    ) -> Option<MobilePersonalUiaTranscript> {
        #[cfg(feature = "onion")]
        {
            if self.shared.state().phase == crate::ConnectionPhase::Revoked {
                return None;
            }
            let document = Document::decode(&document)?;
            let binding = &document.binding;
            if binding.profile != profile_digest(&expected_profile).ok()?
                || binding.device != device_digest(&self.local)
                || binding.instance.key.instance_id.as_str() != instance_id
                || !selections.iter().all(|selection| {
                    binding.agrees(
                        selection.profile == expected_profile,
                        selection.recovery_device,
                        &selection.expected,
                        &selection.definition,
                    )
                })
            {
                return None;
            }
            document.open(Timestamp::now())
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, instance_id, selections, document);
            None
        }
    }
}

#[cfg(feature = "onion")]
type Step = MobilePersonalUiaTranscriptStep;

/// Everything a copy belongs to. A change of any part makes it foreign.
#[cfg(feature = "onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    profile: ContentDigest,
    device: ContentDigest,
    instance: AssistantInstanceRef,
    definition: DefinitionRef,
    grant_revision: NonZeroU64,
}

#[cfg(feature = "onion")]
impl Binding {
    fn same(&self, other: &Self) -> bool {
        self.profile == other.profile
            && self.device == other.device
            && self.definition == other.definition
            && self.grant_revision == other.grant_revision
            && same_instance(&self.instance, &other.instance)
    }

    /// A known selection of the same assistant must match this copy. Those of
    /// other assistants say nothing about it.
    fn agrees(
        &self,
        same_profile: bool,
        device: ContentDigest,
        expected: &AssistantInstanceRef,
        definition: &DefinitionRef,
    ) -> bool {
        expected.key.instance_id != self.instance.key.instance_id
            || (same_profile
                && device == self.device
                && definition == &self.definition
                && same_instance(expected, &self.instance))
    }
}

/// The epoch is left out, because a host restart changes it.
#[cfg(feature = "onion")]
fn same_instance(first: &AssistantInstanceRef, second: &AssistantInstanceRef) -> bool {
    first.key == second.key
        && first.coordinator.node == second.coordinator.node
        && first.coordinator.key_fingerprint == second.coordinator.key_fingerprint
}

#[cfg(feature = "onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    /// Never leaves the sealed document.
    id: ItemId,
    role: AssistantHistoryRole,
    text: String,
    truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_at: Option<Timestamp>,
}

#[cfg(feature = "onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Conversation {
    /// None is the main conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<AssistantThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    confirmed_at: Timestamp,
    /// The age limit or the end of the grant, whichever comes first.
    until: Timestamp,
    messages: Vec<Message>,
}

#[cfg(feature = "onion")]
impl Conversation {
    fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        (1..=usize::from(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)).contains(&self.messages.len())
            && self.messages.iter().all(|message| {
                !message.text.is_empty()
                    && message.text.len() <= MAX_ASSISTANT_HISTORY_TEXT_BYTES
                    && ids.insert(&message.id)
            })
            && self
                .name
                .as_deref()
                .is_none_or(|name| self.thread.is_some() && is_safe_display_name(name))
            && self.confirmed_at < self.until
            && self
                .confirmed_at
                .checked_add(MAX_AGE)
                .is_ok_and(|limit| self.until <= limit)
    }

    fn live(&self, now: Timestamp) -> bool {
        now < self.until
            && now
                .checked_add(CLOCK_SLACK)
                .is_ok_and(|limit| self.confirmed_at <= limit)
    }
}

/// The plain content of one sealed file, for one assistant.
#[cfg(feature = "onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    binding: Binding,
    name: String,
    conversations: Vec<Conversation>,
}

#[cfg(feature = "onion")]
impl Document {
    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_DOCUMENT_BYTES {
            return None;
        }
        let document: Self = serde_json::from_slice(bytes).ok()?;
        // Only the exact format emitted by the local encoder is accepted.
        let exact = document.valid()
            && serde_json::to_vec(&document).is_ok_and(|encoded| encoded.as_slice() == bytes);
        exact.then_some(document)
    }

    fn valid(&self) -> bool {
        let mut threads = HashSet::new();
        self.version == VERSION
            && self.binding.instance.validate().is_ok()
            && self.binding.definition.validate().is_ok()
            && is_safe_display_name(&self.name)
            && (1..=MAX_CONVERSATIONS).contains(&self.conversations.len())
            && self.conversations.iter().all(|conversation| {
                threads.insert(conversation.thread.as_ref()) && conversation.valid()
            })
    }

    /// The conversation that was just read is the last one. The others give way
    /// first, the oldest before the newer ones, and then its own oldest messages.
    fn encode(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.conversations.len() <= MAX_CONVERSATIONS {
                let bytes = serde_json::to_vec(&*self).ok()?;
                if bytes.len() <= MAX_DOCUMENT_BYTES {
                    return self.valid().then_some(bytes);
                }
            }
            let (newest, others) = self.conversations.split_last_mut()?;
            let oldest = others
                .iter()
                .enumerate()
                .min_by_key(|(_, conversation)| conversation.confirmed_at)
                .map(|(index, _)| index);
            if let Some(index) = oldest {
                self.conversations.remove(index);
            } else if newest.messages.len() > 1 {
                newest.messages.remove(0);
            } else {
                return None;
            }
        }
    }

    /// None if nothing in it may be shown any more.
    fn open(mut self, now: Timestamp) -> Option<MobilePersonalUiaTranscript> {
        let saved = self.conversations.len();
        self.conversations
            .retain(|conversation| conversation.live(now));
        if self.conversations.is_empty() {
            return None;
        }
        let trimmed = if self.conversations.len() < saved {
            Some(self.encode()?)
        } else {
            None
        };
        self.conversations.sort_by_key(|conversation| {
            (
                conversation.thread.is_some(),
                Reverse(conversation.confirmed_at),
            )
        });
        Some(MobilePersonalUiaTranscript {
            display_name: self.name,
            conversations: self
                .conversations
                .into_iter()
                .map(|conversation| conversation.show(now))
                .collect(),
            trimmed,
        })
    }
}

#[cfg(feature = "onion")]
impl Conversation {
    fn show(self, now: Timestamp) -> MobilePersonalUiaTranscriptConversation {
        MobilePersonalUiaTranscriptConversation {
            thread: self.thread.map(|thread| thread.as_str().to_owned()),
            name: self.name,
            confirmed_at: self.confirmed_at.to_string(),
            valid_for_millis: valid_interval(now, self.until),
            messages: self.messages.into_iter().map(Into::into).collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<Message> for MobilePersonalUiaTranscriptMessage {
    fn from(message: Message) -> Self {
        Self {
            role: match message.role {
                AssistantHistoryRole::User => MobilePersonalUiaMessageRole::User,
                AssistantHistoryRole::Assistant => MobilePersonalUiaMessageRole::Assistant,
            },
            assistant_initiated: message.role == AssistantHistoryRole::Assistant
                && is_personal_interaction_item_id(&message.id),
            text: message.text,
            truncated: message.truncated,
            recorded_at: message.recorded_at.map(|time| time.to_string()),
        }
    }
}

/// A verified newest page as it is in view.
#[cfg(feature = "onion")]
struct Newest<'a> {
    messages: &'a [AssistantHistoryMessage],
    thread: Option<&'a ThreadId>,
    asked_at: Timestamp,
    times: Option<&'a [Timestamp]>,
}

#[cfg(feature = "onion")]
impl Newest<'_> {
    /// None if the page belongs to another conversation than the named one, or
    /// if the grant ended before it. A page without messages is a valid answer.
    fn conversation(
        &self,
        thread: Option<&str>,
        name: Option<String>,
        grant_end: Timestamp,
    ) -> Option<Conversation> {
        let thread = match (self.thread, thread) {
            (None, None) => None,
            (Some(shown), Some(named)) if shown.as_str() == named => {
                Some(AssistantThreadId::parse(named).ok()?)
            }
            _ => return None,
        };
        let until = self.asked_at.checked_add(MAX_AGE).ok()?.min(grant_end);
        if until <= self.asked_at {
            return None;
        }
        let times = self
            .times
            .filter(|times| times.len() == self.messages.len());
        Some(Conversation {
            name: name.filter(|name| thread.is_some() && is_safe_display_name(name)),
            thread,
            confirmed_at: self.asked_at,
            until,
            messages: self
                .messages
                .iter()
                .enumerate()
                .map(|(index, row)| Message {
                    id: row.id.clone(),
                    role: row.role,
                    text: row.text.clone(),
                    truncated: row.truncated,
                    recorded_at: times.and_then(|times| times.get(index)).copied(),
                })
                .collect(),
        })
    }
}

/// None if the conversation may still be read. Only a definite answer ends the
/// copy, a lost connection does not.
#[cfg(feature = "onion")]
fn refusal(rights: Result<&[AssistantCapability], Status>) -> Option<Step> {
    let required = [
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
    ];
    match rights {
        Ok(rights) if required.iter().all(|right| rights.contains(right)) => None,
        Ok(_) | Err(Status::Revoked | Status::Denied | Status::Unsupported) => Some(Step::Erase),
        Err(_) => Some(Step::Later),
    }
}

/// Counted from before the request, so the way of the answer never extends it.
#[cfg(feature = "onion")]
fn grant_end(asked: Timestamp, valid_for_millis: u64) -> Option<Timestamp> {
    let valid = i64::try_from(valid_for_millis).map_or(MAX_AGE, |millis| {
        SignedDuration::from_millis(millis).min(MAX_AGE)
    });
    asked.checked_add(valid).ok()
}

/// The new state of the copy. A page replaces its conversation completely,
/// because a message that the host has deleted must also go here.
#[cfg(feature = "onion")]
fn next_step(
    previous: Option<&[u8]>,
    binding: Binding,
    name: &str,
    page: Option<Conversation>,
    now: Timestamp,
) -> Step {
    let (mut conversations, foreign) = match previous.map(Document::decode) {
        None => (Vec::new(), false),
        Some(Some(saved)) if saved.binding.same(&binding) => (saved.conversations, false),
        Some(_) => (Vec::new(), true),
    };
    let saved = conversations.len();
    conversations.retain(|conversation| conversation.live(now));
    let page = page.filter(|page| page.live(now));
    if page.is_none() && !foreign && conversations.len() == saved {
        return Step::Keep;
    }
    if let Some(page) = page {
        conversations.retain(|conversation| conversation.thread != page.thread);
        if !page.messages.is_empty() {
            conversations.push(page);
        }
    }
    let mut document = Document {
        version: VERSION,
        binding,
        name: name.to_owned(),
        conversations,
    };
    document
        .encode()
        .map_or(Step::Erase, |document| Step::Write { document })
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn step_transcript(
        &self,
        previous: Option<Vec<u8>>,
        thread: Option<String>,
        name: Option<String>,
    ) -> Step {
        if !self.reader.current() {
            return Step::Later;
        }
        if !available(self) {
            return Step::Erase;
        }
        // Only a look at the page in view. It keeps its handles and proofs.
        let notes = self
            .visible_notes
            .lock()
            .ok()
            .and_then(|notes| notes.clone());
        let asked = Timestamp::now();
        let reply = self
            .reader
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
                PersonalUiaLane::Alert,
            )
            .await;
        let rights = match &reply {
            Ok(reply) => Ok(reply.capabilities.as_slice()),
            Err(status) => Err(*status),
        };
        if let Some(step) = refusal(rights) {
            return step;
        }
        let Ok(reply) = reply else {
            return Step::Later;
        };
        if !self.reader.current() {
            return Step::Later;
        }
        let Ok(profile) = profile_digest(&self.reader.profile.profile) else {
            return Step::Erase;
        };
        let binding = Binding {
            profile,
            device: device_digest(&self.reader.local),
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            grant_revision: reply.grant_revision,
        };
        let page = notes.as_deref().and_then(|notes| {
            let newest = Newest {
                messages: &notes.page.messages,
                thread: notes.thread.as_ref(),
                asked_at: notes.newest?,
                times: notes.recorded_at.as_deref(),
            };
            let end = grant_end(asked, valid_interval(reply.checked_at, reply.expires_at))?;
            newest.conversation(thread.as_deref(), name, end)
        });
        next_step(
            previous.as_deref(),
            binding,
            &self.presentation.display_name,
            page,
            Timestamp::now(),
        )
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use serde_json::json;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(hours: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_hours(500_000 + hours)
    }

    fn binding() -> TestResult<Binding> {
        Ok(Binding {
            profile: ContentDigest::of(b"profile"),
            device: ContentDigest::of(b"device"),
            instance: serde_json::from_value(json!({
                "key": {
                    "scope": {
                        "issuer": "fixture",
                        "issuer_key_fingerprint": vec![1; 32],
                        "tenant": "fixture-tenant",
                        "user_id": "fixture-owner",
                    },
                    "instance_id": "fixture-assistant",
                },
                "coordinator": {
                    "node": "fixture",
                    "key_fingerprint": vec![2; 32],
                    "epoch": 1,
                },
            }))?,
            definition: DefinitionRef {
                id: "fixture-definition".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture definition"),
            },
            grant_revision: NonZeroU64::MIN,
        })
    }

    fn next(value: NonZeroU64) -> TestResult<NonZeroU64> {
        Ok(value.checked_add(1).ok_or("next number")?)
    }

    fn message(id: &str, text: &str) -> TestResult<Message> {
        Ok(Message {
            id: ItemId::try_from_str(id)?,
            role: AssistantHistoryRole::Assistant,
            text: text.into(),
            truncated: false,
            recorded_at: None,
        })
    }

    /// Confirmed at this hour and valid for the full age limit.
    fn conversation(thread: Option<&str>, hour: i64, ids: &[&str]) -> TestResult<Conversation> {
        Ok(Conversation {
            thread: thread.map(AssistantThreadId::parse).transpose()?,
            name: thread.map(|thread| format!("Name of {thread}")),
            confirmed_at: at(hour),
            until: at(hour) + MAX_AGE,
            messages: ids
                .iter()
                .map(|id| message(id, "text"))
                .collect::<TestResult<_>>()?,
        })
    }

    fn document(conversations: Vec<Conversation>) -> TestResult<Document> {
        Ok(Document {
            version: VERSION,
            binding: binding()?,
            name: "Fixture".into(),
            conversations,
        })
    }

    fn bytes(conversations: Vec<Conversation>) -> TestResult<Vec<u8>> {
        Ok(serde_json::to_vec(&document(conversations)?)?)
    }

    fn step(previous: Option<&[u8]>, page: Option<Conversation>, hour: i64) -> TestResult<Step> {
        Ok(next_step(previous, binding()?, "Fixture", page, at(hour)))
    }

    fn written(step: Step) -> TestResult<Document> {
        let Step::Write { document } = step else {
            return Err("no copy was written".into());
        };
        Ok(Document::decode(&document).ok_or("the copy is not readable")?)
    }

    fn ids(conversation: &Conversation) -> Vec<&str> {
        conversation
            .messages
            .iter()
            .map(|message| message.id.as_str())
            .collect()
    }

    fn threads(document: &Document) -> Vec<Option<&str>> {
        document
            .conversations
            .iter()
            .map(|conversation| conversation.thread.as_ref().map(AssistantThreadId::as_str))
            .collect()
    }

    /// One change of each part that the binding names, apart from the epoch.
    fn foreign_bindings() -> TestResult<Vec<Binding>> {
        let mut changed = Vec::new();
        for index in 0..7 {
            let mut other = binding()?;
            match index {
                0 => other.profile = ContentDigest::of(b"other profile"),
                1 => other.device = ContentDigest::of(b"other device"),
                2 => {
                    let mut value = serde_json::to_value(&other.instance)?;
                    value["key"]["instance_id"] = json!("other-assistant");
                    other.instance = serde_json::from_value(value)?;
                }
                3 => {
                    let mut value = serde_json::to_value(&other.instance)?;
                    value["coordinator"]["node"] = json!("other");
                    other.instance = serde_json::from_value(value)?;
                }
                4 => other.instance.coordinator.key_fingerprint = [3; 32],
                5 => other.definition.digest = ContentDigest::of(b"other definition"),
                _ => other.grant_revision = next(other.grant_revision)?,
            }
            changed.push(other);
        }
        Ok(changed)
    }

    #[test]
    fn a_change_of_any_bound_part_makes_a_copy_foreign() -> TestResult {
        let saved = bytes(vec![conversation(None, 0, &["a"])?])?;
        for other in foreign_bindings()? {
            assert!(!binding()?.same(&other));
            assert!(matches!(
                next_step(Some(&saved), other, "Fixture", None, at(1)),
                Step::Erase
            ));
        }
        let mut restarted = binding()?;
        restarted.instance.coordinator.epoch = next(restarted.instance.coordinator.epoch)?;
        assert!(binding()?.same(&restarted));
        assert!(matches!(
            next_step(Some(&saved), restarted, "Fixture", None, at(1)),
            Step::Keep
        ));
        Ok(())
    }

    #[test]
    fn a_saved_selection_must_match_the_copy_of_its_assistant() -> TestResult {
        let copy = binding()?;
        let other = binding()?;
        let agrees = |same_profile: bool, other: &Binding| {
            copy.agrees(
                same_profile,
                other.device,
                &other.instance,
                &other.definition,
            )
        };
        assert!(agrees(true, &other) && !agrees(false, &other));
        let changed = foreign_bindings()?;
        for (index, expected) in [(1, false), (2, true), (3, false), (4, false), (5, false)] {
            let other = changed.get(index).ok_or("fixture")?;
            assert!(agrees(true, other) == expected);
        }
        let mut restarted = binding()?;
        restarted.instance.coordinator.epoch = next(restarted.instance.coordinator.epoch)?;
        assert!(agrees(true, &restarted));
        Ok(())
    }

    #[test]
    fn a_ninth_conversation_replaces_the_oldest_other_one() -> TestResult {
        let names = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7"];
        let mut saved = Vec::new();
        for (hour, name) in (10..).zip(names) {
            // The first one is not the oldest.
            let hour = if name == "t3" { 1 } else { hour };
            saved.push(conversation(Some(name), hour, &["a"])?);
        }
        let saved = bytes(saved)?;
        let page = conversation(None, 0, &["b"])?;
        let next = written(step(Some(&saved), Some(page), 20)?)?;
        assert_eq!(next.conversations.len(), MAX_CONVERSATIONS);
        assert!(!threads(&next).contains(&Some("t3")));
        // The new page stays, although it was confirmed before all others.
        assert!(threads(&next).contains(&None));
        Ok(())
    }

    #[test]
    fn a_large_copy_loses_other_conversations_before_new_messages() -> TestResult {
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let filled = |thread, hour, text: &str| -> TestResult<Conversation> {
            let mut filled = conversation(thread, hour, &names)?;
            for message in &mut filled.messages {
                message.text = text.repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES);
            }
            Ok(filled)
        };
        // Each quote takes two bytes in the document.
        let saved = written(step(None, Some(filled(Some("other"), 0, "\"")?), 1)?)?;
        let saved = serde_json::to_vec(&saved)?;
        let next = written(step(Some(&saved), Some(filled(None, 1, "\"")?), 2)?)?;
        assert_eq!(threads(&next), [None]);
        assert!(next.conversations.iter().all(|row| ids(row) == names));
        // And each control character six.
        let next = written(step(None, Some(filled(None, 1, "\u{1}")?), 2)?)?;
        let kept = next
            .conversations
            .first()
            .map(ids)
            .ok_or("no conversation")?;
        assert!(kept.len() < names.len() && names.ends_with(&kept));
        Ok(())
    }

    #[test]
    fn a_document_beyond_a_limit_is_not_read() -> TestResult {
        let nine = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        assert!(Document::decode(&bytes(vec![conversation(None, 0, &nine[..8])?])?).is_some());
        let mut refused = vec![
            Vec::new(),
            vec![conversation(None, 0, &nine)?],
            vec![conversation(None, 0, &[])?],
        ];
        for text in [
            String::new(),
            "x".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES + 1),
        ] {
            let mut changed = conversation(None, 0, &["a"])?;
            changed.messages = vec![message("a", &text)?];
            refused.push(vec![changed]);
        }
        let mut old = conversation(None, 0, &["a"])?;
        old.until += SignedDuration::from_secs(1);
        refused.push(vec![old]);
        let mut ended = conversation(None, 0, &["a"])?;
        ended.until = ended.confirmed_at;
        refused.push(vec![ended]);
        // Only a named conversation has a name.
        let mut named = conversation(None, 0, &["a"])?;
        named.name = Some("Travel".into());
        refused.push(vec![named]);
        let many = nine
            .iter()
            .map(|name| conversation(Some(name), 0, &["a"]))
            .collect::<TestResult<_>>()?;
        refused.push(many);
        for conversations in refused {
            assert!(Document::decode(&bytes(conversations)?).is_none());
        }
        assert!(Document::decode(&[]).is_none());
        assert!(Document::decode(&vec![b' '; MAX_DOCUMENT_BYTES + 1]).is_none());
        Ok(())
    }

    #[test]
    fn age_grant_and_clock_end_a_copy() -> TestResult {
        let saved = |until| -> TestResult<Vec<u8>> {
            let mut saved = conversation(None, 0, &["a"])?;
            saved.until = until;
            bytes(vec![saved])
        };
        let week = saved(at(0) + MAX_AGE)?;
        assert!(matches!(step(Some(&week), None, 167)?, Step::Keep));
        assert!(matches!(step(Some(&week), None, 168)?, Step::Erase));
        // A clock set back further than the slack.
        assert!(matches!(step(Some(&week), None, -1)?, Step::Erase));
        let granted = saved(at(2))?;
        assert!(matches!(step(Some(&granted), None, 1)?, Step::Keep));
        assert!(matches!(step(Some(&granted), None, 2)?, Step::Erase));
        for (hour, shown) in [(-1, false), (0, true), (167, true), (168, false)] {
            let document = Document::decode(&week).ok_or("fixture")?;
            assert!(document.open(at(hour)).is_some() == shown);
        }
        let hour = 60 * 60 * 1000;
        assert_eq!(grant_end(at(0), hour), Some(at(1)));
        assert_eq!(grant_end(at(0), u64::MAX), Some(at(0) + MAX_AGE));
        Ok(())
    }

    #[test]
    fn an_expired_conversation_leaves_the_opened_copy_and_its_file() -> TestResult {
        let saved = document(vec![
            conversation(Some("old"), 0, &["a"])?,
            conversation(Some("later"), 100, &["b"])?,
            conversation(None, 90, &["c"])?,
        ])?;
        let shown = saved.open(at(168)).ok_or("nothing shown")?;
        let order: Vec<_> = shown
            .conversations
            .iter()
            .map(|row| row.thread.as_deref())
            .collect();
        assert_eq!(order, [None, Some("later")]);
        let trimmed = shown.trimmed.ok_or("not replaced")?;
        let trimmed = Document::decode(&trimmed).ok_or("not readable")?;
        assert!(!threads(&trimmed).contains(&Some("old")));
        assert!(
            trimmed
                .open(at(168))
                .is_some_and(|copy| copy.trimmed.is_none())
        );
        Ok(())
    }

    #[test]
    fn without_a_page_a_foreign_or_damaged_copy_is_erased() -> TestResult {
        assert!(matches!(step(None, None, 1)?, Step::Keep));
        assert!(matches!(step(Some(b"damaged"), None, 1)?, Step::Erase));
        let saved = bytes(vec![
            conversation(Some("old"), 0, &["a"])?,
            conversation(None, 100, &["b"])?,
        ])?;
        assert!(matches!(step(Some(&saved), None, 101)?, Step::Keep));
        let pruned = written(step(Some(&saved), None, 200)?)?;
        assert_eq!(threads(&pruned), [None]);
        Ok(())
    }

    #[test]
    fn a_page_replaces_its_conversation_and_never_merges() -> TestResult {
        let saved = bytes(vec![
            conversation(None, 0, &["a", "deleted"])?,
            conversation(Some("travel"), 0, &["c"])?,
        ])?;
        let page = conversation(None, 1, &["b"])?;
        let next = written(step(Some(&saved), Some(page), 2)?)?;
        assert_eq!(threads(&next), [Some("travel"), None]);
        let rows: Vec<_> = next.conversations.iter().map(ids).collect();
        assert_eq!(rows, [vec!["c"], vec!["b"]]);

        let next = serde_json::to_vec(&next)?;
        let empty = conversation(None, 2, &[])?;
        let next = written(step(Some(&next), Some(empty), 3)?)?;
        assert_eq!(threads(&next), [Some("travel")]);
        let next = serde_json::to_vec(&next)?;
        let empty = conversation(Some("travel"), 3, &[])?;
        assert!(matches!(step(Some(&next), Some(empty), 4)?, Step::Erase));
        Ok(())
    }

    #[test]
    fn a_new_grant_starts_without_the_old_conversations() -> TestResult {
        let saved = bytes(vec![
            conversation(None, 0, &["a"])?,
            conversation(Some("travel"), 0, &["b"])?,
        ])?;
        let mut renewed = binding()?;
        renewed.grant_revision = next(renewed.grant_revision)?;
        let page = conversation(None, 1, &["c"])?;
        let next = written(next_step(
            Some(&saved),
            renewed,
            "Fixture",
            Some(page),
            at(2),
        ))?;
        assert_eq!(threads(&next), [None]);
        assert!(!binding()?.same(&next.binding));
        Ok(())
    }

    #[test]
    fn a_changed_document_is_not_read() -> TestResult {
        let saved = bytes(vec![conversation(Some("travel"), 0, &["a"])?])?;
        assert!(Document::decode(&saved).is_some());
        assert!(Document::decode(&saved[..saved.len() - 1]).is_none());
        for added in [b' ', b'}', 0] {
            let mut longer = saved.clone();
            longer.push(added);
            assert!(Document::decode(&longer).is_none());
        }
        let text = std::str::from_utf8(&saved)?;
        for (from, to) in [
            ("{\"version\":1", "{\"extra\":0,\"version\":1"),
            ("{\"version\":1", "{\"version\":2"),
            ("{\"version\":1", "{ \"version\":1"),
            // Serde would also read this as a missing time.
            (
                "\"truncated\":false",
                "\"truncated\":false,\"recorded_at\":null",
            ),
        ] {
            let changed = text.replace(from, to);
            assert!(changed != text);
            assert!(Document::decode(changed.as_bytes()).is_none());
        }
        for twice in [
            vec![conversation(None, 0, &["a", "a"])?],
            vec![
                conversation(None, 0, &["a"])?,
                conversation(None, 1, &["b"])?,
            ],
            vec![
                conversation(Some("travel"), 0, &["a"])?,
                conversation(Some("travel"), 1, &["b"])?,
            ],
        ] {
            assert!(Document::decode(&bytes(twice)?).is_none());
        }
        Ok(())
    }

    #[test]
    fn a_page_is_only_stored_under_its_own_conversation() -> TestResult {
        let messages = [AssistantHistoryMessage {
            id: ItemId::try_from_str("a")?,
            role: AssistantHistoryRole::User,
            text: "text".into(),
            truncated: true,
        }];
        let thread = ThreadId::try_from_str("travel")?;
        let times = [at(-1)];
        let page = |thread, times| Newest {
            messages: &messages,
            thread,
            asked_at: at(0),
            times,
        };
        let main = page(None, Some(times.as_slice()));
        let named = page(Some(&thread), None);
        let name = || Some("Travel".to_owned());
        for (page, asked) in [
            (&main, Some("travel")),
            (&main, Some("")),
            (&named, None),
            (&named, Some("other")),
        ] {
            assert!(page.conversation(asked, name(), at(1)).is_none());
        }
        let stored = main
            .conversation(None, name(), at(1000))
            .ok_or("main conversation")?;
        assert!(stored.thread.is_none() && stored.name.is_none());
        assert!(stored.confirmed_at == at(0) && stored.until == at(0) + MAX_AGE);
        let first = stored.messages.first().ok_or("message")?;
        assert!(first.truncated && first.recorded_at == Some(at(-1)));
        let stored = named
            .conversation(Some("travel"), name(), at(1))
            .ok_or("named conversation")?;
        assert!(stored.name == name() && stored.until == at(1));
        let unsafe_name = Some("Travel\n".to_owned());
        assert!(
            named
                .conversation(Some("travel"), unsafe_name, at(1))
                .is_some_and(|stored| stored.name.is_none())
        );
        // The grant ended before the page.
        assert!(main.conversation(None, None, at(0)).is_none());
        // Times of other rows are no times of these rows.
        let mixed = page(None, Some(&[]));
        assert!(mixed.conversation(None, None, at(1)).is_some_and(|stored| {
            stored
                .messages
                .iter()
                .all(|message| message.recorded_at.is_none())
        }));
        Ok(())
    }

    #[test]
    fn only_a_definite_refusal_erases() {
        use AssistantCapability::{Discover, ReadConversation, SendMessage};
        assert!(refusal(Ok(&[Discover, ReadConversation, SendMessage])).is_none());
        for rights in [&[Discover][..], &[ReadConversation], &[]] {
            assert!(matches!(refusal(Ok(rights)), Some(Step::Erase)));
        }
        for status in [Status::Revoked, Status::Denied, Status::Unsupported] {
            assert!(matches!(refusal(Err(status)), Some(Step::Erase)));
        }
        for status in [Status::Busy, Status::Unavailable, Status::RefreshRequired] {
            assert!(matches!(refusal(Err(status)), Some(Step::Later)));
        }
    }

    #[test]
    fn a_contact_started_by_the_assistant_keeps_its_mark() -> TestResult {
        let opening = format!("uia-opening-v1-{}", "0a".repeat(32));
        let mut user = message(&opening, "text")?;
        user.role = AssistantHistoryRole::User;
        for (row, marked) in [
            (message(&opening, "text")?, true),
            (message("reply", "text")?, false),
            (user, false),
        ] {
            assert!(MobilePersonalUiaTranscriptMessage::from(row).assistant_initiated == marked);
        }
        Ok(())
    }
}

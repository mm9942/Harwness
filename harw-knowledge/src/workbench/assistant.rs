//! Canonical, owner-scoped assistant notes and the research topics beside them.
//!
//! The authenticated host supplies the scope and the encrypted atomic
//! transaction. In particular there is no string-to-assistant conversion in
//! the legacy Markdown scope parser. The global knowledge index, Dream and
//! session pruning therefore never see these items. IDs are data, never paths.
//! Neither a note nor a topic can authorize a trigger, memory promotion or a
//! tool call.

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    KnowledgeError, KnowledgeResult, MAX_NOTE_BYTES, invalid_input,
    topic::{
        Availability, HypothesisUpdate, ResearchTopic, TopicChange, TopicReceipt, TopicRefusal,
        TopicState, Topics,
    },
};

use link::{Link, Target};

pub mod link;

const MAX_NOTES: usize = 512;
const MAX_REVISIONS: usize = 128;

/// Domain-separated digest of the installed owner, instance and canonical
/// session obtained from a verified catalog. This value is not a bearer grant.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssistantScope(ContentDigest);

impl AssistantScope {
    #[must_use]
    pub fn from_catalog_digest(binding: ContentDigest) -> Self {
        Self(binding)
    }
}

/// A working note can only be produced from a verified result by the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Author {
    Owner,
    /// Produced only by a scoped, approved host setup handoff. A copied
    /// title, ID or body cannot stand in for the local bootstrap receipt.
    Setup {
        receipt: ContentDigest,
    },
    Assistant {
        source_work: WorkId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChecklistItem {
    pub text: String,
    pub done: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteContent {
    pub title: Option<String>,
    pub text: String,
    pub tags: Vec<String>,
    pub checklist: Vec<ChecklistItem>,
}

/// On deletion all historical contents are removed in the same mutation.
/// The remaining receipts prevent an old command from recreating the note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRevision {
    pub revision: u64,
    pub at: Timestamp,
    pub author: Author,
    pub content: Option<NoteContent>,
    pub archived: bool,
    pub pinned: bool,
    pub receipt: ContentDigest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub id: WorkId,
    pub created_at: Timestamp,
    pub current: NoteRevision,
    pub history: Vec<NoteRevision>,
    /// Omitted while empty, so that older notebooks load unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRef {
    pub id: WorkId,
    pub revision: u64,
    pub receipt: ContentDigest,
}

impl Note {
    /// Only a live, unarchived exact revision can be a prospective source.
    #[must_use]
    pub fn source(&self) -> Option<NoteRef> {
        (self.current.content.is_some() && !self.current.archived).then(|| NoteRef {
            id: self.id.clone(),
            revision: self.current.revision,
            receipt: self.current.receipt,
        })
    }
}

/// Mutations are constructed from scoped commands. Only create takes the
/// trusted author. Later human edits preserve the original author in history.
#[derive(Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum NoteChange {
    Create {
        author: Author,
        content: NoteContent,
    },
    Replace {
        content: NoteContent,
    },
    Check {
        index: usize,
        done: bool,
    },
    Archive {
        archived: bool,
    },
    Pin {
        pinned: bool,
    },
    /// The host resolves the revision and the pin of the target. They are not
    /// part of the receipt, so a repeated command is still answered after its
    /// target changed.
    Link {
        target: Target,
        basis: bool,
        #[serde(skip)]
        revision: u64,
        #[serde(skip)]
        pin: Option<ContentDigest>,
    },
    Unlink {
        index: usize,
    },
    /// As `Unlink`, for a caller that names the link itself. The host resolves
    /// the position. It is not part of the receipt, so a repeated command is
    /// still answered after the link is gone.
    UnlinkNamed {
        #[serde(skip)]
        index: Option<usize>,
        named: ContentDigest,
    },
    Delete,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct NoteReceipt {
    pub note: NoteRef,
    pub replay: bool,
    pub current_revision: u64,
    pub deleted: bool,
}

/// Everything the owner keeps for one assistant, bound to its scope and
/// committed together.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notebook {
    scope: AssistantScope,
    notes: Vec<Note>,
    /// Omitted while empty, so that older notebooks load unchanged.
    #[serde(default, skip_serializing_if = "Topics::is_empty")]
    topics: Topics,
}

impl Notebook {
    #[must_use]
    pub fn new(scope: AssistantScope) -> Self {
        Self {
            scope,
            notes: Vec::new(),
            topics: Topics::default(),
        }
    }

    #[must_use]
    pub fn belongs_to(&self, scope: AssistantScope) -> bool {
        self.scope == scope
    }

    #[must_use]
    pub fn get(&self, id: &WorkId) -> Option<&Note> {
        self.notes.iter().find(|note| &note.id == id)
    }

    #[must_use]
    pub fn resolve(&self, source: &NoteRef) -> Option<&NoteContent> {
        let note = self.get(&source.id)?;
        if note.source()?.ne(source) {
            return None;
        }
        note.current.content.as_ref()
    }

    /// Search only the selected notebook and only the latest visible revision.
    /// An exact ID takes precedence over pinned text hits so that a caller
    /// can locate an existing create target on the first page. Deleted
    /// history stays invisible and the normal archive filter still applies.
    #[must_use]
    pub fn search(&self, query: &str, include_archived: bool) -> Vec<&Note> {
        let exact_id = query.trim();
        let query = exact_id.to_lowercase();
        let contains = |text: &str| text.to_lowercase().contains(&query);
        let mut results: Vec<_> = self
            .notes
            .iter()
            .filter(|note| {
                (include_archived || !note.current.archived)
                    && note.current.content.as_ref().is_some_and(|content| {
                        note.id.as_str() == exact_id
                            || contains(&content.text)
                            || content.title.as_deref().is_some_and(contains)
                            || content.tags.iter().any(|tag| contains(tag))
                            || content.checklist.iter().any(|item| contains(&item.text))
                    })
            })
            .collect();
        results.sort_by_key(|note| {
            std::cmp::Reverse((
                note.id.as_str() == exact_id,
                note.current.pinned,
                note.current.at,
            ))
        });
        results
    }

    /// The stable note ID and expected revision form the idempotency key.
    /// A replay must match the entire original action, even after later edits.
    pub fn apply(
        &mut self,
        id: &WorkId,
        expected: u64,
        change: NoteChange,
        now: Timestamp,
    ) -> KnowledgeResult<NoteReceipt> {
        if !valid_id(id) {
            return Err(invalid_input("Ungültige Notiz-ID.".into()));
        }
        let receipt = ContentDigest::of(&serde_json::to_vec(&(
            "harw.assistant.note/v1",
            self.scope,
            id,
            expected,
            &change,
        ))?);
        let revision = expected.checked_add(1).ok_or_else(conflict)?;
        let reference = NoteRef {
            id: id.clone(),
            revision,
            receipt,
        };
        let Some(note) = self.notes.iter_mut().find(|note| &note.id == id) else {
            let NoteChange::Create { author, content } = change else {
                return Err(KnowledgeError::ArtifactNotFound(id.as_str().to_owned()));
            };
            if expected != 0 {
                return Err(conflict());
            }
            if self.notes.len() >= MAX_NOTES {
                return Err(invalid_input("Das Notizbuch ist voll.".into()));
            }
            content.validate()?;
            self.notes.push(Note {
                id: id.clone(),
                created_at: now,
                current: NoteRevision {
                    revision,
                    receipt,
                    at: now,
                    author,
                    content: Some(content),
                    archived: false,
                    pinned: false,
                },
                history: Vec::new(),
                links: Vec::new(),
            });
            return Ok(NoteReceipt {
                note: reference,
                replay: false,
                current_revision: revision,
                deleted: false,
            });
        };
        if note
            .history
            .iter()
            .chain([&note.current])
            .any(|row| row.revision == revision && row.receipt == receipt)
        {
            return Ok(NoteReceipt {
                note: reference,
                replay: true,
                current_revision: note.current.revision,
                deleted: note.current.content.is_none(),
            });
        }
        if note.current.revision != expected || note.current.content.is_none() {
            return Err(conflict());
        }
        // Deletion must remain possible when the ordinary edit limit is reached.
        if note.history.len() >= MAX_REVISIONS - 1 && !matches!(change, NoteChange::Delete) {
            return Err(invalid_input(
                "Die Revisionsgrenze der Notiz ist erreicht.".into(),
            ));
        }
        let mut next = NoteRevision {
            revision,
            at: now,
            receipt,
            author: Author::Owner,
            ..note.current.clone()
        };
        match change {
            NoteChange::Create { .. } => return Err(conflict()),
            NoteChange::Replace { content } => {
                content.validate()?;
                next.content = Some(content);
            }
            NoteChange::Pin { pinned } => next.pinned = pinned,
            NoteChange::Archive { archived } => next.archived = archived,
            NoteChange::Check { index, done } => {
                let item = next
                    .content
                    .as_mut()
                    .and_then(|content| content.checklist.get_mut(index))
                    .ok_or_else(|| invalid_input("Unbekannter Listeneintrag.".into()))?;
                item.done = done;
            }
            NoteChange::Link {
                target,
                basis,
                revision,
                pin,
            } => {
                if matches!(&target, Target::Note { id } if id == &note.id) {
                    return Err(invalid_input(
                        "Eine Notiz kann nicht auf sich selbst verweisen.".into(),
                    ));
                }
                link::set(&mut note.links, target, revision, pin, basis)
                    .map_err(|reason| invalid_input(reason.into()))?;
            }
            NoteChange::Unlink { index } => {
                link::remove(&mut note.links, index)
                    .map_err(|reason| invalid_input(reason.into()))?;
            }
            NoteChange::UnlinkNamed { index, .. } => {
                let index = index.ok_or_else(|| invalid_input("Unbekannte Verknüpfung.".into()))?;
                link::remove(&mut note.links, index)
                    .map_err(|reason| invalid_input(reason.into()))?;
            }
            NoteChange::Delete => {
                for row in note.history.iter_mut().chain([&mut note.current]) {
                    row.content = None;
                }
                note.links.clear();
                next.content = None;
                next.archived = false;
                next.pinned = false;
            }
        }
        note.history
            .push(std::mem::replace(&mut note.current, next));
        Ok(NoteReceipt {
            note: reference,
            replay: false,
            current_revision: revision,
            deleted: note.current.content.is_none(),
        })
    }

    #[must_use]
    pub fn topics(&self) -> &Topics {
        &self.topics
    }

    /// Apply one owner change to a research topic. A replay has no effect.
    pub fn change_topic(
        &mut self,
        id: &WorkId,
        expected: u64,
        change: TopicChange,
        now: Timestamp,
    ) -> Result<TopicReceipt, TopicRefusal> {
        self.topics.apply(self.scope, id, expected, change, now)
    }

    /// The topic for a run that was approved on its own. A paused or closed
    /// topic supplies nothing, and a topic never starts or permits a run.
    #[must_use]
    pub fn topic_for_run(&self, id: &WorkId) -> Option<&ResearchTopic> {
        self.topics
            .get(id)
            .filter(|topic| topic.state == TopicState::Active)
    }

    /// Record a status change suggested by the assistant. The status itself
    /// changes only by an owner review.
    pub fn propose_update(
        &mut self,
        topic: &WorkId,
        expected: u64,
        update: HypothesisUpdate,
        now: Timestamp,
    ) -> Result<TopicReceipt, TopicRefusal> {
        self.topics
            .propose(self.scope, topic, expected, update, None, now)
    }

    /// Host-only survey association, included in the proposal receipt.
    /// The digest conveys no authority and cannot change an owner decision.
    pub fn propose_survey_update(
        &mut self,
        topic: &WorkId,
        expected: u64,
        update: HypothesisUpdate,
        source: ContentDigest,
        now: Timestamp,
    ) -> Result<TopicReceipt, TopicRefusal> {
        self.topics
            .propose(self.scope, topic, expected, update, Some(source), now)
    }

    /// Follow withdrawn and removed runs, given by schedule and run ID. The
    /// host calls this before every commit.
    pub fn settle_topic_evidence(
        &mut self,
        now: Timestamp,
        state: impl Fn(&WorkId, &WorkId) -> Availability,
    ) {
        self.topics.settle(now, state, &Default::default());
    }

    /// The encrypted host transaction compares accepted survey origins
    /// before and after edits. Coalesce both kinds of loss in one revision.
    pub fn settle_topic_sources(
        &mut self,
        now: Timestamp,
        state: impl Fn(&WorkId, &WorkId) -> Availability,
        lost_surveys: &std::collections::BTreeSet<ContentDigest>,
    ) {
        self.topics.settle(now, state, lost_surveys);
    }
}

/// The same restricted identifier grammar is used for user-visible schedules.
#[must_use]
pub fn valid_id(id: &WorkId) -> bool {
    let name = id.as_str();
    (1..=80).contains(&name.len())
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl NoteContent {
    fn validate(&self) -> KnowledgeResult<()> {
        if !valid_text(&self.text, MAX_NOTE_BYTES, true)
            || self
                .title
                .as_deref()
                .is_some_and(|title| !valid_text(title, 256, false))
            || self.tags.len() > 16
            || self.tags.iter().any(|tag| !valid_text(tag, 64, false))
            || self.checklist.len() > 64
            || self
                .checklist
                .iter()
                .any(|item| !valid_text(&item.text, 256, false))
        {
            return Err(invalid_input(
                "Ungültiger oder zu langer Notizinhalt.".into(),
            ));
        }
        Ok(())
    }
}

#[must_use]
pub fn valid_text(text: &str, limit: usize, multiline: bool) -> bool {
    !text.trim().is_empty()
        && text.len() <= limit
        && !text.chars().any(|ch| {
            (ch.is_control() && !(multiline && matches!(ch, '\n' | '\t')))
                || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
        })
}

fn conflict() -> KnowledgeError {
    invalid_input("Konflikt mit einer bestehenden Notizrevision. Aktuellen Stand lesen.".into())
}

#[cfg(test)]
mod tests;

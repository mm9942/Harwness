//! Links from notes and research topics to other entries of the owner.
//!
//! A link is a remark, not a right. It names its target and the revision the
//! owner saw, and never makes the target readable. The host looks every
//! target up again under the rights of the reader. A target that is gone for
//! good withdraws the link. One that is only out of sight does not.

use std::collections::HashMap;

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{Note, Notebook, valid_id, valid_text};
use crate::workbench::topic::{TopicReceipt, TopicRefusal, valid_work};

pub const MAX_LINKS: usize = 16;
const NAME_BYTES: usize = 256;

/// The exact entry a link points to. It stays on the host.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Note {
        id: WorkId,
    },
    Memory {
        space: String,
        fact: String,
    },
    Job {
        id: WorkId,
    },
    Goal {
        project: ContentDigest,
        id: String,
    },
    Task {
        project: ContentDigest,
        plan: String,
        id: String,
    },
    /// One measured run of a watched page.
    Evidence {
        schedule: WorkId,
        run: WorkId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Note,
    Memory,
    Job,
    Goal,
    Task,
    Evidence,
}

impl Target {
    #[must_use]
    pub fn kind(&self) -> Kind {
        match self {
            Self::Note { .. } => Kind::Note,
            Self::Memory { .. } => Kind::Memory,
            Self::Job { .. } => Kind::Job,
            Self::Goal { .. } => Kind::Goal,
            Self::Task { .. } => Kind::Task,
            Self::Evidence { .. } => Kind::Evidence,
        }
    }

    fn valid(&self) -> bool {
        let name = |text: &str| valid_text(text, NAME_BYTES, false);
        match self {
            Self::Note { id } => valid_id(id),
            Self::Memory { space, fact } => name(space) && name(fact),
            // Work IDs of the host also contain dots and colons.
            Self::Job { id } => valid_work(id),
            Self::Goal { id, .. } => name(id),
            Self::Task { plan, id, .. } => name(plan) && name(id),
            Self::Evidence { schedule, run } => valid_id(schedule) && valid_work(run),
        }
    }
}

/// Ordered by severity, so that the worst state of several links is their
/// maximum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Current,
    NeedsReview,
    Withdrawn,
}

/// What the host found when it looked a target up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Visible with this revision.
    Live(u64),
    /// Removed for good.
    Gone,
    /// Not visible now. This never means that the target is gone.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub kind: Kind,
    /// None once the target was removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    /// The revision the owner linked.
    pub revision: u64,
    /// The last known revision. None while the target is not visible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    /// Digest of the text of a goal or task. Other changes of the same
    /// project raise its revision without touching this text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<ContentDigest>,
    /// The note rests on this target. Its schedules stop once it is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub basis: bool,
}

impl Link {
    /// Always derived from the stored revisions, never stored itself.
    #[must_use]
    pub fn state(&self) -> State {
        if self.target.is_none() {
            State::Withdrawn
        } else if self.current.is_some_and(|current| current != self.revision) {
            State::NeedsReview
        } else {
            State::Current
        }
    }

    #[must_use]
    pub fn visible(&self) -> bool {
        self.target.is_some() && self.current.is_some()
    }

    /// Take over one lookup. True if the state changed, which is worth a
    /// commit. A withdrawn link never comes back.
    pub fn settle(&mut self, standing: Standing) -> bool {
        let before = self.state();
        match standing {
            _ if before == State::Withdrawn => return false,
            Standing::Live(revision) => self.current = Some(revision),
            Standing::Gone => {
                self.target = None;
                self.current = None;
                self.pin = None;
            }
            // A known change stays known.
            Standing::Unknown if before == State::NeedsReview => {}
            Standing::Unknown => self.current = None,
        }
        self.state() != before
    }
}

/// An owner edit of the links of a research topic.
#[derive(Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LinkEdit {
    /// The revision and the pin are not part of the receipt. A repeated
    /// command is therefore still answered after its target changed.
    Set {
        target: Target,
        #[serde(skip)]
        revision: u64,
        #[serde(skip)]
        pin: Option<ContentDigest>,
    },
    Remove {
        index: usize,
    },
    /// As `Remove`, for a caller that names the link itself. The position is
    /// not part of the receipt.
    RemoveNamed {
        #[serde(skip)]
        index: Option<usize>,
        named: ContentDigest,
    },
}

/// An entry that links to a note.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Source {
    Note(WorkId),
    Topic(WorkId),
}

/// Add a link. The same target again confirms its current revision in place.
/// A refusal leaves the list unchanged.
pub(in crate::workbench) fn set(
    links: &mut Vec<Link>,
    target: Target,
    revision: u64,
    pin: Option<ContentDigest>,
    basis: bool,
) -> Result<(), &'static str> {
    let kind = target.kind();
    if !target.valid() {
        return Err("Ungültiges Ziel der Verknüpfung.");
    }
    if revision == 0 || pin.is_some() != matches!(kind, Kind::Goal | Kind::Task) {
        return Err("Der Stand des Ziels ist nicht verfügbar.");
    }
    if basis && !matches!(kind, Kind::Note | Kind::Memory | Kind::Evidence) {
        return Err("Nur Notizen, Fakten und Belege können Grundlage einer Notiz sein.");
    }
    let known = links
        .iter()
        .position(|link| link.target.as_ref() == Some(&target));
    let link = Link {
        kind,
        target: Some(target),
        revision,
        current: Some(revision),
        pin,
        basis,
    };
    if let Some(stored) = known.and_then(|index| links.get_mut(index)) {
        *stored = link;
        return Ok(());
    }
    if links.len() >= MAX_LINKS {
        return Err("Mehr als 16 Verknüpfungen sind nicht möglich.");
    }
    links.push(link);
    Ok(())
}

pub(in crate::workbench) fn remove(
    links: &mut Vec<Link>,
    index: usize,
) -> Result<(), &'static str> {
    if index >= links.len() {
        return Err("Unbekannte Verknüpfung.");
    }
    links.remove(index);
    Ok(())
}

impl Note {
    /// The revision that introduced the present content. Pinning, archiving
    /// and linking do not count as a change of it. None after a deletion.
    #[must_use]
    pub fn content_revision(&self) -> Option<u64> {
        self.current.content.as_ref()?;
        Some(
            self.history
                .iter()
                .rev()
                .take_while(|row| row.content == self.current.content)
                .last()
                .unwrap_or(&self.current)
                .revision,
        )
    }
}

impl Notebook {
    /// Every link of every note and topic.
    pub fn links(&self) -> impl Iterator<Item = &Link> {
        self.notes
            .iter()
            .flat_map(|note| &note.links)
            .chain(self.topics.iter().flat_map(|topic| &topic.links))
    }

    /// Change the links of an open topic. A replay has no effect.
    pub fn link_topic(
        &mut self,
        id: &WorkId,
        expected: u64,
        edit: LinkEdit,
        now: Timestamp,
    ) -> Result<TopicReceipt, TopicRefusal> {
        self.topics.link(self.scope, id, expected, edit, now)
    }

    /// Notes and topics that link to this note. Always searched, so there is
    /// no second list that could disagree.
    #[must_use]
    pub fn pointing_to(&self, id: &WorkId) -> Vec<(Source, State)> {
        let state = |links: &[Link]| {
            links
                .iter()
                .find(
                    |link| matches!(&link.target, Some(Target::Note { id: found }) if found == id),
                )
                .map(Link::state)
        };
        let notes = self
            .notes
            .iter()
            .filter(|note| note.current.content.is_some())
            .filter_map(|note| Some((Source::Note(note.id.clone()), state(&note.links)?)));
        let topics = self
            .topics
            .iter()
            .filter_map(|topic| Some((Source::Topic(topic.id.clone()), state(&topic.links)?)));
        notes.chain(topics).collect()
    }

    /// Whether a source this note rests on was removed.
    #[must_use]
    pub fn source_forgotten(&self, id: &WorkId) -> bool {
        self.get(id).is_some_and(|note| {
            note.current.content.is_some()
                && note
                    .links
                    .iter()
                    .any(|link| link.basis && link.state() == State::Withdrawn)
        })
    }

    /// Look every target up again. Notes are resolved here, all other kinds
    /// by the host. True if a state changed. This raises no revision and
    /// leaves no receipt.
    pub fn settle_links(&mut self, look: impl Fn(&Link) -> Standing) -> bool {
        if self.links().next().is_none() {
            return false;
        }
        let notes: HashMap<WorkId, u64> = self
            .notes
            .iter()
            .filter_map(|note| Some((note.id.clone(), note.content_revision()?)))
            .collect();
        let mut changed = false;
        for link in self
            .notes
            .iter_mut()
            .flat_map(|note| &mut note.links)
            .chain(self.topics.iter_mut().flat_map(|topic| &mut topic.links))
        {
            let standing = match &link.target {
                None => continue,
                Some(Target::Note { id }) => notes
                    .get(id)
                    .map_or(Standing::Gone, |revision| Standing::Live(*revision)),
                Some(_) => look(link),
            };
            changed |= link.settle(standing);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_support::{TestError, TestResult, ctx},
        workbench::{
            assistant::{AssistantScope, Author, NoteChange, NoteContent},
            topic::{TopicChange, TopicContent, TopicState},
        },
    };

    const NOW: Timestamp = Timestamp::UNIX_EPOCH;

    fn book() -> Notebook {
        Notebook::new(AssistantScope::from_catalog_digest(ContentDigest::of(
            b"one",
        )))
    }

    fn content(text: &str) -> NoteContent {
        NoteContent {
            title: None,
            text: text.into(),
            tags: Vec::new(),
            checklist: Vec::new(),
        }
    }

    fn id(name: &str) -> WorkId {
        WorkId::from_str(name)
    }

    fn write(book: &mut Notebook, name: &str) -> TestResult {
        let change = NoteChange::Create {
            author: Author::Owner,
            content: content(name),
        };
        book.apply(&id(name), 0, change, NOW)?;
        Ok(())
    }

    fn note(name: &str) -> Target {
        Target::Note { id: id(name) }
    }

    fn fact(name: &str) -> Target {
        Target::Memory {
            space: "home".into(),
            fact: name.into(),
        }
    }

    fn to(target: Target, revision: u64, basis: bool) -> NoteChange {
        NoteChange::Link {
            target,
            basis,
            revision,
            pin: None,
        }
    }

    fn links<'a>(book: &'a Notebook, name: &str) -> Result<&'a [Link], TestError> {
        Ok(&book.get(&id(name)).ok_or(TestError::Missing("note"))?.links)
    }

    #[test]
    fn a_notebook_without_links_keeps_its_exact_bytes() -> TestResult {
        let mut book = book();
        write(&mut book, "trip")?;
        let bytes = serde_json::to_vec(&book)?;
        assert!(!String::from_utf8_lossy(&bytes).contains("links"));
        let again: Notebook = serde_json::from_slice(&bytes)?;
        assert_eq!(serde_json::to_vec(&again)?, bytes);
        // The receipt of an earlier change must not depend on this feature.
        assert_eq!(
            serde_json::to_string(&NoteChange::Pin { pinned: true })?,
            r#"{"action":"pin","pinned":true}"#
        );
        assert_eq!(
            serde_json::to_string(&NoteChange::Delete)?,
            r#"{"action":"delete"}"#
        );
        Ok(())
    }

    #[test]
    fn a_link_is_kept_replayed_confirmed_and_removed() -> TestResult {
        let mut book = book();
        write(&mut book, "trip")?;
        let trip = id("trip");
        assert!(
            !book
                .apply(&trip, 1, to(fact("train"), 3, true), NOW)?
                .replay
        );
        // The revision of the target is no part of the command.
        assert!(
            book.apply(&trip, 1, to(fact("train"), 9, true), NOW)?
                .replay
        );
        assert_eq!(links(&book, "trip")?[0].revision, 3);
        assert!(book.settle_links(|_| Standing::Live(4)));
        assert_eq!(links(&book, "trip")?[0].state(), State::NeedsReview);
        book.apply(&trip, 2, to(fact("train"), 4, false), NOW)?;
        assert_eq!(links(&book, "trip")?.len(), 1);
        assert_eq!(links(&book, "trip")?[0].state(), State::Current);
        assert!(!links(&book, "trip")?[0].basis);
        let bytes = serde_json::to_vec(&book)?;
        let mut book: Notebook = serde_json::from_slice(&bytes)?;
        assert!(
            book.apply(&trip, 3, NoteChange::Unlink { index: 1 }, NOW)
                .is_err()
        );
        book.apply(&trip, 3, NoteChange::Unlink { index: 0 }, NOW)?;
        assert!(links(&book, "trip")?.is_empty());
        Ok(())
    }

    #[test]
    fn invalid_links_change_nothing() -> TestResult {
        let mut book = book();
        write(&mut book, "trip")?;
        let trip = id("trip");
        let job = Target::Job { id: id("job:1.2") };
        let goal = Target::Goal {
            project: ContentDigest::of(b"project"),
            id: "goal".into(),
        };
        for change in [
            to(note("trip"), 1, false),
            to(fact("train"), 0, false),
            to(fact("a\nb"), 1, false),
            to(job.clone(), 1, true),
            // A goal needs the digest of its text.
            to(goal, 1, false),
        ] {
            assert!(book.apply(&trip, 1, change, NOW).is_err());
        }
        assert!(links(&book, "trip")?.is_empty());
        assert!(book.apply(&trip, 1, to(job, 1, false), NOW).is_ok());
        let mut revision = 2;
        for index in 1..MAX_LINKS {
            let change = to(fact(&format!("fact-{index}")), 1, false);
            book.apply(&trip, revision, change, NOW)?;
            revision += 1;
        }
        assert!(
            book.apply(&trip, revision, to(fact("more"), 1, false), NOW)
                .is_err()
        );
        assert_eq!(links(&book, "trip")?.len(), MAX_LINKS);
        // A known target is confirmed even in a full list.
        assert!(
            book.apply(&trip, revision, to(fact("fact-1"), 2, false), NOW)
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn only_a_new_text_of_the_target_asks_for_a_review() -> TestResult {
        let mut book = book();
        write(&mut book, "trip")?;
        write(&mut book, "source")?;
        let (trip, source) = (id("trip"), id("source"));
        book.apply(&trip, 1, to(note("source"), 1, true), NOW)?;
        book.apply(&source, 1, NoteChange::Pin { pinned: true }, NOW)?;
        // Both directions are allowed. A link is no new text either.
        book.apply(&source, 2, to(note("trip"), 1, false), NOW)?;
        assert!(!book.settle_links(|_| Standing::Gone));
        let edit = NoteChange::Replace {
            content: content("other"),
        };
        book.apply(&source, 3, edit, NOW)?;
        assert!(book.settle_links(|_| Standing::Gone));
        assert_eq!(links(&book, "trip")?[0].state(), State::NeedsReview);
        assert!(!book.source_forgotten(&trip));
        assert_eq!(
            book.pointing_to(&source),
            [(Source::Note(trip.clone()), State::NeedsReview)]
        );
        book.apply(&source, 4, NoteChange::Delete, NOW)?;
        assert!(links(&book, "source")?.is_empty());
        assert!(book.settle_links(|_| Standing::Unknown));
        let link = &links(&book, "trip")?[0];
        assert_eq!((link.state(), &link.target), (State::Withdrawn, &None));
        assert!(book.source_forgotten(&trip));
        assert!(book.pointing_to(&source).is_empty());
        assert!(book.pointing_to(&trip).is_empty());
        // Looking again raised no revision and cannot bring it back.
        assert!(!book.settle_links(|_| Standing::Live(1)));
        let note = book.get(&trip).ok_or(TestError::Missing("note"))?;
        assert_eq!(note.current.revision, 2);
        Ok(())
    }

    #[test]
    fn an_unknown_target_is_neither_gone_nor_changed() {
        let link = |current| Link {
            kind: Kind::Memory,
            target: Some(fact("train")),
            revision: 3,
            current,
            pin: None,
            basis: true,
        };
        for (before, standing, changed, state, current) in [
            (Some(3), Standing::Live(3), false, State::Current, Some(3)),
            (
                Some(3),
                Standing::Live(5),
                true,
                State::NeedsReview,
                Some(5),
            ),
            (Some(3), Standing::Unknown, false, State::Current, None),
            (None, Standing::Unknown, false, State::Current, None),
            (None, Standing::Live(3), false, State::Current, Some(3)),
            (
                Some(5),
                Standing::Unknown,
                false,
                State::NeedsReview,
                Some(5),
            ),
            (Some(5), Standing::Live(3), true, State::Current, Some(3)),
            (Some(5), Standing::Gone, true, State::Withdrawn, None),
            (None, Standing::Gone, true, State::Withdrawn, None),
        ] {
            let mut link = link(before);
            assert_eq!(link.settle(standing), changed);
            assert_eq!((link.state(), link.current), (state, current));
        }
    }

    #[test]
    fn an_open_topic_links_like_a_note_but_has_no_basis() -> TestResult {
        let mut book = book();
        write(&mut book, "source")?;
        let topic = id("topic");
        let save = TopicChange::Save {
            content: TopicContent {
                title: "Topic".into(),
                objective: "Find out".into(),
                questions: Vec::new(),
                hypotheses: Vec::new(),
                baseline: None,
                gaps: Vec::new(),
                next_review_at: None,
                stopping: Vec::new(),
            },
        };
        book.change_topic(&topic, 0, save, NOW)
            .map_err(ctx("save"))?;
        assert!(!serde_json::to_string(&book)?.contains("links"));
        let set = |revision| LinkEdit::Set {
            target: note("source"),
            revision,
            pin: None,
        };
        for (revision, replay) in [(1, false), (7, true)] {
            let receipt = book
                .link_topic(&topic, 1, set(revision), NOW)
                .map_err(ctx("link"))?;
            assert_eq!(receipt.replay, replay);
        }
        assert!(
            book.link_topic(&topic, 1, LinkEdit::Remove { index: 0 }, NOW)
                .is_err()
        );
        assert_eq!(
            book.pointing_to(&id("source")),
            [(Source::Topic(topic.clone()), State::Current)]
        );
        book.apply(&id("source"), 1, NoteChange::Delete, NOW)?;
        assert!(book.settle_links(|_| Standing::Unknown));
        let stored = book
            .topics()
            .get(&topic)
            .ok_or(TestError::Missing("topic"))?;
        assert_eq!(stored.links[0].state(), State::Withdrawn);
        assert_eq!(stored.revision, 2);
        book.link_topic(&topic, 2, LinkEdit::Remove { index: 0 }, NOW)
            .map_err(ctx("unlink"))?;
        let closed = TopicChange::SetState {
            state: TopicState::Closed,
        };
        book.change_topic(&topic, 3, closed, NOW)
            .map_err(ctx("close"))?;
        assert!(book.link_topic(&topic, 4, set(1), NOW).is_err());
        Ok(())
    }
}

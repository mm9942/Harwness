//! Private notebook input has a separate editor and explicit save review.
//! It can never become a foreground message or a conversational command.

use std::num::NonZeroU64;

use super::{Command, Screen, clean, tr, tr_args};
use harw_protocol::uia::{
    ASSISTANT_NOTE_BYTES, ASSISTANT_NOTE_CHECKLIST, ASSISTANT_NOTE_TAGS,
    ASSISTANT_PLANNING_TEXT_BYTES, AssistantChecklistItem, AssistantNoteContent,
    AssistantNotebook2Change, AssistantNotebook2Edit,
};
use harw_types::WorkId;
use jiff::Timestamp;
use zeroize::Zeroizing;

/// Title, tags and a full checklist with their markers, then the text.
const FULL_BYTES: usize = 256 + ASSISTANT_NOTE_TAGS * 66 + ASSISTANT_NOTE_CHECKLIST * 261 + 4;
/// Longest name of a memory fact.
const FACT_BYTES: usize = 60;

/// An initial read omits a previous review. Follow-up reads and writes must
/// carry the exact snapshot's deadline and sharing generation.
#[derive(Clone)]
pub enum NotebookCommand {
    List {
        query: Zeroizing<String>,
        archived: bool,
        offset: u16,
        review: Option<String>,
    },
    Get {
        id: String,
        review: Option<String>,
    },
    Scheduled {
        offset: u16,
        review: Option<String>,
    },
    Save {
        id: String,
        expected: u64,
        text: Zeroizing<String>,
        review: String,
    },
    Delete {
        id: String,
        expected: u64,
        review: String,
    },
    /// Only offered while the host provides the complete notebook.
    Full(FullNote),
    /// Completed runs of one schedule. They have their own release, so only a
    /// first page omits the review.
    Runs {
        schedule: String,
        after: Option<WorkId>,
        review: Option<String>,
    },
    /// Keep the shown result of one run as a note. Sent once.
    SaveRun {
        schedule: String,
        run: WorkId,
        review: String,
    },
}

/// A note, or with `topic` a research topic, at the revision that was shown.
#[derive(Clone)]
pub struct LinkSubject {
    pub id: String,
    pub expected: u64,
    pub topic: bool,
}

/// One page of things that this device already sees. `release` is the sharing
/// revision of the first page and is required for every later one.
#[derive(Clone)]
pub enum LinkPage {
    Notes {
        query: Zeroizing<String>,
        offset: u16,
    },
    Facts {
        query: Zeroizing<String>,
        offset: u16,
        release: Option<NonZeroU64>,
    },
    /// The released goal and its tasks.
    Plan {
        offset: u16,
        release: Option<NonZeroU64>,
    },
    Schedules {
        offset: u16,
        release: Option<NonZeroU64>,
    },
    Runs {
        schedule: String,
        after: Option<WorkId>,
        release: NonZeroU64,
    },
}

/// Complete notes. Every change is reviewed by the host before the separate
/// `Apply`, which repeats exactly the previewed change.
#[derive(Clone)]
pub enum FullNote {
    List {
        query: Zeroizing<String>,
        archived: bool,
        offset: u16,
        review: String,
    },
    Get {
        id: String,
        review: String,
    },
    /// Which notes and topics are linked with this note. Read only on
    /// request.
    Related {
        id: String,
        review: String,
        /// Revision and edit review of the shown note, if it can be changed.
        edit: Option<(u64, String)>,
    },
    /// Where the other end of a link comes from. The review belongs to the
    /// subject and stays the same until the change is previewed.
    Links {
        subject: LinkSubject,
        remove: bool,
        review: String,
    },
    Targets {
        subject: LinkSubject,
        remove: bool,
        page: LinkPage,
        review: String,
    },
    /// Memory spaces in which this device can save the note as a fact.
    Spaces {
        subject: LinkSubject,
        review: String,
    },
    /// Open research topics whose links can be changed. `note` is the note
    /// that was shown before.
    Topics {
        note: Option<String>,
        offset: u16,
        review: String,
    },
    Preview {
        change: AssistantNotebook2Change,
        /// Words of the chosen row. Only shown, never sent.
        about: Option<String>,
        review: String,
    },
    Apply {
        change: AssistantNotebook2Change,
        /// The host's own review of this change and its end.
        approval: String,
        until: Timestamp,
        review: String,
    },
}

impl NotebookCommand {
    pub fn first_page() -> Self {
        Self::List {
            query: Zeroizing::default(),
            archived: false,
            offset: 0,
            review: None,
        }
    }
}

/// Local only. Inputs remain scoped to the same current notebook projection.
#[derive(Clone)]
pub enum NoteEditor {
    Owner(super::OwnerEditor),
    Decision(super::slots::result_decision::NoteInput),
    Work(super::slots::work_control::TextInput),
    Chat(super::slots::sessions::TextInput),
    Remember(super::slots::remember::TextInput),
    Create {
        review: String,
    },
    Replace {
        id: String,
        expected: u64,
        text: Zeroizing<String>,
        review: String,
    },
    Search {
        archived: bool,
        review: String,
    },
    FullCreate {
        review: String,
    },
    FullReplace {
        id: String,
        expected: u64,
        content: AssistantNoteContent,
        review: String,
    },
    FullSearch {
        archived: bool,
        review: String,
    },
    /// Search notes, or with `facts` memory facts, for the end of a link.
    LinkSearch {
        subject: LinkSubject,
        remove: bool,
        facts: bool,
        review: String,
    },
    /// Name of the memory fact that a note becomes.
    FactName {
        subject: LinkSubject,
        space: String,
        review: String,
    },
    /// Objective of the draft task that a note becomes.
    Objective {
        subject: LinkSubject,
        draft: Zeroizing<String>,
        review: String,
    },
}

/// Title, comma separated tags, checklist rows, an empty line and the exact
/// text. Title and tags always keep their line.
#[must_use]
pub fn format_note(content: &AssistantNoteContent) -> Zeroizing<String> {
    let mut draft = Zeroizing::new(content.title.clone().unwrap_or_default());
    draft.push('\n');
    draft.push_str(&content.tags.join(", "));
    draft.push('\n');
    for item in &content.checklist {
        draft.push_str(if item.done { "[x] " } else { "[ ] " });
        draft.push_str(&item.text);
        draft.push('\n');
    }
    draft.push('\n');
    draft.push_str(&content.text);
    draft
}

/// None if the draft does not follow the layout. Sizes are checked with the
/// complete change.
fn parse_note(draft: &str) -> Option<AssistantNoteContent> {
    let (title, rest) = draft.split_once('\n')?;
    let (tags, mut rest) = rest.split_once('\n')?;
    let mut checklist = Vec::new();
    loop {
        let (line, next) = rest.split_once('\n')?;
        rest = next;
        if line.trim().is_empty() {
            break;
        }
        let (done, text) = line
            .strip_prefix("[ ] ")
            .map(|text| (false, text))
            .or_else(|| line.strip_prefix("[x] ").map(|text| (true, text)))?;
        checklist.push(AssistantChecklistItem {
            text: text.to_owned(),
            done,
        });
    }
    Some(AssistantNoteContent {
        title: (!title.trim().is_empty()).then(|| title.to_owned()),
        text: rest.to_owned(),
        tags: tags
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned)
            .collect(),
        checklist,
    })
}

impl NoteEditor {
    /// An editor for exactly this content. None if the layout cannot hold it
    /// unchanged, for example a tag with a comma.
    #[must_use]
    pub fn replace_full(
        id: String,
        expected: u64,
        content: AssistantNoteContent,
        review: String,
    ) -> Option<Self> {
        let draft = format_note(&content);
        if clean(&draft) != draft.replace('\t', " ")
            || parse_note(&draft).as_ref() != Some(&content)
        {
            return None;
        }
        Some(Self::FullReplace {
            id,
            expected,
            content,
            review,
        })
    }

    pub(super) fn prompt(&self) -> &'static str {
        match self {
            Self::Owner(input) => input.prompt(),
            Self::Decision(input) => input.prompt(),
            Self::Work(input) => input.prompt(),
            Self::Chat(input) => input.prompt(),
            Self::Remember(input) => input.prompt(),
            Self::Search { .. } | Self::FullSearch { .. } | Self::LinkSearch { .. } => tr(
                "personal.notes_search_prompt",
                "Search · Enter Submit · 256 bytes max",
            ),
            Self::FactName { .. } => fact_name(),
            Self::Objective { .. } => objective(),
            _ => tr(
                "personal.notes_input",
                "Note · Enter Review · Ctrl+J New line",
            ),
        }
    }

    pub(super) fn limit(&self) -> usize {
        match self {
            Self::Owner(input) => input.limit(),
            Self::Decision(input) => input.limit(),
            Self::Work(input) => input.limit(),
            Self::Chat(input) => input.limit(),
            Self::Remember(input) => input.limit(),
            Self::Create { .. } => 16_384 + 81,
            Self::Replace { .. } => 16_384,
            Self::Search { .. } | Self::FullSearch { .. } | Self::LinkSearch { .. } => 256,
            Self::FactName { .. } => FACT_BYTES,
            Self::Objective { .. } => ASSISTANT_PLANNING_TEXT_BYTES,
            Self::FullCreate { .. } => FULL_BYTES + ASSISTANT_NOTE_BYTES + 81,
            Self::FullReplace { .. } => FULL_BYTES + ASSISTANT_NOTE_BYTES,
        }
    }
}

impl Screen {
    pub(super) fn edit_note(&mut self, mut editor: NoteEditor) {
        self.view.submit_review = None;
        self.view.latest = false;
        self.view.options.clear();
        self.view.rows.clear();
        self.selected = 0;
        self.scroll = 0;
        self.focus_changed = false;
        self.view.status.clear();
        self.draft = Zeroizing::default();
        self.view.rows.push(match &mut editor {
            NoteEditor::Owner(input) => input.open(&mut self.draft),
            NoteEditor::Decision(input) => input.open(&mut self.draft),
            NoteEditor::Work(input) => input.open(&mut self.draft),
            NoteEditor::Chat(input) => input.open(&mut self.draft),
            NoteEditor::Remember(input) => input.open(&mut self.draft),
            NoteEditor::Search { .. }
            | NoteEditor::FullSearch { .. }
            | NoteEditor::LinkSearch { facts: false, .. } => {
                tr("personal.notes_find", "Search notes").to_owned()
            }
            NoteEditor::LinkSearch { facts: true, .. } => {
                tr("personal.fact_search", "Search memories").to_owned()
            }
            NoteEditor::FactName { subject, space, .. } => format!(
                "{} · {} · v{}\n{space}/…\n{}",
                tr("personal.link_remember", "Save as fact"),
                subject.id,
                subject.expected,
                tr(
                    "personal.link_remember_needs",
                    "Needs the memory share of this device with saving for this space.",
                )
            ),
            NoteEditor::Objective { subject, draft, .. } => {
                self.draft = std::mem::take(draft);
                format!(
                    "{} · {} · v{}\n{}",
                    tr("personal.link_task", "Create task draft"),
                    subject.id,
                    subject.expected,
                    tr(
                        "personal.link_task_needs",
                        "Needs the planning share of this device with editing. The task is a draft and starts nothing.",
                    )
                )
            }
            NoteEditor::FullCreate { .. } => format!(
                "{}\n{}",
                tr(
                    "personal.notes_first",
                    "First line · ID of 1–80 letters A–Z, digits, - or _ · Ctrl+J then text",
                ),
                layout()
            ),
            NoteEditor::FullReplace {
                id,
                expected,
                content,
                ..
            } => {
                self.draft = format_note(content);
                format!("{id} · v{expected}\n{}", layout())
            }
            NoteEditor::Create { .. } => tr(
                "personal.notes_first",
                "First line · ID of 1–80 letters A–Z, digits, - or _ · Ctrl+J then text",
            )
            .to_owned(),
            NoteEditor::Replace {
                id, expected, text, ..
            } => {
                self.draft = std::mem::take(text);
                format!("{id} · v{expected}")
            }
        });
        self.cursor = self.draft.len();
        self.editor = Some(editor);
    }

    pub(super) fn review_note(&mut self) -> Option<Command> {
        let invalid = tr(
            "personal.notes_invalid",
            "Check the ID and text. Start the ID with a letter or digit. Maximum text size 16,384 bytes.",
        );
        if let Some(result) = self.review_full() {
            return match result {
                Ok(command) => Some(Command::Notebook(NotebookCommand::Full(command))),
                Err(hint) => {
                    self.hint = hint.to_owned();
                    None
                }
            };
        }
        let (id, expected, text, review) = match self.editor.as_ref()? {
            NoteEditor::Owner(input) => {
                match input.finish(&self.draft) {
                    Ok((command, Some(prompt))) => self.confirm(prompt, command),
                    Ok((command, None)) => return Some(command),
                    Err(message) => self.hint = message.into(),
                }
                return None;
            }
            NoteEditor::Decision(input) => {
                match input.finish(&self.draft) {
                    Ok(command) => return Some(command),
                    Err(message) => self.hint = message.into(),
                }
                return None;
            }
            NoteEditor::Work(input) => {
                match input.finish(&self.draft) {
                    Ok(command) => return Some(command),
                    Err(message) => self.hint = message.into(),
                }
                return None;
            }
            NoteEditor::Chat(input) => {
                match input.finish(&self.draft) {
                    Ok(command) => return Some(command),
                    Err(message) => self.hint = message.into(),
                }
                return None;
            }
            NoteEditor::Remember(input) => {
                match input.finish(&self.draft) {
                    Ok(command) => return Some(command),
                    Err(message) => self.hint = message.into(),
                }
                return None;
            }
            NoteEditor::Search { archived, review } => {
                if self.draft.chars().any(char::is_control)
                    || clean(&self.draft) != self.draft.as_str()
                {
                    self.hint = tr(
                        "personal.notes_search_prompt",
                        "Search · Enter Submit · 256 bytes max",
                    )
                    .to_owned();
                    return None;
                }
                return Some(Command::Notebook(NotebookCommand::List {
                    query: std::mem::take(&mut self.draft),
                    archived: *archived,
                    offset: 0,
                    review: Some(review.clone()),
                }));
            }
            NoteEditor::Create { review } => {
                let Some((id, text)) = self.draft.split_once('\n') else {
                    self.hint = tr(
                        "personal.notes_first",
                        "First line · ID of 1–80 letters A–Z, digits, - or _ · Ctrl+J then text",
                    )
                    .to_owned();
                    return None;
                };
                (id, 0, text, review)
            }
            NoteEditor::Replace {
                id,
                expected,
                review,
                ..
            } => (id.as_str(), *expected, self.draft.as_str(), review),
            // Answered by `review_full` above.
            NoteEditor::FullCreate { .. }
            | NoteEditor::FullReplace { .. }
            | NoteEditor::FullSearch { .. }
            | NoteEditor::LinkSearch { .. }
            | NoteEditor::FactName { .. }
            | NoteEditor::Objective { .. } => return None,
        };
        if !(1..=80).contains(&id.len())
            || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || text.trim().is_empty()
            || text.len() > 16_384
            || clean(text) != text.replace('\t', " ")
        {
            self.hint = invalid.to_owned();
            return None;
        }
        let question = tr_args(
            "personal.notes_save_prompt",
            "Save note {id} from revision {revision} with this exact text?",
            &[("id", id), ("revision", &expected.to_string())],
        );
        let prompt = format!("{question}\n\n{}", text.replace('\t', "⇥"));
        let command = Command::Notebook(NotebookCommand::Save {
            id: id.into(),
            expected,
            text: Zeroizing::new(text.to_owned()),
            review: review.clone(),
        });
        self.confirm(prompt, command);
        None
    }

    /// None for every other editor. A valid draft leads to the host's review,
    /// never directly to a change.
    fn review_full(&self) -> Option<Result<FullNote, &'static str>> {
        let draft = self.draft.as_str();
        let (id, expected, body, review) = match self.editor.as_ref()? {
            NoteEditor::FullSearch { archived, review } => {
                return Some(if clean(draft) == draft && !draft.contains('\n') {
                    Ok(FullNote::List {
                        query: self.draft.clone(),
                        archived: *archived,
                        offset: 0,
                        review: review.clone(),
                    })
                } else {
                    Err(tr(
                        "personal.notes_search_prompt",
                        "Search · Enter Submit · 256 bytes max",
                    ))
                });
            }
            NoteEditor::FullCreate { review } => {
                let (id, body) = draft.split_once('\n').unwrap_or((draft, ""));
                (id, 0, body, review)
            }
            NoteEditor::LinkSearch {
                subject,
                remove,
                facts,
                review,
            } => {
                if clean(draft) != draft || draft.contains('\n') {
                    return Some(Err(tr(
                        "personal.notes_search_prompt",
                        "Search · Enter Submit · 256 bytes max",
                    )));
                }
                let query = self.draft.clone();
                let page = if *facts {
                    LinkPage::Facts {
                        query,
                        offset: 0,
                        release: None,
                    }
                } else {
                    LinkPage::Notes { query, offset: 0 }
                };
                return Some(Ok(FullNote::Targets {
                    subject: subject.clone(),
                    remove: *remove,
                    page,
                    review: review.clone(),
                }));
            }
            NoteEditor::FactName {
                subject,
                space,
                review,
            } => {
                let edit = AssistantNotebook2Edit::Remember {
                    space: space.clone(),
                    fact: draft.to_owned(),
                };
                return Some(converted(subject, edit, review).ok_or_else(fact_name));
            }
            NoteEditor::Objective {
                subject, review, ..
            } => {
                let edit = AssistantNotebook2Edit::Task {
                    objective: Some(draft.to_owned()),
                };
                return Some(
                    converted(subject, edit, review)
                        .filter(|_| clean(draft) == draft)
                        .ok_or_else(objective),
                );
            }
            NoteEditor::FullReplace {
                id,
                expected,
                review,
                ..
            } => (id.as_str(), *expected, draft, review),
            _ => return None,
        };
        let change = parse_note(body)
            .filter(|_| clean(body) == body.replace('\t', " "))
            .map(|content| AssistantNotebook2Change {
                id: id.to_owned(),
                expected,
                edit: AssistantNotebook2Edit::Save { content },
                schedules: None,
            })
            .filter(AssistantNotebook2Change::valid);
        Some(
            change
                .map(|change| FullNote::Preview {
                    change,
                    about: None,
                    review: review.clone(),
                })
                .ok_or_else(|| {
                    tr(
                        "personal.notes_full_invalid",
                        "Check the ID and layout. Each checklist line starts with [ ] or [x]. The text after the empty line is required, 16,384 bytes max.",
                    )
                }),
        )
    }
}

/// A note never turns into anything here. The host first reviews the change.
fn converted(
    subject: &LinkSubject,
    edit: AssistantNotebook2Edit,
    review: &str,
) -> Option<FullNote> {
    let change = AssistantNotebook2Change {
        id: subject.id.clone(),
        expected: subject.expected,
        edit,
        schedules: None,
    };
    (!subject.topic && change.valid()).then(|| FullNote::Preview {
        change,
        about: None,
        review: review.to_owned(),
    })
}

fn fact_name() -> &'static str {
    tr(
        "personal.link_name_prompt",
        "Fact name · a–z, 0–9 and - · Enter Review",
    )
}

fn objective() -> &'static str {
    tr(
        "personal.link_objective_prompt",
        "Task · One line, 512 bytes max · Enter Review",
    )
}

fn layout() -> &'static str {
    tr(
        "personal.notes_full_layout",
        "Title line · Tag line, separated by commas · Checklist lines [ ] or [x] · Empty line · Text",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content() -> AssistantNoteContent {
        AssistantNoteContent {
            title: Some("Trip".into()),
            text: "First\n\n[ ] not an item\n".into(),
            tags: vec!["travel".into(), "south coast".into()],
            checklist: vec![
                AssistantChecklistItem {
                    text: "passport".into(),
                    done: true,
                },
                AssistantChecklistItem {
                    text: "[x] nested".into(),
                    done: false,
                },
            ],
        }
    }

    fn plain(text: &str) -> AssistantNoteContent {
        AssistantNoteContent {
            title: None,
            text: text.into(),
            tags: Vec::new(),
            checklist: Vec::new(),
        }
    }

    #[test]
    fn a_draft_keeps_the_exact_note_or_is_not_offered() {
        for note in [content(), plain("\n  indented\ttext")] {
            assert!(parse_note(&format_note(&note)) == Some(note));
        }
        let open = |note| NoteEditor::replace_full("trip".into(), 1, note, "review".into());
        assert!(open(content()).is_some());
        let mut comma = content();
        comma.tags = vec!["a, b".into()];
        assert!(open(comma).is_none());
        let mut spaced = content();
        spaced.tags = vec![" a".into()];
        assert!(open(spaced).is_none());
        assert!(open(plain("hidden\u{200b}mark")).is_none());
    }

    #[test]
    fn an_incomplete_layout_is_not_guessed() {
        for draft in [
            "",
            "Title",
            "Title\ntag",
            "Title\n\n- item\n\ntext",
            "Title\n\ntext",
        ] {
            assert!(parse_note(draft).is_none(), "{draft:?}");
        }
    }

    #[test]
    fn a_finished_draft_only_asks_the_host_for_a_review() {
        let mut screen = Screen::default();
        screen.edit_note(NoteEditor::FullCreate {
            review: "create".into(),
        });
        screen.insert("trip\nTitle\na, b\n[ ] item\n\n");
        assert!(screen.review_note().is_none());
        assert!(!screen.hint.is_empty() && !screen.draft.is_empty());
        screen.insert("text");
        assert!(matches!(
            screen.review_note(),
            Some(Command::Notebook(NotebookCommand::Full(FullNote::Preview { change, review, .. })))
                if change.id == "trip" && change.expected == 0 && review == "create"
        ));
        assert!(screen.confirmation.is_none());
    }

    fn subject() -> LinkSubject {
        LinkSubject {
            id: "trip".into(),
            expected: 4,
            topic: false,
        }
    }

    #[test]
    fn a_conversion_keeps_a_wrong_draft_and_only_asks_for_a_review() {
        let mut screen = Screen::default();
        screen.edit_note(NoteEditor::FactName {
            subject: subject(),
            space: "private".into(),
            review: "edit".into(),
        });
        screen.insert("Trip name");
        assert!(screen.review_note().is_none());
        assert!(!screen.hint.is_empty() && screen.draft.as_str() == "Trip name");
        screen.draft = Zeroizing::new("trip-name".into());
        assert!(matches!(
            screen.review_note(),
            Some(Command::Notebook(NotebookCommand::Full(FullNote::Preview { change, review, .. })))
                if change.id == "trip" && change.expected == 4 && review == "edit"
                    && matches!(&change.edit, AssistantNotebook2Edit::Remember { space, fact }
                        if space == "private" && fact == "trip-name")
        ));
        assert!(screen.confirmation.is_none());

        let mut screen = Screen::default();
        screen.edit_note(NoteEditor::Objective {
            subject: subject(),
            draft: Zeroizing::new("Book the trip".into()),
            review: "edit".into(),
        });
        assert_eq!(screen.draft.as_str(), "Book the trip");
        assert!(matches!(
            screen.review_note(),
            Some(Command::Notebook(NotebookCommand::Full(FullNote::Preview { change, .. })))
                if matches!(&change.edit, AssistantNotebook2Edit::Task { objective: Some(text) }
                    if text == "Book the trip")
        ));
        screen.draft = Zeroizing::new(" ".into());
        assert!(screen.review_note().is_none());
        assert_eq!(screen.draft.as_str(), " ");
        assert!(screen.confirmation.is_none());
    }

    #[test]
    fn a_link_search_only_opens_the_first_page_of_its_source() {
        for facts in [false, true] {
            let mut screen = Screen::default();
            screen.edit_note(NoteEditor::LinkSearch {
                subject: subject(),
                remove: true,
                facts,
                review: "edit".into(),
            });
            screen.insert("coast");
            assert!(match screen.review_note() {
                Some(Command::Notebook(NotebookCommand::Full(FullNote::Targets {
                    remove: true,
                    page: LinkPage::Notes { query, offset: 0 },
                    ..
                }))) => !facts && query.as_str() == "coast",
                Some(Command::Notebook(NotebookCommand::Full(FullNote::Targets {
                    remove: true,
                    page:
                        LinkPage::Facts {
                            query,
                            offset: 0,
                            release: None,
                        },
                    ..
                }))) => facts && query.as_str() == "coast",
                _ => false,
            });
        }
    }
}

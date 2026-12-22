//! Private notebook input has a separate editor and explicit save review.
//! It can never become a foreground message or a conversational command.

use super::{Command, Screen, clean, tr, tr_args};
use zeroize::Zeroizing;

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
}

impl NoteEditor {
    pub(super) fn prompt(&self) -> &'static str {
        match self {
            Self::Owner(input) => input.prompt(),
            Self::Search { .. } => tr(
                "personal.notes_search_prompt",
                "Search · Enter Submit · 256 bytes max",
            ),
            _ => tr(
                "personal.notes_input",
                "Note · Enter Review · Ctrl+J New line",
            ),
        }
    }

    pub(super) fn limit(&self) -> usize {
        match self {
            Self::Owner(input) => input.limit(),
            Self::Create { .. } => 16_384 + 81,
            Self::Replace { .. } => 16_384,
            Self::Search { .. } => 256,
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
            NoteEditor::Search { .. } => tr("personal.notes_find", "Search notes").to_owned(),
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
        let (id, expected, text, review) = match self.editor.as_ref()? {
            NoteEditor::Owner(input) => {
                match input.finish(&self.draft) {
                    Ok((command, Some(prompt))) => self.confirm(prompt, command),
                    Ok((command, None)) => return Some(command),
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
}

//! Local-only picker, separate from the composer and the remote driver.
//! A path is never carried by Command, View or a pending acknowledgment.
use super::{Command, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Screen, clean, tr};
use unicode_segmentation::UnicodeSegmentation as _;
use zeroize::Zeroizing;

/// The safe default includes only the selected file's size and digest.
#[derive(Clone, Copy, Default)]
pub enum DocumentKind {
    #[default]
    File,
    Image,
    Text,
}

/// Locally prepare a replacement for the existing draft. Neither the path
/// nor a low-level error may appear in the resulting message.
pub type DocumentReader = fn(&str, DocumentKind, &str) -> Option<Zeroizing<String>>;

#[derive(Default)]
pub(super) struct Picker {
    pub(super) path: Zeroizing<String>,
    kind: DocumentKind,
    invalid: bool,
}

impl Picker {
    pub(super) fn label(&self) -> &'static str {
        match self.kind {
            DocumentKind::File => tr("personal.artifact_file", "File · SHA-256 reference only"),
            DocumentKind::Image => tr("personal.artifact_image", "Image · SHA-256 reference only"),
            DocumentKind::Text => tr(
                "personal.artifact_text",
                "Text excerpt · max 2,048 UTF-8 bytes",
            ),
        }
    }
    pub(super) fn insert(&mut self, part: &str) {
        if part.len() > 4096_usize.saturating_sub(self.path.len())
            || part.chars().any(char::is_control)
            || part.contains(['\u{2028}', '\u{2029}'])
            || clean(part) != part
        {
            // A rejected paste must not leave a previous pathname selected.
            self.path.clear();
            self.invalid = true;
            return;
        }
        self.path.push_str(part);
        self.invalid = false;
    }
}

fn rejected() -> &'static str {
    tr(
        "personal.artifact_denied",
        "Cannot add document. Use a regular file up to 8 MiB and check the draft length.",
    )
}

impl Screen {
    pub(super) fn document_key(&mut self, key: KeyEvent) {
        let Some(mut picker) = self.picker.take() else {
            return;
        };
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        self.hint.clear();
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => picker.path.clear(),
            KeyCode::Backspace => {
                if let Some((start, _)) = picker.path.grapheme_indices(true).next_back() {
                    picker.path.truncate(start);
                }
            }
            KeyCode::Left => {
                picker.kind = match picker.kind {
                    DocumentKind::Text => DocumentKind::Image,
                    DocumentKind::Image => DocumentKind::File,
                    DocumentKind::File => DocumentKind::Text,
                }
            }
            KeyCode::Right => {
                picker.kind = match picker.kind {
                    DocumentKind::File => DocumentKind::Image,
                    DocumentKind::Image => DocumentKind::Text,
                    DocumentKind::Text => DocumentKind::File,
                }
            }
            KeyCode::Char(c) if plain => picker.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Enter if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                if !picker.invalid
                    && !picker.path.is_empty()
                    && self.view.submit_review.is_some()
                    && let Some(reader) = self.reader
                    && let Some(next) = reader(&picker.path, picker.kind, &self.draft)
                    && next.len() <= super::MAX_ASSISTANT_SUBMIT_TEXT_BYTES
                    && !self.view.expired()
                {
                    self.draft = next;
                    self.cursor = self.draft.len();
                    self.document = true;
                    return;
                }
                self.hint = rejected().into();
            }
            _ => {}
        }
        if picker.invalid {
            self.hint = rejected().into();
        }
        self.picker = Some(picker);
    }

    pub(super) fn review_document(&mut self) {
        let Some(review) = self.view.submit_review.clone() else {
            return;
        };
        if self.draft.trim_start().starts_with(['/', '!', ':'])
            || self.draft.contains(['\u{2028}', '\u{2029}'])
            || self
                .draft
                .chars()
                .any(|c| !matches!(c, '\n' | '\r' | '\t') && super::display_char(c) != c)
        {
            self.hint = rejected().into();
            return;
        }
        // Render CR, tabs and literal escapes distinctly. Keep quoted text
        // readable across multiple lines, including a final empty line.
        let visible = self
            .draft
            .replace('\\', "\\\\")
            .replace('\t', "\\t")
            .replace('\r', "\\r");
        self.confirm(
            format!(
                "{visible}\n\n{}",
                tr(
                    "personal.artifact_send",
                    "Send this exact message to the selected assistant?"
                )
            ),
            Command::Submit {
                text: self.draft.clone(),
                review,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted::personal::View;
    fn reader(path: &str, kind: DocumentKind, draft: &str) -> Option<Zeroizing<String>> {
        (path == "private-name" && matches!(kind, DocumentKind::Text))
            .then(|| Zeroizing::new(format!("{draft}\nexcerpt")))
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn open() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)
    }
    #[test]
    fn only_a_painted_and_confirmed_draft_can_use_the_normal_send() {
        let mut screen = Screen {
            reader: Some(reader),
            ..Screen::default()
        };
        screen.show(Ok(View {
            submit_review: Some("proof".to_owned()),
            ..View::default()
        }));
        screen.insert("question");
        assert!(screen.key(open()).is_none());
        screen.insert("private-name");
        assert!(screen.key(key(KeyCode::Enter)).is_none());
        assert_eq!(screen.draft.as_str(), "question");
        assert!(screen.picker.is_some());
        screen.key(key(KeyCode::Left));
        assert!(screen.key(key(KeyCode::Enter)).is_none());
        assert!(screen.picker.is_none());
        assert_eq!(screen.draft.as_str(), "question\nexcerpt");
        assert!(screen.key(key(KeyCode::Enter)).is_none());
        assert!(screen.key(key(KeyCode::Char('y'))).is_none());
        screen.key(key(KeyCode::Esc));
        screen.insert(" edited");
        assert!(screen.key(key(KeyCode::Enter)).is_none());
        assert!(
            screen
                .confirmation
                .as_ref()
                .is_some_and(|(body, _)| body.contains("edited") && !body.contains("private-name"))
        );
        screen.reviewed_end = true;
        screen.maximum = 0;
        assert!(
            matches!(screen.key(key(KeyCode::Char('y'))),Some(Command::Submit{text,review}) if text.as_str()=="question\nexcerpt edited"&&review=="proof")
        );
    }
    #[test]
    fn revoked_or_invalid_selection_never_enters_the_chat() {
        let mut screen = Screen {
            reader: Some(reader),
            ..Screen::default()
        };
        screen.key(open());
        assert!(screen.picker.is_none());
        screen.show(Ok(View {
            submit_review: Some("proof".into()),
            ..View::default()
        }));
        screen.key(open());
        screen.key(key(KeyCode::Left));
        screen.insert("private-name");
        screen.insert("\nnot-a-path");
        assert!(screen.key(key(KeyCode::Enter)).is_none());
        assert!(screen.draft.is_empty());
        screen.show(Err("withdrawn".into()));
        assert!(screen.picker.is_none() && screen.draft.is_empty());
    }
}

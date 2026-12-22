//! Local-only picker, separate from the composer and the remote driver.
//! A path is never carried by Command, View or a pending acknowledgment.
use super::{
    Command, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Screen, clean, current_language,
    slots::{
        Domain,
        attachments::{self, Action, LocalFile, LocalIssue, Message},
    },
    tr, tr_args,
};
use harw_protocol::uia::AssistantAttachmentSupport;
use unicode_segmentation::UnicodeSegmentation as _;
use zeroize::Zeroizing;

/// Attached files on display at once, around the marked one.
const FILE_ROWS: usize = 6;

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
    /// The file itself is sent. Every [`DocumentKind`] only writes a draft.
    attach: bool,
}

impl Picker {
    /// `attach` starts with the file itself, which needs a confirmed offer.
    pub(super) fn new(attach: bool) -> Self {
        Self {
            attach,
            ..Self::default()
        }
    }

    pub(super) fn label(&self) -> &'static str {
        if self.attach {
            return tr(
                "uia_attachments.picker",
                "Photo or file · Its content is sent",
            );
        }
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

    /// The next choice to the right. `offered` adds the file itself in front.
    fn right(&mut self, offered: bool) {
        (self.attach, self.kind) = match (self.attach, self.kind) {
            (true, _) => (false, DocumentKind::File),
            (false, DocumentKind::File) => (false, DocumentKind::Image),
            (false, DocumentKind::Image) => (false, DocumentKind::Text),
            (false, DocumentKind::Text) => (offered, DocumentKind::File),
        };
    }

    fn left(&mut self, offered: bool) {
        (self.attach, self.kind) = match (self.attach, self.kind) {
            (true, _) => (false, DocumentKind::Text),
            (false, DocumentKind::Text) => (false, DocumentKind::Image),
            (false, DocumentKind::Image) => (false, DocumentKind::File),
            (false, DocumentKind::File) if offered => (true, DocumentKind::File),
            (false, DocumentKind::File) => (false, DocumentKind::Text),
        };
    }

    fn rejected(&self) -> String {
        if self.attach {
            attachments::issue(current_language(), LocalIssue::Unavailable)
        } else {
            rejected().into()
        }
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
        let offered = self.view.file_offer.is_some();
        self.hint.clear();
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => picker.path.clear(),
            KeyCode::Backspace => {
                if let Some((start, _)) = picker.path.grapheme_indices(true).next_back() {
                    picker.path.truncate(start);
                }
            }
            // Without a reader for drafts only the file itself can be chosen.
            KeyCode::Left | KeyCode::Right if self.reader.is_none() => {}
            KeyCode::Left => picker.left(offered),
            KeyCode::Right => picker.right(offered),
            KeyCode::Char(c) if plain => picker.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Enter
                if picker.attach && key.kind == KeyEventKind::Press && key.modifiers.is_empty() =>
            {
                match self.read_file(&picker).and_then(|file| self.attach(file)) {
                    Ok(()) => return,
                    Err(hint) => self.hint = hint,
                }
            }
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
            self.hint = picker.rejected();
        }
        self.picker = Some(picker);
    }

    /// Reads and cleans the selected file. The error is a hint without the
    /// path.
    fn read_file(&self, picker: &Picker) -> Result<LocalFile, String> {
        let read = match &self.view.file_offer {
            Some(offer)
                if !picker.invalid
                    && !picker.path.is_empty()
                    && self.view.submit_review.is_some()
                    && !self.view.expired() =>
            {
                (offer.reader)(&picker.path)
            }
            _ => Err(LocalIssue::Unavailable),
        };
        read.map_err(|issue| attachments::issue(current_language(), issue))
    }

    /// Adds one file to the next message, or tells why not. An unknown support
    /// of the model is no refusal.
    pub(super) fn attach(&mut self, file: LocalFile) -> Result<(), String> {
        let language = current_language();
        attachments::check_total(&self.files, &file)
            .map_err(|issue| attachments::issue(language, issue))?;
        let support = self
            .view
            .file_offer
            .as_ref()
            .map(|offer| offer.support(&file));
        if support == Some(AssistantAttachmentSupport::Unsupported) {
            return Err(attachments::support(
                language,
                file.is_image(),
                AssistantAttachmentSupport::Unsupported,
            )
            .into());
        }
        self.file_at = self.files.len();
        self.files.push(file);
        Ok(())
    }

    /// Marks or removes an attached file. `false` leaves the key to others.
    pub(super) fn file_key(&mut self, key: KeyEvent) -> bool {
        if self.files.is_empty()
            || self.editor.is_some()
            || self.sending()
            || key.modifiers != KeyModifiers::ALT
        {
            return false;
        }
        let last = self.files.len() - 1;
        let at = self.file_at.min(last);
        match key.code {
            KeyCode::Up => self.file_at = at.saturating_sub(1),
            KeyCode::Down => self.file_at = (at + 1).min(last),
            KeyCode::Delete | KeyCode::Backspace => {
                if key.kind == KeyEventKind::Press {
                    self.files.remove(at);
                    self.file_at = at.min(last.saturating_sub(1));
                    self.hint.clear();
                }
            }
            _ => return false,
        }
        true
    }

    /// The attached files above the composer with everyone who receives them.
    /// Without files only the key that adds one, where the server takes files.
    pub(super) fn file_lines(&self) -> Vec<String> {
        let offer = self.view.file_offer.as_ref();
        if self.waiting || self.editor.is_some() {
            return Vec::new();
        }
        if self.files.is_empty() {
            let open = offer.is_some() && self.view.submit_review.is_some() && !self.sending();
            return open
                .then(|| tr("uia_attachments.open_keys", "Ctrl+A Photo or file").to_owned())
                .into_iter()
                .collect();
        }
        let language = current_language();
        let images = self.files.iter().any(LocalFile::is_image);
        let mut lines = vec![tr("uia_attachments.next", "Files for the next message").to_owned()];
        if let Some(offer) = offer {
            lines.push(attachments::recipient(language, offer));
            if images {
                lines.push(attachments::support(language, true, offer.images).into());
            }
            if !self.files.iter().all(LocalFile::is_image) {
                lines.push(attachments::support(language, false, offer.documents).into());
            }
        }
        let at = self.file_at.min(self.files.len() - 1);
        let start = at
            .saturating_sub(FILE_ROWS / 2)
            .min(self.files.len().saturating_sub(FILE_ROWS));
        let shown = self.files.iter().enumerate().skip(start).take(FILE_ROWS);
        lines.extend(shown.map(|(index, file)| {
            format!(
                "{} [{}] {}",
                if index == at { "›" } else { " " },
                index + 1,
                attachments::describe(language, file)
            )
        }));
        if self.files.len() > FILE_ROWS {
            lines.push(attachments::more(language, self.files.len() - FILE_ROWS));
        }
        if let Some(total) = attachments::total(&self.files) {
            lines.push(tr_args(
                "uia_attachments.total",
                "Together: {size}",
                &[("size", &attachments::size_text(language, total))],
            ));
        }
        if images {
            lines.push(attachments::metadata_note(language).into());
        }
        lines.push(
            tr(
                "uia_attachments.file_keys",
                "Alt+↑↓ Choose · Alt+Delete Remove · Ctrl+A Add more",
            )
            .into(),
        );
        if self.draft.trim().is_empty() {
            lines.push(
                tr(
                    "uia_attachments.needs_text",
                    "A message with files also needs text.",
                )
                .into(),
            );
        }
        lines
    }

    /// The message with its files, facts and choice in one request.
    pub(super) fn file_message(&self, text: &str, review: &str) -> Command {
        Command::Domain(Domain::Attachments(Action::Send(Box::new(Message {
            text: Zeroizing::new(text.to_owned()),
            facts: self.facts.clone(),
            choice: self.choice,
            files: self.files.clone(),
            review: review.to_owned(),
            document: self.document,
        }))))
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

    fn file(path: &str) -> Result<LocalFile, LocalIssue> {
        match path.strip_prefix("/private/") {
            Some(name) => attachments::prepare(name, Zeroizing::new(name.as_bytes().to_vec())),
            None => Err(LocalIssue::Unavailable),
        }
    }

    fn offered(documents: AssistantAttachmentSupport) -> Screen {
        let mut screen = Screen {
            reader: Some(reader),
            ..Screen::default()
        };
        screen.view = View {
            submit_review: Some("proof".into()),
            file_offer: Some(attachments::FileOffer {
                reader: file,
                host: "studio".into(),
                provider: None,
                model: None,
                images: AssistantAttachmentSupport::Unknown,
                documents,
            }),
            ..View::default()
        };
        screen
    }

    fn pick(screen: &mut Screen, path: &str) {
        screen.picker = Some(Picker::new(true));
        screen.insert(path);
        screen.document_key(key(KeyCode::Enter));
    }

    #[test]
    fn an_attached_file_travels_without_its_path() {
        let mut screen = offered(AssistantAttachmentSupport::Unknown);
        screen.insert("question");
        pick(&mut screen, "/private/plan.txt");
        assert!(screen.picker.is_none());
        assert_eq!(screen.draft.as_str(), "question");
        assert!(!screen.file_lines().join("\n").contains("private"));
        let Command::Domain(Domain::Attachments(Action::Send(message))) =
            screen.file_message("question", "proof")
        else {
            unreachable!("a message with files is one request")
        };
        assert_eq!(message.text.as_str(), "question");
        assert_eq!(message.review, "proof");
        let sent: Vec<_> = message
            .files
            .iter()
            .map(|f| (f.name(), f.bytes()))
            .collect();
        assert_eq!(sent, [("plan.txt", b"plan.txt".as_slice())]);
    }

    #[test]
    fn a_refused_file_keeps_the_picker_and_names_no_path() {
        let mut screen = offered(AssistantAttachmentSupport::Unknown);
        pick(&mut screen, "/elsewhere/secret");
        assert!(screen.files.is_empty() && screen.picker.is_some());
        assert!(!screen.hint.is_empty() && !screen.hint.contains("secret"));

        let mut screen = offered(AssistantAttachmentSupport::Unsupported);
        pick(&mut screen, "/private/plan.txt");
        assert!(screen.files.is_empty() && screen.picker.is_some());
        assert!(!screen.hint.is_empty());
    }

    #[test]
    fn every_marked_file_can_be_removed() {
        let mut screen = offered(AssistantAttachmentSupport::Supported);
        for name in ["/private/a", "/private/b", "/private/c"] {
            pick(&mut screen, name);
        }
        let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
        assert!(!screen.file_key(key(KeyCode::Up)));
        assert!(screen.file_key(alt(KeyCode::Up)));
        assert!(screen.file_key(alt(KeyCode::Delete)));
        let names: Vec<_> = screen.files.iter().map(LocalFile::name).collect();
        assert_eq!(names, ["a", "c"]);
        assert!(screen.file_key(alt(KeyCode::Backspace)));
        assert!(screen.file_key(alt(KeyCode::Backspace)));
        assert!(screen.files.is_empty());
        assert!(!screen.file_key(alt(KeyCode::Delete)));
    }

    #[test]
    fn the_file_itself_is_a_choice_only_with_an_offer() {
        let mut plain = Picker::default();
        plain.left(false);
        assert!(!plain.attach && matches!(plain.kind, DocumentKind::Text));
        plain.right(false);
        assert!(!plain.attach && matches!(plain.kind, DocumentKind::File));

        let mut offered = Picker::new(true);
        for kind in [DocumentKind::File, DocumentKind::Image, DocumentKind::Text] {
            offered.right(true);
            assert!(!offered.attach);
            assert_eq!(offered.kind as u8, kind as u8);
        }
        offered.right(true);
        assert!(offered.attach);
        offered.left(true);
        assert!(!offered.attach && matches!(offered.kind, DocumentKind::Text));
        assert!(Screen::default().file_lines().is_empty());
    }
}

//! `/settings` and the confirmation of a change the host has parked.
//!
//! The driver keeps the challenge and sends its confirmation once. This side
//! parses the command, shows the complete text of the host and asks for a short
//! code from the dialog. That code is a check of intent on this terminal, not
//! a second factor: whoever can type here can read it. The host still decides
//! about the rights of the connection.
//!
//! What is typed stays in a wiped buffer. It reaches neither the composer, the
//! history, an export nor a log.

use std::rc::Rc;

use crossterm::event::KeyEventKind;
use harw_config::UiLanguage;
use harw_protocol::session_wire::{ConfigEntry, StepUpChallenge, refusal_codes};
use ratatui::buffer::Buffer;
use zeroize::{Zeroize, Zeroizing};

use super::*;
use crate::dialog_frame::{
    BodyScroll, DialogContent, MIN_LAYOUT_HEIGHT, MIN_LAYOUT_WIDTH, PinnedRow, render_dialog,
};
use crate::overlay_view::{OverlayOutcome, OverlayView};

/// Characters of the challenge ID that have to be typed.
const CODE_CHARS: usize = 6;
/// The buffer never grows, so no copy of the input is left behind.
const INPUT_CAPACITY: usize = 64;
/// Shown for any input; it does not tell the length.
const MASK: &str = "••••••••";

/// `/settings` as typed. Without `Debug`, because it can hold a value.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum SettingsRequest {
    /// Every setting, or only this one.
    Show(Option<String>),
    Set {
        key: String,
        value: String,
    },
    Reset(String),
}

impl SettingsRequest {
    fn parse(argument: &str) -> Option<Self> {
        let words: Vec<&str> = argument.split_whitespace().collect();
        match words.as_slice() {
            [] | ["show"] => Some(Self::Show(None)),
            ["show", key] => Some(Self::Show(Some((*key).to_owned()))),
            ["set", key, value] => Some(Self::Set {
                key: (*key).to_owned(),
                value: (*value).to_owned(),
            }),
            ["reset", key] => Some(Self::Reset((*key).to_owned())),
            _ => None,
        }
    }
}

/// What the driver reports about the model, the settings or a confirmation.
/// Untranslated, because the driver has no language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ControlNote {
    /// The connection has no right to change the model.
    ModelDenied,
    CatalogUnavailable,
    Models(Vec<String>),
    SettingsDenied,
    SettingsUnavailable,
    /// Another change still waits for its confirmation.
    Pending,
    /// The host asks for a confirmation this connection cannot give.
    Unsupported,
    /// The challenge is damaged or belongs to something else.
    Invalid,
    /// The parked change went with its connection or chat.
    Gone,
    Expired,
    Cancelled,
    Confirmed {
        next_session: bool,
    },
    Refused {
        code: Option<String>,
        text: String,
    },
}

impl ControlNote {
    pub(crate) fn text(&self, language: UiLanguage) -> String {
        let (key, english) = match self {
            Self::ModelDenied => (
                "dialogs.control_model_denied",
                "This connection may not change the model. Nothing was sent.",
            ),
            Self::CatalogUnavailable => (
                "dialogs.control_catalog_unavailable",
                "The host did not provide its model list.",
            ),
            Self::Models(models) if models.is_empty() => (
                "dialogs.control_models_none",
                "The host has no models configured.",
            ),
            Self::Models(models) => {
                let models: Vec<String> = models.iter().map(|key| sanitize_inline(key)).collect();
                return tr_args_for(
                    language,
                    "dialogs.control_models",
                    "Available models: {models}",
                    &[("models", &models.join(", "))],
                );
            }
            Self::SettingsDenied => (
                "dialogs.control_settings_denied",
                "This connection may read settings but not change them. Nothing was sent.",
            ),
            Self::SettingsUnavailable => (
                "dialogs.control_settings_unavailable",
                "The host did not provide these settings.",
            ),
            Self::Pending => (
                "dialogs.stepup_pending",
                "Another change still waits for confirmation. Confirm or cancel it first.",
            ),
            Self::Unsupported => (
                "dialogs.stepup_unsupported",
                "The host asks for a confirmation that this connection cannot give. Nothing was changed.",
            ),
            Self::Invalid => (
                "dialogs.stepup_invalid",
                "The host's request for confirmation is not valid. Nothing was confirmed.",
            ),
            Self::Gone => (
                "dialogs.stepup_gone",
                "The request for confirmation no longer exists. Nothing was confirmed.",
            ),
            Self::Expired => (
                "dialogs.stepup_expired",
                "The time for the confirmation is over. Nothing was changed.",
            ),
            Self::Cancelled => (
                "dialogs.stepup_cancelled",
                "Cancelled. Nothing was changed.",
            ),
            Self::Confirmed {
                next_session: false,
            } => ("dialogs.stepup_confirmed", "Confirmed and saved."),
            Self::Confirmed { next_session: true } => (
                "dialogs.stepup_confirmed_next",
                "Confirmed and saved. It applies from the next session.",
            ),
            Self::Refused { code, text } => match code.as_deref() {
                Some(refusal_codes::STALE) => (
                    "dialogs.stepup_stale",
                    "The value changed or the confirmation is no longer valid. Nothing was changed. Enter the command again.",
                ),
                Some(refusal_codes::STEPUP_DISABLED) => (
                    "dialogs.stepup_disabled",
                    "Changes that need a confirmation are turned off on this host. Nothing was changed.",
                ),
                Some(refusal_codes::NOT_AVAILABLE) => (
                    "dialogs.stepup_not_available",
                    "This is not available on this host. Nothing was changed.",
                ),
                _ => {
                    return tr_args_for(
                        language,
                        "dialogs.stepup_refused",
                        "The host refused this: {reason}",
                        &[("reason", &sanitize_inline(text))],
                    );
                }
            },
        };
        tr_for(language, key, english).to_owned()
    }
}

/// What an event in the open dialog asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Ignored,
    Redraw,
    Cancel,
    Confirm,
}

/// One challenge on the screen. The View owns it, and the overlay shares it
/// while the dialog is visible.
pub(super) struct Panel {
    reference: AttachmentRef,
    stepup_id: String,
    action: String,
    target: String,
    text: Vec<String>,
    expires_at: jiff::Timestamp,
    language: UiLanguage,
    code: String,
    input: RefCell<Zeroizing<Vec<u8>>>,
    wrong: Cell<bool>,
    /// Since when the dialog is readable. Earlier keys do not count.
    shown: Cell<Option<Instant>>,
    drawn: Cell<bool>,
    scroll: BodyScroll,
}

impl std::fmt::Debug for Panel {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Confirmation")
    }
}

impl Panel {
    fn new(reference: AttachmentRef, challenge: StepUpChallenge, language: UiLanguage) -> Rc<Self> {
        Rc::new(Self {
            reference,
            code: challenge.stepup_id.chars().take(CODE_CHARS).collect(),
            stepup_id: challenge.stepup_id,
            action: sanitize_inline(&challenge.action),
            target: sanitize_inline(&challenge.target),
            text: challenge.text.lines().map(sanitize_inline).collect(),
            expires_at: challenge.expires_at,
            language,
            input: RefCell::new(Zeroizing::new(Vec::with_capacity(INPUT_CAPACITY))),
            wrong: Cell::new(false),
            shown: Cell::new(None),
            drawn: Cell::new(false),
            scroll: BodyScroll::default(),
        })
    }

    fn is_expired(&self) -> bool {
        self.expires_at <= jiff::Timestamp::now()
    }

    /// Back to the state before the first frame.
    fn rearm(&self) {
        self.input.borrow_mut().zeroize();
        self.wrong.set(false);
        self.shown.set(None);
        self.drawn.set(false);
        self.scroll.reset();
    }

    /// Takes every event while the dialog is open. Cancelling is always
    /// possible; anything else only after the dialog could be read.
    fn input(&self, event: TuiEvent, at: Option<Instant>) -> Step {
        let key = match event {
            TuiEvent::Key(key) => key,
            TuiEvent::Mouse(mouse) => {
                return if self.scroll.handle_wheel(mouse.kind) {
                    Step::Redraw
                } else {
                    Step::Ignored
                };
            }
            TuiEvent::Paste(text) => {
                drop(Zeroizing::new(text));
                return Step::Ignored;
            }
            TuiEvent::Resize(..) | TuiEvent::Draw => return Step::Ignored,
        };
        if key.kind == KeyEventKind::Release {
            return Step::Ignored;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc
            || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D')))
        {
            self.input.borrow_mut().zeroize();
            return Step::Cancel;
        }
        let armed = self.shown.get().zip(at).is_some_and(|(shown, at)| {
            approval_dialog_key_is_armed(key, at.saturating_duration_since(shown))
        });
        if !armed || key.kind != KeyEventKind::Press {
            return Step::Ignored;
        }
        if self.scroll.handle_key(&key) {
            return Step::Redraw;
        }
        let mut input = self.input.borrow_mut();
        match key.code {
            KeyCode::Enter => {
                let matches = input.eq_ignore_ascii_case(self.code.as_bytes());
                input.zeroize();
                self.wrong.set(!matches);
                // The next tick closes an expired dialog.
                if matches && !self.is_expired() {
                    return Step::Confirm;
                }
            }
            KeyCode::Backspace => {
                while input.pop().is_some_and(|byte| byte & 0xC0 == 0x80) {}
                self.wrong.set(false);
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                input.zeroize();
                self.wrong.set(false);
            }
            KeyCode::Char(typed)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if input.len() + typed.len_utf8() <= INPUT_CAPACITY {
                    input.extend(typed.encode_utf8(&mut [0; 4]).bytes());
                }
                self.wrong.set(false);
            }
            _ => return Step::Ignored,
        }
        Step::Redraw
    }

    fn content(&self, theme: style::Theme) -> DialogContent {
        let language = self.language;
        let seconds = self
            .expires_at
            .as_second()
            .saturating_sub(jiff::Timestamp::now().as_second())
            .max(0);
        let mut body = vec![
            Line::from(tr_args_for(
                language,
                "dialogs.stepup_action",
                "Action: {action}",
                &[("action", &self.action)],
            )),
            Line::from(tr_args_for(
                language,
                "dialogs.stepup_target",
                "Target: {target}",
                &[("target", &self.target)],
            )),
        ];
        body.extend(self.text.iter().cloned().map(Line::from));
        body.push(Line::styled(
            tr_args_for(
                language,
                "dialogs.stepup_expires",
                "Expires in {seconds} s",
                &[("seconds", &seconds.to_string())],
            ),
            style::dim_style(theme),
        ));
        let mask = if self.input.borrow().is_empty() {
            tr_for(language, "dialogs.stepup_empty", "(empty)")
        } else {
            MASK
        };
        let mut pinned = vec![
            PinnedRow::padding(),
            PinnedRow::content(Line::styled(
                tr_args_for(
                    language,
                    "dialogs.stepup_prompt",
                    "Type {code} to confirm",
                    &[("code", &self.code)],
                ),
                style::warning_style(theme),
            )),
            PinnedRow::content(tr_args_for(
                language,
                "dialogs.stepup_input",
                "Code: {mask}",
                &[("mask", mask)],
            )),
        ];
        if self.wrong.get() {
            pinned.push(PinnedRow::content(Line::styled(
                tr_for(
                    language,
                    "dialogs.stepup_mismatch",
                    "The code does not match. Nothing was sent.",
                ),
                style::error_style(theme),
            )));
        }
        pinned.push(PinnedRow::content(Line::styled(
            tr_for(
                language,
                "dialogs.stepup_keys",
                "Enter confirm · Esc cancel",
            ),
            style::dim_style(theme),
        )));
        DialogContent { body, pinned }
    }
}

impl OverlayView for Rc<Panel> {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: style::Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(style::warning_style(theme))
            .title(tr_for(
                self.language,
                "dialogs.stepup_title",
                " Confirm this change ",
            ));
        render_dialog(
            block,
            area,
            buf,
            &self.content(theme),
            &self.scroll,
            style::dim_style(theme),
        );
        self.drawn
            .set(area.width >= MIN_LAYOUT_WIDTH && area.height >= MIN_LAYOUT_HEIGHT);
    }

    /// The View takes the keys before any shared routing.
    fn on_key(&mut self, _: KeyEvent) -> OverlayOutcome {
        OverlayOutcome::Stay
    }
}

impl View {
    pub(super) fn control_note(&self, app: &mut ChatApp, note: &ControlNote) {
        Self::notice(app, &note.text(app.language));
    }

    /// The action for `/settings`, or a usage note.
    pub(super) fn settings_command(
        &self,
        app: &mut ChatApp,
        reference: AttachmentRef,
        argument: &str,
        line: &str,
    ) -> Option<Action> {
        let Some(request) = SettingsRequest::parse(argument) else {
            let usage = tr_for(
                app.language,
                "dialogs.control_settings_usage",
                "Use /settings, /settings show <key>, /settings set <key> <value> or /settings reset <key>.",
            );
            Self::notice(app, usage);
            return None;
        };
        Some(Action::Settings(reference, request, line.to_owned()))
    }

    pub(super) fn settings_rows(&self, app: &mut ChatApp, entries: &[ConfigEntry]) {
        for entry in entries {
            let row = format!("{} = {}", entry.key, entry.value);
            // One line: a value must not look like a notice of its own.
            Self::notice(app, &sanitize_inline(&row));
            if !entry.choices.is_empty() {
                let choices = tr_args_for(
                    app.language,
                    "dialogs.control_settings_choices",
                    "Choices: {choices}",
                    &[("choices", &entry.choices.join(", "))],
                );
                Self::notice(app, &sanitize_inline(&choices));
            }
            if entry.apply == "next_session" {
                let next = tr_for(
                    app.language,
                    "dialogs.control_settings_next",
                    "Applies from the next session.",
                );
                Self::notice(app, next);
            }
        }
    }

    pub(super) fn open_stepup(
        &mut self,
        app: &mut ChatApp,
        reference: AttachmentRef,
        challenge: StepUpChallenge,
    ) {
        self.close_stepup(app, None);
        self.stepup = Some(Panel::new(reference, challenge, app.language));
        self.show_stepup(app);
    }

    /// Puts the waiting dialog on the screen unless something else is there.
    /// An approval or a question of the running turn always goes first.
    fn show_stepup(&self, app: &mut ChatApp) {
        if let Some(panel) = &self.stepup
            && app.session_ui.overlay.is_none()
            && app.approval.pending_approval_dialog.is_none()
            && self.question.is_none()
        {
            panel.rearm();
            app.open_overlay_view(Box::new(Rc::clone(panel)));
            app.viewport.full_redraw.set(true);
        }
    }

    /// Drops the dialog, visible or not, and says why.
    pub(super) fn close_stepup(&mut self, app: &mut ChatApp, note: Option<ControlNote>) {
        let visible = self.stepup_visible();
        if self.stepup.take().is_none() {
            return;
        }
        if visible {
            app.session_ui.overlay = None;
            app.viewport.full_redraw.set(true);
        }
        if let Some(note) = note {
            self.control_note(app, &note);
        }
    }

    /// Only the overlay holds a second reference to the dialog.
    pub(super) fn stepup_visible(&self) -> bool {
        self.stepup
            .as_ref()
            .is_some_and(|panel| Rc::strong_count(panel) > 1)
    }

    pub(super) fn stepup_event(
        &mut self,
        app: &mut ChatApp,
        event: TuiEvent,
        input_time: Option<Instant>,
        driver: &Driver,
    ) -> bool {
        let Some(panel) = &self.stepup else {
            return false;
        };
        let step = panel.input(event, input_time);
        let (reference, id) = (panel.reference.clone(), panel.stepup_id.clone());
        match step {
            Step::Ignored => return false,
            Step::Redraw => {}
            Step::Cancel => {
                app.session_ui.pending_quit = None;
                self.close_stepup(app, None);
                self.send(app, driver, Action::StepUpCancel(reference, id));
            }
            Step::Confirm => {
                // An action that was not queued leaves the dialog open.
                if self.send(app, driver, Action::StepUpConfirm(reference, id)) {
                    self.close_stepup(app, None);
                }
            }
        }
        true
    }

    /// The dialog was on the last frame, or it has to be read again.
    pub(super) fn stepup_drawn(&self) {
        if let Some(panel) = &self.stepup {
            let shown = (panel.drawn.replace(false) && self.stepup_visible())
                .then(|| panel.shown.get().unwrap_or_else(Instant::now));
            panel.shown.set(shown);
        }
    }

    /// The size changed, so the dialog counts as unread.
    pub(super) fn stepup_resized(&self) {
        if let Some(panel) = &self.stepup {
            panel.shown.set(None);
        }
    }

    pub(super) fn stepup_tick(&mut self, app: &mut ChatApp) -> bool {
        let Some(panel) = &self.stepup else {
            return false;
        };
        if panel.is_expired() {
            self.close_stepup(app, Some(ControlNote::Expired));
        } else if !self.stepup_visible() {
            self.show_stepup(app);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::{PortError, PortFuture, SessionPort};

    use super::*;
    use crate::hosted::HostedMutation;
    use crate::overlay_view::buffer_text;
    use crate::test_support::{TestError, TestResult, ctx};

    const ID: &str = "abc123ffffffffffffffffffffffffff";
    const AREA: Rect = Rect::new(0, 0, 60, 20);

    /// Never connects, so the driver only queues what the View sends.
    struct Nowhere;

    impl HostedConnector for Nowhere {
        fn alias(&self) -> &str {
            "worker"
        }
        fn node(&self) -> &str {
            "worker"
        }
        fn verify(&self) -> Result<(), PortError> {
            Ok(())
        }
        fn workers(&self) -> Result<Vec<Arc<dyn HostedConnector>>, PortError> {
            Ok(Vec::new())
        }
        fn verify_caller(&self) -> PortFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn begin_mutation(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<Box<dyn HostedMutation>, PortError> {
            Err(PortError::NotFound)
        }
        fn receipts(&self) -> Result<Vec<String>, PortError> {
            Ok(Vec::new())
        }
        fn review(&self, _: &str) -> Result<(), PortError> {
            Ok(())
        }
        fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>> {
            Box::pin(std::future::pending())
        }
    }

    fn challenge(seconds: i64) -> TestResult<StepUpChallenge> {
        Ok(StepUpChallenge {
            stepup_id: ID.to_owned(),
            action: "config.set".to_owned(),
            target: "tui.theme".to_owned(),
            text: "config.set tui.theme:\nauto -> dark".to_owned(),
            nonce: "1".repeat(64),
            hash: "2".repeat(64),
            expires_at: jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_secs(seconds))
                .map_err(ctx("expiry"))?,
        })
    }

    /// An attached view with an open dialog.
    fn view(seconds: i64) -> TestResult<(View, ChatApp, AttachmentRef)> {
        let visit = Visit::new();
        let mut view = View::new("worker".into(), visit.clone());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let target = AttachmentRef::for_test(visit, SessionId::new());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&target, true)),
        );
        app.session_ui.export_entries.clear();
        app.language = UiLanguage::English;
        view.apply(
            &mut app,
            DriverEvent::StepUp(target.clone(), Box::new(challenge(seconds)?)),
        );
        Ok((view, app, target))
    }

    /// Draws the dialog as the chat loop does.
    fn draw(view: &mut View, app: &mut ChatApp) -> TestResult<String> {
        let mut buffer = Buffer::empty(AREA);
        view.stepup
            .as_ref()
            .ok_or(TestError::Missing("dialog"))?
            .render(AREA, &mut buffer, app.theme);
        view.did_draw(app);
        Ok(buffer_text(&buffer))
    }

    fn key(code: KeyCode) -> TuiEvent {
        TuiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(panel: &Panel, text: &str, at: Instant) {
        for letter in text.chars() {
            panel.input(key(KeyCode::Char(letter)), Some(at));
        }
    }

    fn system(app: &ChatApp) -> Vec<&str> {
        app.session_ui
            .export_entries
            .iter()
            .filter_map(|entry| match entry {
                ExportEntry::System(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn settings_lines_are_read_exactly() {
        let set = SettingsRequest::Set {
            key: "tui.theme".to_owned(),
            value: "dark".to_owned(),
        };
        for (line, expected) in [
            ("", Some(SettingsRequest::Show(None))),
            ("show", Some(SettingsRequest::Show(None))),
            (
                "show tui.theme",
                Some(SettingsRequest::Show(Some("tui.theme".to_owned()))),
            ),
            ("set tui.theme  dark", Some(set)),
            (
                "reset tui.theme",
                Some(SettingsRequest::Reset("tui.theme".to_owned())),
            ),
            ("set tui.theme", None),
            ("set tui.theme dark now", None),
            ("reset", None),
            ("tui.theme", None),
        ] {
            assert!(SettingsRequest::parse(line) == expected, "{line}");
        }
    }

    #[test]
    fn keys_count_only_after_the_dialog_could_be_read() -> TestResult {
        let (mut view, mut app, _) = view(60)?;
        let panel = view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?;
        let late = Instant::now() + Duration::from_secs(60);
        // Not drawn yet.
        typed(panel, "abc123", late);
        assert_eq!(panel.input(key(KeyCode::Enter), Some(late)), Step::Ignored);

        draw(&mut view, &mut app)?;
        let panel = view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?;
        let shown = panel.shown.get().ok_or(TestError::Missing("shown"))?;
        typed(panel, "abc123", shown);
        assert!(panel.input.borrow().is_empty());
        let armed = shown + APPROVAL_ARMING_DELAY;
        typed(panel, "ABC123", armed);
        assert_eq!(panel.input(key(KeyCode::Enter), Some(armed)), Step::Confirm);

        // A later frame keeps the time, a frame without the dialog does not.
        draw(&mut view, &mut app)?;
        let panel = view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?;
        assert_eq!(panel.shown.get(), Some(shown));
        view.did_draw(&mut app);
        let panel = view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?;
        assert_eq!(panel.shown.get(), None);
        Ok(())
    }

    #[test]
    fn a_wrong_code_and_a_paste_confirm_nothing() -> TestResult {
        let (mut view, mut app, _) = view(60)?;
        draw(&mut view, &mut app)?;
        let panel = view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?;
        let armed = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            panel.input(TuiEvent::Paste("abc123".to_owned()), Some(armed)),
            Step::Ignored
        );
        assert!(panel.input.borrow().is_empty());
        typed(panel, "abc12é", armed);
        panel.input(key(KeyCode::Backspace), Some(armed));
        assert_eq!(panel.input.borrow().as_slice(), b"abc12");
        assert_eq!(panel.input(key(KeyCode::Enter), Some(armed)), Step::Redraw);
        assert!(panel.input.borrow().is_empty() && panel.wrong.get());
        typed(panel, &"x".repeat(INPUT_CAPACITY + 9), armed);
        assert_eq!(panel.input.borrow().len(), INPUT_CAPACITY);
        assert!(!panel.wrong.get());

        // An expired challenge is not confirmed either.
        let expired = Panel::new(panel.reference.clone(), challenge(-1)?, UiLanguage::English);
        expired.shown.set(panel.shown.get());
        typed(&expired, "abc123", armed);
        assert_eq!(
            expired.input(key(KeyCode::Enter), Some(armed)),
            Step::Redraw
        );
        Ok(())
    }

    #[test]
    fn the_dialog_shows_the_text_of_the_host_but_never_the_input() -> TestResult {
        let (mut view, mut app, _) = view(60)?;
        draw(&mut view, &mut app)?;
        let panel = view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?;
        typed(panel, "zq7", Instant::now() + Duration::from_secs(5));
        assert_eq!(format!("{panel:?}"), "Confirmation");
        let screen = draw(&mut view, &mut app)?;
        for expected in ["config.set", "tui.theme", "auto -> dark", "abc123", MASK] {
            assert!(screen.contains(expected), "{expected}: {screen}");
        }
        assert!(!screen.contains("zq7"));
        assert!(!screen.contains(ID) && !screen.contains(&"1".repeat(8)));
        assert!(system(&app).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn nothing_typed_reaches_the_composer_and_escape_cancels() -> TestResult {
        let driver = Driver::start(Arc::new(Nowhere), None);
        let (bus, mut effects) = crate::events::harw_event_channel();
        for (code, text, open) in [
            (KeyCode::Enter, "abc124", true),
            (KeyCode::Enter, "abc123", false),
            (KeyCode::Esc, "abc123", false),
        ] {
            let (mut view, mut app, _) = view(60)?;
            // The visit of this driver, so its queue takes the action.
            view.visit = driver.initial_visit.clone();
            draw(&mut view, &mut app)?;
            let at = Some(Instant::now() + Duration::from_secs(5));
            for letter in text.chars() {
                view.handle_input(&mut app, key(KeyCode::Char(letter)), at, &bus, &driver);
            }
            view.handle_input(&mut app, TuiEvent::Paste("pasted".into()), at, &bus, &driver);
            view.handle_input(&mut app, key(code), at, &bus, &driver);
            assert_eq!(view.stepup_visible(), open, "{text}");
            assert_eq!(app.session_ui.overlay.is_some(), open, "{text}");
            assert!(app.interaction.input.text().is_empty());
            assert!(system(&app).is_empty());
            assert!(effects.try_recv().is_err());
        }
        Ok(())
    }

    #[test]
    fn something_more_urgent_hides_the_dialog_until_it_can_be_read_again() -> TestResult {
        let (mut view, mut app, _) = view(60)?;
        draw(&mut view, &mut app)?;
        let armed = Instant::now() + Duration::from_secs(5);
        typed(
            view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?,
            "abc",
            armed,
        );
        // What an arriving approval does to the overlay.
        app.session_ui.overlay = None;
        view.question = Some(question::Question::Unavailable);
        assert!(!view.stepup_visible());
        assert!(view.stepup_tick(&mut app));
        assert!(app.session_ui.overlay.is_none());

        view.question = None;
        assert!(view.stepup_tick(&mut app));
        assert!(view.stepup_visible());
        let panel = view.stepup.as_ref().ok_or(TestError::Missing("dialog"))?;
        assert!(panel.input.borrow().is_empty());
        assert_eq!(panel.shown.get(), None);
        assert_eq!(panel.input(key(KeyCode::Enter), Some(armed)), Step::Ignored);
        Ok(())
    }

    #[test]
    fn the_dialog_ends_with_its_time_its_connection_or_its_attachment() -> TestResult {
        let (mut late, mut app, _) = view(-1)?;
        assert!(late.stepup_tick(&mut app));
        assert!(late.stepup.is_none() && app.session_ui.overlay.is_none());
        assert_eq!(system(&app), [ControlNote::Expired.text(app.language)]);

        let (mut lost, mut app, _) = view(60)?;
        lost.apply(&mut app, DriverEvent::Connection("disconnected"));
        assert!(lost.stepup.is_none() && app.session_ui.overlay.is_none());

        let (mut renewed, mut app, target) = view(60)?;
        let next = AttachmentRef::for_test(renewed.visit.clone(), target.session.id.clone());
        renewed.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&next, false)),
        );
        assert!(renewed.stepup.is_none() && app.session_ui.overlay.is_none());
        // A challenge for the previous attachment opens nothing.
        renewed.apply(
            &mut app,
            DriverEvent::StepUp(target, Box::new(challenge(60)?)),
        );
        assert!(renewed.stepup.is_none());
        Ok(())
    }

    #[test]
    fn settings_show_their_choices_and_when_they_apply() -> TestResult {
        let (mut view, mut app, target) = view(60)?;
        let entry = ConfigEntry {
            key: "mode.default".to_owned(),
            value: "chat".to_owned(),
            choices: vec!["chat".to_owned(), "plan".to_owned()],
            scope: "profile".to_owned(),
            apply: "next_session".to_owned(),
        };
        view.apply(
            &mut app,
            DriverEvent::Settings(target.session, vec![entry]),
        );
        assert_eq!(
            system(&app),
            [
                "mode.default = chat",
                "Choices: chat, plan",
                "Applies from the next session.",
            ]
        );
        Ok(())
    }
}

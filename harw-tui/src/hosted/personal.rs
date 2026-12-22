//! Terminal for one remote personal Assistant. This renderer has no session
//! port, slash-command parser, shell completion or private-room fallback.

use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

use crate::i18n::{tr, tr_args};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use harw_protocol::uia::MAX_ASSISTANT_SUBMIT_TEXT_BYTES;
use ratatui::layout::Rect;
use tokio::sync::mpsc::{
    Receiver, Sender,
    error::{TryRecvError, TrySendError},
};
use unicode_segmentation::UnicodeSegmentation;
use zeroize::{Zeroize, Zeroizing};

mod documents;
pub use documents::{DocumentKind, DocumentReader};
mod notebook;
mod owner;
pub mod slots;
mod timing;
pub use owner::OwnerEditor;
pub use timing::{ReminderSource, TimingEditor, clock_minutes};
mod render;
pub use notebook::{NoteEditor, NotebookCommand};
use slots::{
    Domain,
    live::{Action as LiveAction, LivePhase, LiveUpdate},
};

/// Pause between two history reads after live replies.
const RELOAD_PAUSE: Duration = Duration::from_secs(2);

/// Typed inputs only. The driver validates every request against the live
/// selection and the exact reviewed snapshot or offer. No transport authority
/// is carried by a menu item.
#[derive(Clone)]
pub enum Command {
    Open,
    Inbox,
    MarkRead {
        review: String,
    },
    Directory,
    Select {
        instance: String,
        review: String,
    },
    Latest,
    Older,
    Continue(usize),
    Submit {
        text: Zeroizing<String>,
        review: String,
    },
    Settings,
    Setup,
    Notebook(NotebookCommand),
    SuggestNote {
        item: String,
        review: String,
        confirm: Option<String>,
    },
    EditNote(NoteEditor),
    Apply {
        index: usize,
        review: String,
    },
    Capabilities,
    Assigned,
    Endpoints {
        review: Option<String>,
    },
    Learning {
        action: harw_protocol::uia::AssistantLearningAction,
        deadline: Option<Instant>,
    },
    Memory {
        action: harw_protocol::uia::AssistantMemoryAction,
        review: Option<String>,
    },
    Planning {
        action: harw_protocol::uia::AssistantPlanningAction,
        review: Option<String>,
    },
    Scheduling {
        action: harw_protocol::uia::AssistantSchedulingAction,
        review: Option<String>,
        source: Option<ReminderSource>,
    },
    Automation {
        action: harw_protocol::uia::AssistantAutomationAction,
        review: Option<String>,
        source: Option<ReminderSource>,
    },
    Outreach {
        action: harw_protocol::uia::AssistantOutreachAction,
        review: Option<String>,
    },
    Persona,
    Lifecycle,
    Transition {
        pause: bool,
        review: String,
    },
    Receipt,
    Acknowledge {
        review: String,
    },
    Activity,
    FollowActivity {
        review: String,
        enable: bool,
    },
    Preview,
    Confirm {
        review: String,
    },
    WithdrawSelection {
        review: String,
    },
    /// Lists the configured servers. Only offered by a driver that manages
    /// several servers.
    Servers,
    /// Opens one server from exactly the reviewed list. Only offered by a
    /// driver that manages several servers.
    Server {
        alias: String,
        review: String,
    },
    /// One separately mounted function with its own typed inputs. The driver
    /// offers and accepts it only while the host provides the function.
    Domain(slots::Domain),
}

/// Supplies the driver for the Assistant pane. The TUI has no route of its own.
pub trait AssistantConnector: Send + Sync {
    /// Starts one independent driver. It ends when either channel closes.
    ///
    /// # Errors
    /// Returns display text if no driver could be started.
    fn open(
        &self,
        commands: Receiver<Command>,
        views: Sender<Result<View, String>>,
    ) -> Result<(), String>;

    /// Local document selection for the composer, if this client offers it.
    fn reader(&self) -> Option<DocumentReader> {
        None
    }
}

/// One visible, selectable row.
pub struct OptionRow {
    pub label: String,
    pub command: Command,
    /// Require a separate, deliberate keypress after showing the exact target.
    pub confirmation: Option<String>,
}

/// One stream per foreground view. Dropping that view drops its receiver.
/// No activity update is allowed to replace a message, prompt or draft.
#[derive(Clone)]
pub enum ActivityUpdate {
    Checking,
    Status { line: String, valid_until: Instant },
    Unavailable,
    Revoked,
}

/// Provisional reply beside a view. It never becomes part of the transcript.
pub struct LiveView {
    pub updates: tokio::sync::watch::Receiver<LiveUpdate>,
    /// The view of an own running send. The next view reports its result.
    pub sending: bool,
}

/// A replace-only projection. No previous assistant's messages survive an
/// authority failure, a directory change or a failed refresh.
#[derive(Default)]
pub struct View {
    pub title: String,
    pub subtitle: String,
    /// Confirmed display name of the selected assistant. `None` in a chooser
    /// or after an error.
    pub assistant: Option<String>,
    pub rows: Vec<String>,
    pub options: Vec<OptionRow>,
    /// Complete visible conversation items only. No notebook request occurs
    /// until the user picks one and explicitly requests its preview.
    pub note_choices: Vec<OptionRow>,
    pub status: String,
    pub older: bool,
    /// Exact local state a user can choose to remove.
    pub removal_review: Option<String>,
    /// Present only on the latest page of a currently writable conversation.
    pub submit_review: Option<String>,
    /// Allows background refresh of this page while the composer is empty.
    pub latest: bool,
    /// Optional, independent live status for the selected private job.
    pub activity: Option<tokio::sync::watch::Receiver<ActivityUpdate>>,
    /// Live text of the running reply, if the host offers it.
    pub live: Option<LiveView>,
    /// Conservative deadline measured before the authenticated request.
    pub valid_until: Option<Instant>,
    /// Retained independent operator visit. A stale or retired source
    /// withdraws its entire advisory projection, including menu actions.
    pub current_visit: Option<Box<dyn Fn() -> bool + Send>>,
}

impl View {
    #[must_use]
    pub fn expired(&self) -> bool {
        self.valid_until
            .is_some_and(|until| Instant::now() >= until)
            || self
                .current_visit
                .as_ref()
                .is_some_and(|current| !current())
    }

    /// Human-readable equivalent for the CLI. Escape control characters in
    /// every field, including message bodies supplied by authorized peers.
    #[must_use]
    pub fn text(&self) -> String {
        let options = self.options.iter().map(|row| row.label.as_str());
        [self.title.as_str(), self.subtitle.as_str()]
            .into_iter()
            .chain(self.rows.iter().map(String::as_str))
            .chain(options)
            .chain([self.status.as_str()])
            .filter(|value| !value.is_empty())
            .map(clean)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Overwrite a retired projection. `View` itself has no `Drop`, because its
/// fields are moved out in several places.
fn wipe(view: &mut View) {
    view.title.zeroize();
    view.subtitle.zeroize();
    view.assistant.zeroize();
    view.status.zeroize();
    view.rows.zeroize();
    for row in view.options.iter_mut().chain(&mut view.note_choices) {
        row.label.zeroize();
        row.confirmation.zeroize();
    }
    view.options.clear();
    view.note_choices.clear();
}

pub(crate) fn clean(value: &str) -> String {
    value.chars().map(display_char).collect()
}

fn display_char(ch: char) -> char {
    match ch {
        '\n' => '\n',
        '\t' => ' ',
        '\u{061c}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}' => '�',
        other if other.is_control() => '�',
        other => other,
    }
}

#[derive(Default)]
struct Screen {
    view: View,
    /// Cleaned, single-line name for the pane header. It also survives the
    /// wait for the next view of the same assistant.
    assistant: Option<String>,
    /// The view is the one built here for an error.
    failed: bool,
    waiting: bool,
    selected: usize,
    focus_changed: bool,
    confirmation: Option<(String, Command)>,
    scroll: usize,
    maximum: usize,
    page_step: usize,
    reviewed_end: bool,
    activity: Option<ActivityUpdate>,
    /// Provisional text, wiped with its last holder.
    live: Option<LiveUpdate>,
    draft: Zeroizing<String>,
    editor: Option<NoteEditor>,
    reader: Option<DocumentReader>,
    picker: Option<documents::Picker>,
    document: bool,
    cursor: usize,
    hint: String,
}

impl Screen {
    fn request(&mut self, command: Command, sender: &Sender<Command>) -> Result<(), String> {
        // These requests may lead to another assistant.
        let leaves = matches!(
            &command,
            Command::Directory
                | Command::Servers
                | Command::Server { .. }
                | Command::Select { .. }
                | Command::WithdrawSelection { .. }
        );
        match sender.try_send(command) {
            Ok(()) => {}
            // A stop or withdraw is still on its way to the driver.
            Err(TrySendError::Full(command)) => {
                if let Command::Submit { text, .. } = command {
                    self.cursor = text.len();
                    self.draft = text;
                }
                self.hint = busy().into();
                return Ok(());
            }
            Err(TrySendError::Closed(_)) => {
                return Err(tr("personal.disconnected", "The connection closed.").into());
            }
        }
        wipe(&mut self.view);
        if leaves {
            self.assistant.zeroize();
        }
        *self = Self {
            waiting: true,
            reader: self.reader,
            assistant: self.assistant.take(),
            ..Self::default()
        };
        Ok(())
    }

    /// Sends a stop or withdraw and keeps the view, the text and the draft.
    fn control(&mut self, command: Command, sender: &Sender<Command>) -> Result<(), String> {
        match sender.try_send(command) {
            Ok(()) => {
                // One key press asks once. The driver reports the outcome.
                if let Some(live) = &mut self.live {
                    live.can_stop = false;
                    live.can_withdraw = false;
                }
                self.hint.clear();
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                self.hint = busy().into();
                Ok(())
            }
            Err(TrySendError::Closed(_)) => {
                Err(tr("personal.disconnected", "The connection closed.").into())
            }
        }
    }

    /// Whether an own send runs. Its composer only collects the next draft.
    fn sending(&self) -> bool {
        self.view.live.as_ref().is_some_and(|live| live.sending)
    }

    fn show(&mut self, result: Result<View, String>) {
        let failed = result.is_err();
        let view = result.unwrap_or_else(|error| View {
            title: tr("personal.closed", "Personal UIA · View closed").into(),
            rows: vec![error],
            status: tr(
                "personal.retry",
                "F2 Choose · F5 Reload history · Ctrl+Q Quit",
            )
            .into(),
            ..View::default()
        });
        let newest = view.latest || view.live.as_ref().is_some_and(|live| live.sending);
        let scroll = if newest { usize::MAX } else { 0 };
        let assistant = view
            .assistant
            .as_deref()
            .map(|name| clean(name).replace('\n', " "));
        // A draft typed during a send stays with this conversation only.
        let keep = self.sending()
            && view.submit_review.is_some()
            && assistant.is_some()
            && assistant == self.assistant;
        let (draft, cursor) = if keep {
            (std::mem::take(&mut self.draft), self.cursor)
        } else {
            Default::default()
        };
        wipe(&mut self.view);
        self.assistant.zeroize();
        *self = Self {
            view,
            assistant,
            failed,
            scroll,
            draft,
            cursor,
            reader: self.reader,
            ..Self::default()
        };
    }

    fn read_activity(&mut self) -> bool {
        let Some(channel) = &mut self.view.activity else {
            return false;
        };
        let expired = matches!(&self.activity, Some(ActivityUpdate::Status { valid_until, .. }) if Instant::now() >= *valid_until);
        let closed = match channel.has_changed() {
            Ok(false) if !expired && self.activity.is_some() => return false,
            Ok(_) => false,
            Err(_) => true,
        };
        let update = channel.borrow_and_update().clone();
        if matches!(update, ActivityUpdate::Revoked) {
            self.show(Err(
                tr("personal.expired", "View expired. Open it again.").into()
            ));
            return true;
        }
        let expired = matches!(&update, ActivityUpdate::Status { valid_until, .. } if Instant::now() >= *valid_until);
        if closed {
            self.view.activity = None;
        }
        self.activity = Some(if closed || expired {
            ActivityUpdate::Unavailable
        } else {
            update
        });
        true
    }

    /// Adopts the newest live state. A closed stream keeps no text.
    fn read_live(&mut self) -> bool {
        let Some(stream) = &mut self.view.live else {
            return false;
        };
        let closed = match stream.updates.has_changed() {
            Ok(false) if self.live.is_some() => return false,
            Ok(_) => false,
            Err(_) => true,
        };
        let mut update = stream.updates.borrow_and_update().clone();
        if update.phase == LivePhase::Revoked {
            self.show(Err(
                tr("personal.expired", "View expired. Open it again.").into()
            ));
            return true;
        }
        if closed {
            let silent = self
                .live
                .as_ref()
                .is_some_and(|live| live.phase == LivePhase::Idle && live.turn.is_none());
            if !stream.sending {
                self.view.live = None;
            } else if silent {
                return false;
            }
            update = LiveUpdate::default();
        }
        // Follow the end of the text only for a reader who is already there.
        if self.confirmation.is_none() && self.scroll >= self.maximum {
            self.scroll = usize::MAX;
        }
        self.live = Some(update);
        true
    }

    /// Whether a live reply ended and nothing here would be lost by loading
    /// the saved history.
    fn wants_history(&self) -> bool {
        !self.waiting
            && !self.sending()
            && self.view.latest
            && self.draft.is_empty()
            && self.confirmation.is_none()
            && self.picker.is_none()
            && self.editor.is_none()
            && self.live.as_ref().is_some_and(|live| {
                matches!(
                    live.phase,
                    LivePhase::Saved | LivePhase::Stopped | LivePhase::Failed | LivePhase::Reload
                )
            })
    }

    /// The one control the live view offers now.
    fn live_control(&mut self) -> Option<Command> {
        let live = self.live.as_ref();
        let action = if live.is_some_and(|live| live.can_withdraw) {
            Some(LiveAction::Withdraw)
        } else {
            live.filter(|live| live.can_stop)
                .and_then(|live| live.turn)
                .map(|turn| LiveAction::Stop { turn })
        };
        if action.is_none() {
            self.hint = tr("uia_live.not_running", "This reply is no longer running.").into();
        }
        action.map(|action| Command::Domain(Domain::Live(action)))
    }

    fn insert(&mut self, value: &str) {
        if let Some(picker) = &mut self.picker {
            picker.insert(value);
            return;
        }
        if (self.view.submit_review.is_none() && self.editor.is_none() && !self.sending())
            || self.confirmation.is_some()
        {
            return;
        }
        let limit = self
            .editor
            .as_ref()
            .map_or(MAX_ASSISTANT_SUBMIT_TEXT_BYTES, NoteEditor::limit);
        if value.len() > limit.saturating_sub(self.draft.len())
            || value
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t'))
        {
            self.hint = tr_args(
                "personal.limit",
                "Up to {max} bytes · No control characters",
                &[("max", &limit.to_string())],
            );
            return;
        }
        let value = Zeroizing::new(value.replace("\r\n", "\n").replace('\r', "\n"));
        self.draft.insert_str(self.cursor, &value);
        self.cursor += value.len();
        self.hint.clear();
    }

    fn before(&self) -> usize {
        self.draft[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn after(&self) -> usize {
        self.cursor
            + self.draft[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn confirm(&mut self, prompt: String, command: Command) {
        self.confirmation = Some((prompt, command));
        self.scroll = 0;
        // The renderer must measure the actual prompt and viewport before
        // a confirmation key can authorize this action.
        self.maximum = usize::MAX;
        self.reviewed_end = false;
    }

    fn key(&mut self, key: KeyEvent) -> Option<Command> {
        if self.waiting || self.view.expired() || key.kind == KeyEventKind::Release {
            return None;
        }
        if self.picker.is_some() {
            self.document_key(key);
            return None;
        }
        let page_step = self.page_step.max(1);
        if self.confirmation.is_some() {
            let step = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                page_step
            } else {
                1
            };
            match key.code {
                KeyCode::PageUp | KeyCode::Up => {
                    self.scroll = self.scroll.saturating_sub(step);
                    return None;
                }
                KeyCode::PageDown | KeyCode::Down => {
                    self.scroll = self.scroll.saturating_add(step).min(self.maximum);
                    return None;
                }
                KeyCode::Char('y' | 'Y') if !self.reviewed_end || self.scroll < self.maximum => {
                    return None;
                }
                _ => {}
            }
            if key.kind == KeyEventKind::Press {
                let (_, command) = self.confirmation.take()?;
                if matches!(key.code, KeyCode::Char('y' | 'Y'))
                    && (key.modifiers - KeyModifiers::SHIFT).is_empty()
                {
                    return Some(command);
                }
            }
            return None;
        }
        if key.code == KeyCode::Char('x')
            && key.modifiers == KeyModifiers::CONTROL
            && self.view.live.is_some()
            && self.editor.is_none()
        {
            if key.kind == KeyEventKind::Press {
                return self.live_control();
            }
            return None;
        }
        if self.sending() && !edits_draft(key, self.draft.is_empty()) {
            self.hint = tr(
                "uia_live.draft_kept",
                "Your draft stays here until the reply has ended.",
            )
            .into();
            return None;
        }
        let count = self.view.options.len();
        self.focus_changed = matches!(key.code, KeyCode::Up | KeyCode::Down);
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        match key.code {
            KeyCode::Char('s')
                if key.modifiers == KeyModifiers::CONTROL
                    && key.kind == KeyEventKind::Press
                    && self.editor.is_none()
                    && self.draft.is_empty()
                    && !self.view.note_choices.is_empty() =>
            {
                self.view.options = std::mem::take(&mut self.view.note_choices);
                self.view.status = tr(
                    "personal.suggestion_pick_hint",
                    "↑↓ Choose a complete message · Enter Preview · F5 Return",
                )
                .into();
                self.view.rows.clear();
                self.view.submit_review = None;
                self.view.older = false;
                self.view.latest = false;
                self.selected = 0;
                self.scroll = 0;
                self.hint.clear();
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page_step),
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(page_step).min(self.maximum)
            }
            KeyCode::Up if count > 0 => self.selected = (self.selected + count - 1) % count,
            KeyCode::Down if count > 0 => self.selected = (self.selected + 1) % count,
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1).min(self.maximum),
            KeyCode::Left => self.cursor = self.before(),
            KeyCode::Right => self.cursor = self.after(),
            KeyCode::Backspace => {
                let from = self.before();
                self.draft.replace_range(from..self.cursor, "");
                self.cursor = from;
            }
            KeyCode::Char('d')
                if key.modifiers == KeyModifiers::CONTROL
                    && (self.editor.is_some() || !self.draft.is_empty()) =>
            {
                let to = self.after();
                self.draft.replace_range(self.cursor..to, "");
            }
            KeyCode::Delete => {
                let to = self.after();
                self.draft.replace_range(self.cursor..to, "");
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.draft.len(),
            KeyCode::Enter if key.modifiers == KeyModifiers::SHIFT => self.insert("\n"),
            KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => self.insert("\n"),
            KeyCode::Enter if self.editor.is_some() && key.kind == KeyEventKind::Press => {
                return self.review_note();
            }
            KeyCode::Char('a')
                if key.modifiers == KeyModifiers::CONTROL
                    && key.kind == KeyEventKind::Press
                    && self.reader.is_some()
                    && self.view.submit_review.is_some()
                    && self.editor.is_none() =>
            {
                self.picker = Some(documents::Picker::default());
                self.hint.clear();
            }
            KeyCode::Enter if !self.draft.trim().is_empty() && key.kind == KeyEventKind::Press => {
                if self.document {
                    self.review_document();
                    return None;
                }
                return Some(Command::Submit {
                    review: self.view.submit_review.clone()?,
                    text: std::mem::take(&mut self.draft),
                });
            }
            KeyCode::Enter if count > 0 && key.kind == KeyEventKind::Press => {
                let option = self.view.options.get(self.selected)?;
                if let Command::EditNote(editor) = &option.command {
                    self.edit_note(editor.clone());
                } else if let Some(question) = &option.confirmation {
                    self.confirm(question.clone(), option.command.clone());
                } else {
                    return Some(option.command.clone());
                }
            }
            KeyCode::Char(ch) if plain => self.insert(ch.encode_utf8(&mut [0; 4])),
            code if key.kind == KeyEventKind::Press => {
                let next = match code {
                    KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Assigned
                    }
                    KeyCode::Char('e') if key.modifiers == KeyModifiers::CONTROL => Command::Setup,
                    KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::learning()
                    }
                    KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::memory()
                    }
                    KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::planning()
                    }
                    KeyCode::Char('b') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::scheduling()
                    }
                    KeyCode::Char('o') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::outreach()
                    }
                    KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Endpoints { review: None }
                    }
                    KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Notebook(NotebookCommand::first_page())
                    }
                    KeyCode::Char('t') if key.modifiers == KeyModifiers::CONTROL => {
                        Command::Notebook(NotebookCommand::Scheduled {
                            offset: 0,
                            review: None,
                        })
                    }
                    KeyCode::F(1) => Command::Inbox,
                    KeyCode::F(2) => Command::Directory,
                    KeyCode::F(3) => Command::Settings,
                    KeyCode::F(4) => Command::Capabilities,
                    KeyCode::F(5) | KeyCode::Esc => Command::Latest,
                    KeyCode::F(6) if self.view.older => Command::Older,
                    KeyCode::F(7) => Command::Receipt,
                    KeyCode::F(8) => Command::Activity,
                    KeyCode::F(9) => Command::Persona,
                    KeyCode::F(10) => Command::Preview,
                    KeyCode::F(11) => Command::Lifecycle,
                    KeyCode::F(12) => {
                        self.confirm(
                            tr(
                                "personal.remove",
                                "Remove this selection and its local recovery data?",
                            )
                            .into(),
                            Command::WithdrawSelection {
                                review: self.view.removal_review.clone()?,
                            },
                        );
                        return None;
                    }
                    _ => return None,
                };
                if !self.draft.is_empty() {
                    self.confirm(
                        tr("personal.discard", "Discard the draft and switch views?").into(),
                        next,
                    );
                } else {
                    return Some(next);
                }
            }
            _ => {}
        }
        None
    }
}

fn busy() -> &'static str {
    tr("uia_live.busy", "The previous request is still running.")
}

/// Keys that only scroll or change the draft while an own send runs.
fn edits_draft(key: KeyEvent, empty: bool) -> bool {
    match key.code {
        KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::Backspace
        | KeyCode::Delete => true,
        KeyCode::Enter => key.modifiers == KeyModifiers::SHIFT,
        KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => true,
        KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => !empty,
        KeyCode::Char(_) => (key.modifiers - KeyModifiers::SHIFT).is_empty(),
        _ => false,
    }
}

/// Render in the foreground while a single independent driver handles SDK
/// calls. Closing cancels the caller's outstanding future. The driver stores
/// any uncertain send identity *before* dispatch.
///
/// # Errors
/// Returns a terminal or channel failure without leaking the previous frame.
pub fn run(
    language: harw_config::UiLanguage,
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
) -> Result<(), String> {
    crate::i18n::with_language(language, || run_terminal(sender, replies, None))
}

/// Enable explicit, local document selection. Only a manually approved draft
/// uses the ordinary submit route. The document path never leaves this UI.
///
/// # Errors
/// Returns terminal or channel failures without a local path.
pub fn run_with_documents(
    language: harw_config::UiLanguage,
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
    reader: DocumentReader,
) -> Result<(), String> {
    crate::i18n::with_language(language, || run_terminal(sender, replies, Some(reader)))
}

fn run_terminal(
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
    reader: Option<DocumentReader>,
) -> Result<(), String> {
    let terminal_error = tr(
        "personal.terminal",
        "An interactive terminal is required. You can also use ‘chat … history’.",
    );
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(terminal_error.into());
    }
    let mut guard = crate::setup::TerminalGuard::enter().map_err(|_| terminal_error)?;
    let terminal = guard.terminal();
    let mut pane = PersonalPane::open(sender, replies, reader)?;
    let mut dirty = true;
    loop {
        dirty |= pane.tick()?;
        if dirty {
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    pane.render(frame, area, false);
                })
                .map_err(|_| terminal_error)?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(100)).map_err(|_| terminal_error)? {
            continue;
        }
        dirty = match event::read().map_err(|_| terminal_error)? {
            Event::Key(key)
                if key.kind != KeyEventKind::Release
                    && key.modifiers == KeyModifiers::CONTROL
                    && matches!(key.code, KeyCode::Char('c' | 'q')) =>
            {
                return Ok(());
            }
            Event::Key(key) => {
                // The window may have changed since the last frame.
                let size = terminal.size().map_err(|_| terminal_error)?;
                pane.usable = usable(size.width, size.height);
                pane.handle_event(PaneEvent::Key(key))?
            }
            Event::Paste(value) => pane.handle_event(PaneEvent::Paste(value))?,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => pane.handle_event(PaneEvent::Wheel { up: true })?,
                MouseEventKind::ScrollDown => pane.handle_event(PaneEvent::Wheel { up: false })?,
                _ => false,
            },
            Event::Resize(_, _) => true,
            _ => false,
        };
    }
}

/// Smallest area in which a prompt can be reviewed at all.
fn usable(width: u16, height: u16) -> bool {
    width >= 18 && height >= 10
}

/// One input for the pane, independent of the surrounding event loop.
pub(crate) enum PaneEvent {
    Key(KeyEvent),
    Paste(String),
    Wheel { up: bool },
}

/// What the pane currently shows, for its header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneMode {
    Waiting,
    Choose,
    Conversation,
    ReadOnly,
    View,
    Closed,
}

/// The complete personal view without a terminal of its own. `harw uia chat`
/// and the Assistant pane of the chat TUI drive the same state.
pub(crate) struct PersonalPane {
    screen: Screen,
    sender: Sender<Command>,
    replies: Receiver<Result<View, String>>,
    loaded: Instant,
    /// Last history read caused by a live reply.
    reloaded: Option<Instant>,
    usable: bool,
}

impl PersonalPane {
    /// Requests the first view.
    ///
    /// # Errors
    /// Returns display text if the driver is already gone.
    pub(crate) fn open(
        sender: Sender<Command>,
        replies: Receiver<Result<View, String>>,
        reader: Option<DocumentReader>,
    ) -> Result<Self, String> {
        let mut screen = Screen {
            reader,
            ..Screen::default()
        };
        screen.request(Command::Open, &sender)?;
        Ok(Self {
            screen,
            sender,
            replies,
            loaded: Instant::now(),
            reloaded: None,
            usable: false,
        })
    }

    /// Takes over a reply, the job status and all deadlines. Returns whether
    /// the pane has to be drawn again.
    ///
    /// # Errors
    /// Returns display text once the driver is gone.
    pub(crate) fn tick(&mut self) -> Result<bool, String> {
        let screen = &mut self.screen;
        let mut dirty = false;
        match self.replies.try_recv() {
            Ok(view) => {
                screen.show(view);
                self.loaded = Instant::now();
                dirty = true;
            }
            Err(TryRecvError::Disconnected) => {
                return Err(tr("personal.disconnected", "The connection closed.").into());
            }
            Err(TryRecvError::Empty) => {}
        }
        dirty |= screen.read_activity();
        let live = screen.read_live();
        dirty |= live;
        // A running send or a growing reply is no stale view.
        if screen.sending()
            || (live
                && screen
                    .live
                    .as_ref()
                    .is_some_and(|live| live.phase == LivePhase::Writing))
        {
            self.loaded = Instant::now();
        }
        // Never keep a stale private transcript or a pending confirmation
        // visible indefinitely. The next send still rechecks the exact page.
        if screen.view.expired() {
            screen.show(Err(
                tr("personal.expired", "View expired. Open it again.").into()
            ));
            self.loaded = Instant::now();
            dirty = true;
        }
        // Decided here, so that a draft or an open prompt is never replaced.
        if screen.wants_history()
            && self.sender.capacity() > 0
            && self
                .reloaded
                .is_none_or(|last| last.elapsed() >= RELOAD_PAUSE)
        {
            screen.request(Command::Latest, &self.sender)?;
            self.reloaded = Some(Instant::now());
            dirty = true;
        }
        if !screen.waiting && self.loaded.elapsed() >= Duration::from_secs(60) {
            if screen.view.latest
                && screen.draft.is_empty()
                && screen.confirmation.is_none()
                && screen.picker.is_none()
            {
                screen.request(Command::Latest, &self.sender)?;
                dirty = true;
            } else if self.loaded.elapsed() >= Duration::from_secs(5 * 60) {
                screen.show(Err(
                    tr("personal.expired", "View expired. Open it again.").into()
                ));
                self.loaded = Instant::now();
                dirty = true;
            }
        }
        Ok(dirty)
    }

    /// Applies one input. Returns whether the pane has to be drawn again.
    ///
    /// # Errors
    /// Returns display text once the driver is gone.
    pub(crate) fn handle_event(&mut self, event: PaneEvent) -> Result<bool, String> {
        let screen = &mut self.screen;
        match event {
            PaneEvent::Key(_) if !self.usable => return Ok(false),
            PaneEvent::Key(key) => {
                match screen.key(key) {
                    Some(
                        command @ Command::Domain(Domain::Live(
                            LiveAction::Stop { .. } | LiveAction::Withdraw,
                        )),
                    ) => screen.control(command, &self.sender)?,
                    Some(command) => screen.request(command, &self.sender)?,
                    None => {}
                }
            }
            PaneEvent::Paste(value) => {
                let value = Zeroizing::new(value);
                if screen.waiting {
                    return Ok(false);
                }
                screen.insert(&value);
            }
            PaneEvent::Wheel { up: true } => screen.scroll = screen.scroll.saturating_sub(3),
            PaneEvent::Wheel { up: false } => {
                screen.scroll = screen.scroll.saturating_add(3).min(screen.maximum);
            }
        }
        Ok(true)
    }

    /// Draws into `area`. `embedded` selects the texts for the chat TUI.
    pub(crate) fn render(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect, embedded: bool) {
        self.usable = usable(area.width, area.height);
        render::draw_in(frame, area, &mut self.screen, embedded);
    }

    /// Confirmed assistant name, if any, and the kind of the current view.
    pub(crate) fn header(&self) -> (Option<&str>, PaneMode) {
        let name = self.screen.assistant.as_deref();
        let view = &self.screen.view;
        let mode = if self.screen.waiting {
            PaneMode::Waiting
        } else if name.is_none() && !view.options.is_empty() {
            PaneMode::Choose
        } else if name.is_none() {
            PaneMode::Closed
        } else if view.submit_review.is_some() || self.screen.sending() {
            PaneMode::Conversation
        } else if view.latest {
            PaneMode::ReadOnly
        } else {
            PaneMode::View
        };
        (name, mode)
    }
}

impl Drop for PersonalPane {
    fn drop(&mut self) {
        wipe(&mut self.screen.view);
        self.screen.assistant.zeroize();
        self.screen.hint.zeroize();
        if let Some((prompt, _)) = &mut self.screen.confirmation {
            prompt.zeroize();
        }
        if let Some(ActivityUpdate::Status { line, .. }) = &mut self.screen.activity {
            line.zeroize();
        }
        // A reply that arrived after the last tick was never shown.
        self.replies.close();
        while let Ok(reply) = self.replies.try_recv() {
            if let Ok(mut view) = reply {
                wipe(&mut view);
            }
        }
    }
}

#[cfg(test)]
mod pane_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx, display_buffer_text};
    use tokio::sync::mpsc;

    type Driver = (Receiver<Command>, Sender<Result<View, String>>);

    fn opened() -> TestResult<(PersonalPane, Driver)> {
        let (sender, commands) = mpsc::channel(1);
        let (views, replies) = mpsc::channel(1);
        let pane = PersonalPane::open(sender, replies, None)
            .map_err(|_| TestError::Missing("open pane"))?;
        Ok((pane, (commands, views)))
    }

    fn chat(status: &str) -> View {
        View {
            title: "Mara · Conversation".into(),
            assistant: Some("Mara\nSpoofed".into()),
            rows: vec!["Hello".into()],
            status: status.into(),
            submit_review: Some("page".into()),
            latest: true,
            ..View::default()
        }
    }

    fn drawn(pane: &mut PersonalPane, area: Rect) -> TestResult<String> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30))
            .map_err(ctx("test terminal"))?;
        terminal
            .draw(|frame| pane.render(frame, area, true))
            .map_err(ctx("draw"))?;
        Ok(display_buffer_text(terminal.backend().buffer()))
    }

    fn press(code: KeyCode) -> PaneEvent {
        PaneEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn the_header_keeps_the_name_until_the_assistant_may_change() -> TestResult {
        let (mut pane, (mut commands, views)) = opened()?;
        assert_eq!(pane.header(), (None, PaneMode::Waiting));
        assert!(matches!(commands.try_recv(), Ok(Command::Open)));
        views
            .try_send(Ok(chat("")))
            .map_err(|_| TestError::Missing("first view"))?;
        assert_eq!(pane.tick(), Ok(true));
        assert_eq!(
            pane.header(),
            (Some("Mara Spoofed"), PaneMode::Conversation)
        );
        // An area too small to review anything accepts no key.
        assert_eq!(pane.handle_event(press(KeyCode::F(3))), Ok(false));
        drawn(&mut pane, Rect::new(40, 0, 60, 30))?;
        assert_eq!(pane.handle_event(press(KeyCode::F(3))), Ok(true));
        assert_eq!(pane.header(), (Some("Mara Spoofed"), PaneMode::Waiting));
        assert!(matches!(commands.try_recv(), Ok(Command::Settings)));
        views
            .try_send(Ok(chat("")))
            .map_err(|_| TestError::Missing("second view"))?;
        assert_eq!(pane.tick(), Ok(true));
        assert_eq!(pane.handle_event(press(KeyCode::F(2))), Ok(true));
        assert_eq!(pane.header(), (None, PaneMode::Waiting));
        assert!(pane.screen.view.rows.is_empty());
        drop(views);
        assert!(pane.tick().is_err());
        Ok(())
    }

    #[test]
    fn the_embedded_view_stays_in_its_area_and_names_the_followed_job() -> TestResult {
        let (mut pane, (_commands, views)) = opened()?;
        let area = Rect::new(4, 0, 96, 30);
        let (job, updates) = tokio::sync::watch::channel(ActivityUpdate::Checking);
        views
            .try_send(Ok(View {
                activity: Some(updates),
                ..chat("Pending delivery")
            }))
            .map_err(|_| TestError::Missing("view with job"))?;
        assert_eq!(pane.tick(), Ok(true));
        let text = drawn(&mut pane, area)?;
        assert!(text.contains("Checking job status"), "{text}");
        assert!(text.contains("Pending delivery"), "{text}");
        assert!(text.contains("Ctrl+Q Close pane"), "{text}");
        assert!(text.lines().all(|line| line.starts_with("    ")), "{text}");
        // An expired status is reported as unavailable, not repeated.
        job.send(ActivityUpdate::Status {
            line: "Stale-Job".into(),
            valid_until: Instant::now(),
        })
        .map_err(|_| TestError::Missing("job stream"))?;
        assert_eq!(pane.tick(), Ok(true));
        let text = drawn(&mut pane, area)?;
        assert!(text.contains("Job status unavailable"), "{text}");
        assert!(!text.contains("Stale-Job"), "{text}");
        Ok(())
    }

    #[test]
    fn an_embedded_error_never_offers_to_quit_the_program() -> TestResult {
        let (mut pane, (_commands, views)) = opened()?;
        views
            .try_send(Err("Access lost".into()))
            .map_err(|_| TestError::Missing("error view"))?;
        assert_eq!(pane.tick(), Ok(true));
        // A high pane repeats the short list, a low one has it as its footer.
        for (height, lists) in [(30, 2), (14, 1)] {
            let text = drawn(&mut pane, Rect::new(0, 0, 100, height))?;
            assert!(text.contains("Access lost"), "{text}");
            assert!(!text.contains("Ctrl+Q Quit"), "{text}");
            assert_eq!(text.matches("F1 Inbox").count(), lists, "{text}");
        }
        Ok(())
    }

    fn live(update: LiveUpdate, sending: bool) -> (tokio::sync::watch::Sender<LiveUpdate>, View) {
        let (sender, updates) = tokio::sync::watch::channel(update);
        let view = View {
            live: Some(LiveView { updates, sending }),
            submit_review: (!sending).then(|| "page".into()),
            latest: !sending,
            ..chat("")
        };
        (sender, view)
    }

    fn writing(text: &str) -> LiveUpdate {
        LiveUpdate {
            phase: LivePhase::Writing,
            own: true,
            turn: Some(std::num::NonZeroU64::MIN),
            text: std::sync::Arc::new(Zeroizing::new(text.into())),
            can_stop: true,
            ..LiveUpdate::default()
        }
    }

    fn ctrl_x() -> PaneEvent {
        PaneEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL))
    }

    #[test]
    fn a_stop_is_sent_once_and_keeps_the_view_and_the_draft() -> TestResult {
        let (mut pane, (mut commands, views)) = opened()?;
        assert!(matches!(commands.try_recv(), Ok(Command::Open)));
        let area = Rect::new(0, 0, 100, 30);
        let (_updates, view) = live(writing("Half\x1b[2J a reply"), true);
        views
            .try_send(Ok(view))
            .map_err(|_| TestError::Missing("sending view"))?;
        assert_eq!(pane.tick(), Ok(true));
        let text = drawn(&mut pane, area)?;
        assert!(text.contains(" a reply") && text.contains("not saved yet"), "{text}");
        assert!(text.contains("Running jobs continue") && !text.contains('\x1b'), "{text}");
        // The composer collects the next draft, Enter sends nothing.
        assert_eq!(pane.handle_event(PaneEvent::Paste("next".into())), Ok(true));
        assert_eq!(pane.handle_event(press(KeyCode::Enter)), Ok(true));
        assert_eq!(pane.handle_event(press(KeyCode::F(2))), Ok(true));
        assert!(commands.try_recv().is_err());
        for _ in 0..2 {
            assert_eq!(pane.handle_event(ctrl_x()), Ok(true));
        }
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Domain(Domain::Live(LiveAction::Stop { turn })))
                if turn == std::num::NonZeroU64::MIN
        ));
        assert!(commands.try_recv().is_err());
        assert_eq!(pane.header().1, PaneMode::Conversation);
        assert!(drawn(&mut pane, area)?.contains(" a reply"));
        // The final view of the same assistant keeps the draft.
        views
            .try_send(Ok(chat("Sent")))
            .map_err(|_| TestError::Missing("final view"))?;
        assert_eq!(pane.tick(), Ok(true));
        assert_eq!(pane.screen.draft.as_str(), "next");
        assert!(!drawn(&mut pane, area)?.contains(" a reply"));
        Ok(())
    }

    #[test]
    fn a_draft_of_a_send_never_reaches_another_assistant() -> TestResult {
        for next in [
            Ok(View {
                assistant: Some("Someone else".into()),
                ..chat("")
            }),
            Err("Access lost".to_owned()),
        ] {
            let (mut pane, (_commands, views)) = opened()?;
            let (_updates, view) = live(LiveUpdate::default(), true);
            views
                .try_send(Ok(view))
                .map_err(|_| TestError::Missing("sending view"))?;
            assert_eq!(pane.tick(), Ok(true));
            drawn(&mut pane, Rect::new(0, 0, 100, 30))?;
            assert_eq!(pane.handle_event(PaneEvent::Paste("next".into())), Ok(true));
            assert_eq!(pane.screen.draft.as_str(), "next");
            views
                .try_send(next)
                .map_err(|_| TestError::Missing("final view"))?;
            assert_eq!(pane.tick(), Ok(true));
            assert!(pane.screen.draft.is_empty());
        }
        Ok(())
    }

    #[test]
    fn a_saved_reply_loads_the_history_unless_a_draft_is_open() -> TestResult {
        for draft in [true, false] {
            let (mut pane, (mut commands, views)) = opened()?;
            assert!(matches!(commands.try_recv(), Ok(Command::Open)));
            let (updates, view) = live(writing("text"), false);
            views
                .try_send(Ok(view))
                .map_err(|_| TestError::Missing("view"))?;
            assert_eq!(pane.tick(), Ok(true));
            drawn(&mut pane, Rect::new(0, 0, 100, 30))?;
            if draft {
                pane.handle_event(PaneEvent::Paste("draft".into()))
                    .map_err(|_| TestError::Missing("draft"))?;
            }
            updates.send_replace(LiveUpdate {
                phase: LivePhase::Saved,
                can_stop: false,
                ..writing("text")
            });
            assert_eq!(pane.tick(), Ok(true));
            assert_eq!(
                matches!(commands.try_recv(), Ok(Command::Latest)),
                !draft
            );
            assert_eq!(pane.screen.draft.is_empty(), !draft);
        }
        Ok(())
    }

    #[test]
    fn a_revoked_live_view_removes_its_text() -> TestResult {
        let (mut pane, (_commands, views)) = opened()?;
        let (updates, view) = live(writing("private words"), false);
        views
            .try_send(Ok(view))
            .map_err(|_| TestError::Missing("view"))?;
        assert_eq!(pane.tick(), Ok(true));
        let area = Rect::new(0, 0, 100, 30);
        assert!(drawn(&mut pane, area)?.contains("private words"));
        updates.send_replace(LiveUpdate {
            phase: LivePhase::Revoked,
            ..LiveUpdate::default()
        });
        assert_eq!(pane.tick(), Ok(true));
        assert!(pane.screen.live.is_none() && pane.screen.view.rows.is_empty());
        assert!(!drawn(&mut pane, area)?.contains("private words"));
        Ok(())
    }

    #[test]
    fn a_retired_view_is_overwritten() {
        let row = || OptionRow {
            label: "label".into(),
            command: Command::Open,
            confirmation: Some("prompt".into()),
        };
        let mut view = View {
            subtitle: "subtitle".into(),
            options: vec![row()],
            note_choices: vec![row()],
            ..chat("status")
        };
        wipe(&mut view);
        assert!(view.text().is_empty());
        assert!(view.assistant.is_none());
        assert!(view.note_choices.is_empty());
    }
}

#[cfg(test)]
mod tests;

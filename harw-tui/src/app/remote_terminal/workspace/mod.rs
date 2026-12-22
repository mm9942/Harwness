//! ChatApp's private terminal workspace and source-bound windows.

mod capture;
mod opening;
mod worker;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use harw_protocol::onion_rollover::Digest;
use harw_session_remote::terminal::{
    TerminalConnection, TerminalHandle, TerminalProfileInfo, TerminalSize, TerminalSnapshot,
};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use tokio::{runtime::Handle, sync::mpsc, task::JoinHandle};

use crate::frame_requester::FrameRequester;

use super::{Action, Pending, Surface};
use capture::{QueuedAction, RoutedEvent};
use opening::{Opening, opening_body};
use worker::{Update, Worker};

pub(crate) use capture::{Capture, ChatInputGeneration};

const MAX_WINDOWS: usize = 4;
const UPDATE_CAPACITY: usize = 8;
const MAX_FORM_BYTES: usize = 256;

/// Metadata from one typed Open intent and its negotiated execution profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalOpenRequest {
    pub request_id: String,
    pub profile: String,
    pub account: String,
    pub size: TerminalSize,
}

/// The display projection of a locally saved terminal Open request.
#[derive(Clone, Debug)]
pub struct SavedTerminalOpen {
    pub alias: String,
    pub node: String,
    pub request: TerminalOpenRequest,
    pub confirmed: bool,
}

/// Metadata from an original-source List after checking the saved binding.
pub struct TerminalOpenLookup {
    pub receipt: SavedTerminalOpen,
    pub snapshot: Option<TerminalSnapshot>,
    pub warning: Option<String>,
}

/// Picks the enrolled target behind an explicitly selected host alias.
pub trait TerminalConnectionFactory: Send + Sync + 'static {
    /// Resolve a source once. Reconciliation reuses it without resolving the alias again.
    fn select<'a>(
        &'a self,
        alias: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn TerminalSource>, String>> + Send + 'a>>;

    /// Read saved request metadata for the active enrolled caller.
    fn open_receipts(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SavedTerminalOpen>, String>> + Send + '_>>;

    /// Recover using the saved original alias. A request ID cannot choose another route.
    fn recover_open<'a>(
        &'a self,
        request_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TerminalOpenLookup, String>> + Send + 'a>>;
}

/// A terminal source bound to its original node, locator, pin and enrolled signer.
pub trait TerminalSource: Send + Sync {
    /// Opens an independent terminal-only socket to the original source.
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<TerminalConnection, String>> + Send + '_>>;

    /// Durably record the exact original request before its first network write.
    fn save_open<'a>(
        &'a self,
        request: &'a TerminalOpenRequest,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

    /// Durably bind the request to the signed locator record used for this Open.
    fn save_open_on<'a>(
        &'a self,
        request: &'a TerminalOpenRequest,
        origin: Option<Digest>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        if origin.is_some() {
            return Box::pin(async {
                Err("this terminal source cannot record a managed Open origin".to_owned())
            });
        }
        self.save_open(request)
    }

    /// Record positive evidence from a validated Open or List reply.
    fn confirm_open(&self, request_id: &str) -> Result<(), String>;

    /// Query the original terminal-only connection for a stored Open.
    fn lookup_open<'a>(
        &'a self,
        request_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TerminalOpenLookup, String>> + Send + 'a>>;
}

pub(crate) fn toggle_key(key: &KeyEvent) -> bool {
    key.modifiers == KeyModifiers::ALT && matches!(key.code, KeyCode::Char('t' | 'T'))
}

struct Start {
    alias: String,
    operation: Operation,
}

enum Operation {
    Profiles,
    Open(String),
    Receipts,
    Recover(String),
    Attach { handle: TerminalHandle, offset: u64 },
}

impl Start {
    fn parse(raw: &str) -> Option<Self> {
        let fields: Vec<_> = raw.split_ascii_whitespace().collect();
        let (alias, operation) = match fields.as_slice() {
            ["receipts"] => ("Saved receipts", Operation::Receipts),
            ["recover", request] if valid_request_id(request) => {
                ("Open recovery", Operation::Recover((*request).into()))
            }
            ["profiles", alias] => (*alias, Operation::Profiles),
            ["open", alias, profile] => (*alias, Operation::Open((*profile).into())),
            ["attach", alias, handle] => (*alias, parse_attach(handle, "0")?),
            ["attach", alias, handle, offset] => (*alias, parse_attach(handle, offset)?),
            _ => return None,
        };
        Some(Self {
            alias: alias.into(),
            operation,
        })
    }

    fn initial_offset(&self) -> u64 {
        match &self.operation {
            Operation::Profiles
            | Operation::Open(_)
            | Operation::Receipts
            | Operation::Recover(_) => 0,
            Operation::Attach { offset, .. } => *offset,
        }
    }
}

fn valid_request_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_attach(handle: &str, offset: &str) -> Option<Operation> {
    let (id, generation) = handle.rsplit_once(':')?;
    let handle = TerminalHandle {
        id: id.into(),
        epoch: generation.parse().ok()?,
    };
    handle.is_valid().then_some(Operation::Attach {
        handle,
        offset: offset.parse().ok()?,
    })
}

struct Window {
    alias: String,
    surface: Option<Surface>,
    pending: Option<Pending>,
    initial_offset: u64,
    rendered_offset: u64,
    handle: Option<TerminalHandle>,
    open_receipt: Option<Opening>,
    status: String,
    profiles: Option<(String, Vec<TerminalProfileInfo>)>,
    report: Option<String>,
    report_scroll: u16,
    finished: bool,
    actions: mpsc::Sender<QueuedAction>,
    updates: mpsc::Receiver<Update>,
    task: JoinHandle<()>,
}

impl Window {
    fn blur(&mut self) {
        if let Some(surface) = self.surface.as_mut() {
            surface.clear_input(&mut self.pending);
        }
    }

    fn apply(&mut self, update: Update, size: TerminalSize) {
        match update {
            Update::Report { text, status } => {
                self.open_receipt = None;
                self.report = Some(text);
                self.finish(status);
            }
            Update::Opening(receipt) => {
                self.open_receipt = Some(receipt);
                self.status = "Opening remote terminal…".into();
            }
            Update::Profiles { node, profiles } => {
                self.profiles = Some((node, profiles));
                self.finish("Authorized execution profiles".into());
            }
            Update::Attached {
                snapshot,
                node,
                account,
                max_input,
            } => {
                let caption = format!("{} / {node} · {}@{}", self.alias, account, snapshot.profile);
                self.surface = Some(Surface::new(
                    &snapshot,
                    size,
                    &caption,
                    max_input,
                    self.initial_offset,
                ));
                self.handle = Some(snapshot.handle);
            }
            // The screen, queued input and pending work stay as they are.
            Update::Renewed(handle) => self.handle = Some(handle),
            Update::ReceiptWarning(warning) => {
                if let Some(surface) = self.surface.as_mut() {
                    surface.notice = warning;
                }
            }
            Update::Event(event) => {
                let Some(surface) = self.surface.as_mut() else {
                    return;
                };
                match surface.on_remote(event, &mut self.pending) {
                    Ok(Some(outcome)) => {
                        self.finish_snapshot(outcome.snapshot, outcome.unconfirmed_input)
                    }
                    Ok(None) => {}
                    Err(error) => self.finish(error),
                }
            }
            Update::InputDiscarded => {
                if matches!(self.pending, Some(Pending::Input { .. })) {
                    self.pending = None;
                }
            }
            Update::End(error) => self.finish(error),
        }
    }

    fn finish_snapshot(&mut self, snapshot: TerminalSnapshot, unconfirmed_input: bool) {
        self.handle = Some(snapshot.handle);
        let input = if unconfirmed_input {
            " · Input outcome unknown"
        } else {
            ""
        };
        self.finish(format!(
            "{:?} · exit={:?} signal={:?}{input}",
            snapshot.state, snapshot.exit_code, snapshot.signal
        ));
    }

    fn finish(&mut self, status: String) {
        self.finished = true;
        self.blur();
        self.pending = None;
        self.status = status;
        self.task.abort();
    }

    fn pump(&mut self, size: TerminalSize, focus: Option<u64>) {
        let active = focus.is_some();
        for _ in 0..UPDATE_CAPACITY {
            match self.updates.try_recv() {
                Ok(update) => self.apply(update, size),
                Err(mpsc::error::TryRecvError::Disconnected) if !self.finished => {
                    self.finish("terminal connection ended".into());
                    break;
                }
                Err(_) => break,
            }
        }
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        // A hidden window stays attached and drains output, but does not
        // apply queued keyboard input or resize to another window's viewport.
        if active {
            surface.desired_size = size;
        }
        if self.finished || self.pending.is_some() || (!active && !surface.detach) {
            return;
        }
        if let Some((pending, action)) = surface.next_action() {
            let action = QueuedAction::new(action, focus.unwrap_or_default());
            if self.actions.try_send(action).is_ok() {
                self.pending = Some(pending);
            } else {
                self.finish("terminal worker is unavailable".into());
            }
        }
    }

    fn display_status(&self) -> String {
        let receipt = self
            .open_receipt
            .as_ref()
            .map_or_else(String::new, |receipt| {
                format!(" · request {}", receipt.request)
            });
        let handle = self.handle.as_ref().map_or_else(String::new, |handle| {
            format!(
                " · {}:{} · offset {}",
                handle.id, handle.epoch, self.rendered_offset
            )
        });
        if self.finished {
            format!("F12 Close tab{handle} · {}{receipt}", self.status)
        } else {
            format!("{}{handle}{receipt}", self.status)
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct Workspace {
    factory: Arc<dyn TerminalConnectionFactory>,
    network: Handle,
    wake: FrameRequester,
    capture: Capture,
    keys: mpsc::Receiver<RoutedEvent>,
    windows: Vec<Window>,
    selected: usize,
    visible: bool,
    focus: u64,
    form: Option<String>,
    notice: &'static str,
    size: TerminalSize,
}

impl Workspace {
    pub(crate) fn new(
        factory: Arc<dyn TerminalConnectionFactory>,
        network: Handle,
        wake: FrameRequester,
    ) -> Self {
        let (capture, keys) = Capture::channel(wake.clone());
        Self {
            factory,
            network,
            wake,
            capture,
            keys,
            windows: Vec::new(),
            selected: 0,
            visible: false,
            focus: 0,
            form: None,
            notice: "",
            size: TerminalSize { rows: 24, cols: 80 },
        }
    }

    pub(crate) fn capture(&self) -> Capture {
        self.capture.clone()
    }
    pub(crate) const fn visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn accepts_chat(&self, generation: Option<ChatInputGeneration>) -> bool {
        self.capture.accepts_chat(generation)
    }

    pub(crate) fn yield_to_chat_modal(&mut self) {
        if self.visible {
            self.toggle();
        }
    }

    pub(crate) fn toggle(&mut self) {
        self.visible = !self.visible;
        if self.visible && self.windows.is_empty() {
            self.form.get_or_insert_with(String::new);
        }
        self.reselect();
    }

    pub(crate) fn retire_hosted_visit(&mut self) -> Vec<String> {
        self.visible = false;
        self.form = None;
        self.reselect();
        let outcomes = self
            .windows
            .iter()
            .filter_map(|window| {
                let open = window.open_receipt.as_ref()?;
                (window.handle.is_none() && open.displayed.is_none()).then(|| {
                    format!(
                        "Terminal open outcome unconfirmed on {} ({}) · request {}.",
                        window.alias, open.node, open.request
                    )
                })
            })
            .collect();
        self.windows.clear();
        self.selected = 0;
        outcomes
    }

    fn reselect(&mut self) {
        self.focus = self.focus.saturating_add(1);
        if self.focus > capture::MAX_GENERATION {
            self.visible = false;
            self.capture.wait_for_draw(capture::MAX_GENERATION);
            return;
        }
        self.capture.wait_for_draw(self.focus);
        if let Some(window) = self.windows.get_mut(self.selected) {
            window.blur();
        }
    }

    /// Processes bounded window updates and accepts input only for the current focus.
    pub(crate) fn pump(&mut self, size: TerminalSize) {
        self.size = size;
        for _ in 0..capture::CAPACITY {
            let Ok(input) = self.keys.try_recv() else {
                break;
            };
            if self.visible && input.focus == self.focus {
                self.route(input.event);
            }
        }
        for (index, window) in self.windows.iter_mut().enumerate() {
            let active = self.visible && self.form.is_none() && index == self.selected;
            window.pump(size, active.then_some(self.focus));
        }
    }

    fn route(&mut self, event: Event) {
        if let Event::Key(key) = &event {
            if toggle_key(key) {
                self.toggle();
                return;
            }
            if self.form.is_none() && key.modifiers == KeyModifiers::CONTROL {
                match key.code {
                    KeyCode::PageUp => {
                        self.switch(false);
                        return;
                    }
                    KeyCode::PageDown => {
                        self.switch(true);
                        return;
                    }
                    _ => {}
                }
            }
            if key.code == KeyCode::F(2) && key.modifiers.is_empty() {
                if self.windows.len() < MAX_WINDOWS {
                    self.form = Some(String::new());
                    self.notice = "";
                    self.reselect();
                } else {
                    self.notice = "Close a finished terminal tab before opening another";
                }
                return;
            }
        }
        if self.form.is_some() {
            self.edit(event);
            return;
        }
        let Some(window) = self.windows.get_mut(self.selected) else {
            return;
        };
        if window.finished {
            if matches!(event, Event::Key(key) if key.code == KeyCode::F(12) && key.modifiers.is_empty())
            {
                self.windows.remove(self.selected);
                self.selected = self.selected.min(self.windows.len().saturating_sub(1));
                if self.windows.is_empty() {
                    self.form = Some(String::new());
                }
                self.notice = "";
                self.reselect();
            } else if window.report.is_some()
                && let Event::Key(key) = event
            {
                match key.code {
                    KeyCode::Up => window.report_scroll = window.report_scroll.saturating_sub(1),
                    KeyCode::Down => window.report_scroll = window.report_scroll.saturating_add(1),
                    _ => {}
                }
            }
        } else if let Some(surface) = window.surface.as_mut() {
            surface.on_local(event);
        }
    }

    fn switch(&mut self, next: bool) {
        if self.windows.len() < 2 {
            return;
        }
        let previous = self.selected;
        self.selected = if next {
            (self.selected + 1) % self.windows.len()
        } else {
            (self.selected + self.windows.len() - 1) % self.windows.len()
        };
        self.notice = "";
        self.reselect();
        self.windows[previous].blur();
    }

    fn edit(&mut self, event: Event) {
        let Some(form) = self.form.as_mut() else {
            return;
        };
        match event {
            Event::Key(key) => match key.code {
                KeyCode::Esc => {
                    self.form = None;
                    if self.windows.is_empty() {
                        self.visible = false;
                    }
                    self.reselect();
                }
                KeyCode::Enter => match Start::parse(form) {
                    Some(start) => self.spawn(start),
                    None => {
                        self.notice = "Enter profiles ALIAS, open ALIAS PROFILE, or attach ALIAS ID:EPOCH [OFFSET]"
                    }
                },
                KeyCode::Backspace => {
                    form.pop();
                }
                KeyCode::Char(value)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
                        && value.is_ascii()
                        && !value.is_control()
                        && form.len() < MAX_FORM_BYTES =>
                {
                    form.push(value)
                }
                _ => {}
            },
            Event::Paste(text)
                if text.len() <= MAX_FORM_BYTES - form.len()
                    && text
                        .bytes()
                        .all(|byte| byte == b' ' || byte.is_ascii_graphic()) =>
            {
                form.push_str(&text)
            }
            _ => {}
        }
    }

    fn spawn(&mut self, start: Start) {
        let (actions, worker_actions) = mpsc::channel(1);
        let (worker_updates, updates) = mpsc::channel(UPDATE_CAPACITY);
        let worker = Worker {
            actions: worker_actions,
            capture: self.capture.clone(),
            updates: worker_updates,
            wake: self.wake.clone(),
        };
        let status = match start.operation {
            Operation::Receipts => "Reading saved terminal Open requests…",
            Operation::Recover(_) => "Checking the original pinned worker…",
            _ => "Connecting to pinned Onion host…",
        };
        let alias = start.alias.clone();
        let initial_offset = start.initial_offset();
        let task = self
            .network
            .spawn(worker.run(self.factory.clone(), start, self.size));
        self.windows.push(Window {
            alias,
            initial_offset,
            rendered_offset: initial_offset,
            surface: None,
            pending: None,
            handle: None,
            open_receipt: None,
            status: status.into(),
            profiles: None,
            report: None,
            report_scroll: 0,
            finished: false,
            actions,
            updates,
            task,
        });
        self.form = None;
        self.selected = self.windows.len() - 1;
        self.notice = "";
        self.reselect();
    }

    pub(crate) fn draw(&self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if area.height == 0 {
            return;
        }
        let tab = if self.windows.is_empty() {
            String::new()
        } else {
            format!(" {}/{}", self.selected + 1, self.windows.len())
        };
        frame.render_widget(
            Paragraph::new(format!(
                "Terminal{tab} · Alt+T Chat · F2 New · Ctrl+PgUp/PgDn Tabs"
            ))
            .style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Rect::new(area.x, area.y, area.width, 1),
        );
        let content = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(1),
        );
        if let Some(form) = self.form.as_ref() {
            let lines = format!(
                "Open window

profiles ALIAS
open ALIAS PROFILE
attach ALIAS ID:EPOCH [OFFSET]
receipts
recover REQUEST

> {form}

{}
Esc Cancel",
                self.notice
            );
            frame.render_widget(Paragraph::new(lines), content);
        } else if let Some(window) = self.windows.get(self.selected) {
            if let Some(surface) = window.surface.as_ref() {
                surface.draw_in(frame, content);
            } else if let Some(report) = window.report.as_ref() {
                let body = opening_body(frame.area());
                let paragraph =
                    Paragraph::new(report.as_str()).wrap(ratatui::widgets::Wrap { trim: false });
                let max_scroll = paragraph
                    .line_count(body.width.max(1))
                    .saturating_sub(usize::from(body.height));
                let scroll = window
                    .report_scroll
                    .min(u16::try_from(max_scroll).unwrap_or(u16::MAX));
                frame.render_widget(paragraph.scroll((scroll, 0)), body);
            } else if let Some(open) = window.open_receipt.as_ref() {
                let area = opening_body(frame.area());
                let receipt = open.paragraph(&window.alias);
                let paragraph = if Opening::fits(&receipt, area) {
                    receipt
                } else {
                    Paragraph::new("Enlarge the terminal to display the Open receipt.")
                };
                frame.render_widget(paragraph, area);
            } else {
                let lines = if let Some((node, profiles)) = window.profiles.as_ref() {
                    let mut lines = vec![format!("{} / {node}", window.alias), String::new()];
                    lines.extend(
                        profiles
                            .iter()
                            .map(|profile| format!("{}  {}", profile.id, profile.account)),
                    );
                    lines.join(
                        "
",
                    )
                } else {
                    crate::sanitize::sanitize_inline(&window.alias)
                };
                frame.render_widget(
                    Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
                    content,
                );
            }
            if content.height > 1 {
                let status = if window.finished || window.surface.is_none() {
                    window.display_status()
                } else if self.notice.is_empty() {
                    window
                        .surface
                        .as_ref()
                        .map_or_else(String::new, Surface::display_notice)
                } else {
                    self.notice.into()
                };
                let footer = Rect::new(content.x, content.bottom() - 1, content.width, 1);
                frame.render_widget(Clear, footer);
                frame.render_widget(
                    Paragraph::new(crate::sanitize::sanitize_inline(&status)),
                    footer,
                );
            }
        }
    }

    pub(crate) fn did_render(&mut self, area: Rect) {
        if self.visible
            && self.form.is_none()
            && let Some(window) = self.windows.get_mut(self.selected)
        {
            if let Some(surface) = window.surface.as_ref()
                && window.rendered_offset != surface.parsed_offset
            {
                window.rendered_offset = surface.parsed_offset;
                if window.finished {
                    self.wake.schedule_frame();
                }
            }
            if !window.finished
                && window.surface.is_none()
                && let Some(open) = window.open_receipt.as_mut()
            {
                open.observed_after_draw(&window.alias, area);
            }
        }
        if self.focus <= capture::MAX_GENERATION {
            self.capture.did_draw(self.focus, self.visible);
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.capture
            .wait_for_draw(self.focus.min(capture::MAX_GENERATION));
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::terminal::TerminalBlock;
    use harw_session_remote::terminal::{TerminalEvent, TerminalState};

    use super::*;

    #[tokio::test]
    async fn a_renewed_attachment_keeps_the_screen_queued_input_and_pending_work()
    -> Result<(), String> {
        let size = TerminalSize { rows: 2, cols: 40 };
        let id = "11111111111111111111111111111111";
        let handle = |epoch| TerminalHandle {
            id: id.into(),
            epoch,
        };
        let snapshot = TerminalSnapshot {
            handle: handle(1),
            profile: "ops".into(),
            open_request_id: "22222222222222222222222222222222".into(),
            state: TerminalState::Attached,
            size,
            input_offset: 0,
            output_start: 0,
            output_end: 0,
            exit_code: None,
            signal: None,
        };
        let mut surface = Surface::new(&snapshot, size, "node", 128, 0);
        let output = TerminalEvent::Output(TerminalBlock {
            offset: 0,
            bytes: b"prompt".to_vec(),
        });
        assert!(surface.on_remote(output, &mut None)?.is_none());
        surface.queue(b"typed");
        let screen = surface.parser.screen().contents();
        assert!(screen.contains("prompt"));

        let (actions, _worker_actions) = mpsc::channel(1);
        let (_worker_updates, updates) = mpsc::channel(1);
        let mut window = Window {
            alias: "lab".into(),
            surface: Some(surface),
            pending: Some(Pending::Input {
                sent: 5,
                retained: true,
            }),
            initial_offset: 0,
            rendered_offset: 6,
            handle: Some(snapshot.handle),
            open_receipt: None,
            status: String::new(),
            profiles: None,
            report: None,
            report_scroll: 0,
            finished: false,
            actions,
            updates,
            task: tokio::spawn(std::future::pending()),
        };
        window.apply(Update::Renewed(handle(2)), size);

        assert_eq!(window.handle.as_ref().map(|handle| handle.epoch), Some(2));
        assert!(window.display_status().contains(&format!("{id}:2")));
        assert!(!window.finished);
        assert!(matches!(
            window.pending,
            Some(Pending::Input {
                sent: 5,
                retained: true
            })
        ));
        let surface = window.surface.as_ref().ok_or("the surface was dropped")?;
        assert_eq!(surface.parsed_offset, 6);
        assert_eq!(surface.input, b"typed");
        assert_eq!(surface.parser.screen().contents(), screen);
        Ok(())
    }

    #[test]
    fn terminal_form_requires_a_named_host_and_profile_or_exact_attach_epoch() {
        assert!(Start::parse("open lab").is_none());
        assert!(Start::parse("open lab ops --uid 0").is_none());
        assert!(
            matches!(Start::parse("open lab ops"), Some(Start { alias, operation: Operation::Open(profile) }) if alias == "lab" && profile == "ops")
        );
        assert!(Start::parse("attach lab 11111111111111111111111111111111:0").is_none());
        assert!(
            matches!(Start::parse("attach lab 11111111111111111111111111111111:2 80"), Some(Start { operation: Operation::Attach { handle, offset: 80 }, .. }) if handle.epoch == 2)
        );
    }

    #[test]
    fn terminal_recovery_accepts_only_the_saved_request_id() {
        let id = "11aa11aa11aa11aa11aa11aa11aa11aa";
        assert!(matches!(
            Start::parse("receipts"),
            Some(Start {
                operation: Operation::Receipts,
                ..
            })
        ));
        assert!(matches!(Start::parse(&format!("recover {id}")),
            Some(Start { operation: Operation::Recover(saved), .. }) if saved == id));
        assert!(Start::parse(&format!("recover other-worker {id}")).is_none());
        assert!(Start::parse("recover ../pending").is_none());
    }
}

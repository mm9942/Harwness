//! One worker and one bounded command queue per exact terminal writer.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use harwness_sdk::{
    TerminalConnection, TerminalEvent, TerminalRef, TerminalRefusal, TerminalSize, TerminalSnapshot,
};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    MobileTerminalError as Error, MobileTerminalPhase as Phase, MobileTerminalSource,
    MobileTerminalStatus, Result, dimensions,
    screen::{MobileTerminalStyle, Projection, VtBuffer},
    status,
    text::{MobileTerminalText, TextSlot},
    writer::WriterGate,
};

const COMMAND_CAPACITY: usize = 64;
const FRAME_INTERVAL: Duration = Duration::from_millis(8);
// The receipt and PTY output travel separately and can arrive further apart on Tor.
const ECHO_WINDOW: Duration = Duration::from_millis(100);
const ECHO_SLOTS: usize = 4;
const CURSOR_KEY_BYTES: usize = 3;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const PASTE_END_C1: &[u8] = b"\x9b201~";

#[derive(uniffi::Record)]
pub struct MobileTerminalRow {
    pub text: String,
    pub styles: Vec<MobileTerminalStyle>,
}

#[derive(Clone, Copy, uniffi::Enum)]
pub enum MobileTerminalCursorKey {
    Up,
    Down,
    Right,
    Left,
    Home,
    End,
}

impl MobileTerminalCursorKey {
    fn encode(self, application_cursor: bool) -> [u8; CURSOR_KEY_BYTES] {
        let prefix = if application_cursor { b'O' } else { b'[' };
        let key = match self {
            Self::Up => b'A',
            Self::Down => b'B',
            Self::Right => b'C',
            Self::Left => b'D',
            Self::Home => b'H',
            Self::End => b'F',
        };
        [0x1b, prefix, key]
    }
}

#[derive(uniffi::Record)]
pub struct MobileTerminalRowChange {
    pub index: u16,
    pub row: MobileTerminalRow,
}

#[derive(uniffi::Record)]
pub struct MobileTerminalScreenUpdate {
    pub replace: bool,
    pub changed: Vec<MobileTerminalRowChange>,
    pub scrollback: u16,
    pub application_cursor: bool,
    pub display_epoch: u64,
}

#[derive(Clone, Copy, uniffi::Record)]
pub struct MobileTerminalResizeReceipt {
    pub request: u64,
    pub rows: u16,
    pub cols: u16,
    /// True for an applied resize, false for a definite remote refusal, and
    /// absent when the old writer's queued request never reached transport.
    pub accepted: Option<bool>,
}

#[derive(Clone, Copy, uniffi::Record)]
pub struct MobileTerminalPartialInput {
    pub revision: u64,
    pub consumed_bytes: u32,
    pub requested_bytes: u32,
    pub later_input_unconfirmed: bool,
}

/// Result of [`MobileTerminalWindow::end_remote`].
#[derive(Clone, uniffi::Record)]
pub struct MobileTerminalEnd {
    /// Last known state. `Unknown` if the host did not report one.
    pub status: MobileTerminalStatus,
    /// The host accepted the end (`Closing`) or reported a final state.
    pub confirmed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, uniffi::Enum)]
pub enum MobileTerminalStreamIssue {
    Denied,
    InputUnconfirmed,
    Ended,
    InputRefused,
    PasteLimit,
    PasteTerminator,
}

impl MobileTerminalStreamIssue {
    fn message(self) -> &'static str {
        match self {
            Self::Denied => "Terminal stream denied. The final state is unknown.",
            Self::InputUnconfirmed => {
                "The connection ended before all input was confirmed. Nothing will be resent. Check the original terminal before typing again."
            }
            Self::Ended => {
                "Terminal stream ended. Refresh the original source to check the receipt."
            }
            Self::InputRefused => "The host accepted no input. Nothing will be resent.",
            Self::PasteLimit => "Paste exceeds the terminal input limit.",
            Self::PasteTerminator => "Paste contains a terminal paste terminator.",
        }
    }
}

#[derive(uniffi::Object)]
pub struct MobileTerminalFrame {
    revision: u64,
    screen_scope: Arc<()>,
    display_epoch: u64,
    status: MobileTerminalStatus,
    screen: Option<Arc<Projection>>,
    notice: Option<MobileTerminalStreamIssue>,
    partial_input: Option<MobileTerminalPartialInput>,
    resize_receipt: Option<MobileTerminalResizeReceipt>,
}

#[uniffi::export]
impl MobileTerminalFrame {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn status(&self) -> MobileTerminalStatus {
        self.status.clone()
    }
    pub fn notice(&self) -> Option<String> {
        self.stream_notice().or_else(|| {
            self.partial_input.map(|receipt| {
                if receipt.later_input_unconfirmed {
                    format!(
                        "The last input receipt confirms {} of {} bytes. Later queued input is unconfirmed.",
                        receipt.consumed_bytes, receipt.requested_bytes
                    )
                } else {
                    "The host accepted part of the input. The remainder was discarded.".into()
                }
            })
        })
    }
    /// Connection and queue notices, excluding the separately typed partial receipt.
    pub fn stream_notice(&self) -> Option<String> {
        self.notice.map(|issue| issue.message().to_owned())
    }
    /// Stable, localizable classification. Preserve stream_notice for older clients.
    pub fn stream_issue(&self) -> Option<MobileTerminalStreamIssue> {
        self.notice
    }
    pub fn partial_input(&self) -> Option<MobileTerminalPartialInput> {
        self.partial_input
    }
    pub fn resize_receipt(&self) -> Option<MobileTerminalResizeReceipt> {
        self.resize_receipt
    }
    pub fn rows(&self) -> Vec<MobileTerminalRow> {
        let Some(screen) = &self.screen else {
            return Vec::new();
        };
        screen
            .rows
            .iter()
            .map(|row| MobileTerminalRow {
                text: row.text.clone(),
                styles: row.styles.clone(),
            })
            .collect()
    }

    /// Compare to the last frame actually applied by this reader. The watch
    /// channel may coalesce frames, so the baseline need not be adjacent.
    pub fn screen_update_since(
        &self,
        previous: Option<Arc<MobileTerminalFrame>>,
    ) -> Option<MobileTerminalScreenUpdate> {
        let screen = self.screen.as_ref()?;
        let base = previous
            .as_deref()
            .and_then(|frame| self.comparable_screen(frame))
            .filter(|base| base.rows.len() == screen.rows.len());
        Some(MobileTerminalScreenUpdate {
            replace: base.is_none(),
            changed: screen_row_changes(screen, base),
            scrollback: screen.scrollback,
            application_cursor: screen.application_cursor,
            display_epoch: self.display_epoch,
        })
    }

    pub fn lines(&self) -> Vec<String> {
        self.screen
            .as_ref()
            .map(|screen| screen.rows.iter().map(|row| row.text.clone()).collect())
            .unwrap_or_default()
    }
    pub fn styles(&self, row: u16) -> Vec<MobileTerminalStyle> {
        self.screen
            .as_ref()
            .and_then(|screen| screen.rows.get(usize::from(row)))
            .map(|row| row.styles.clone())
            .unwrap_or_default()
    }
    pub fn application_cursor(&self) -> bool {
        self.screen
            .as_ref()
            .is_some_and(|screen| screen.application_cursor)
    }
    pub fn scrollback(&self) -> u16 {
        self.screen.as_ref().map_or(0, |screen| screen.scrollback)
    }
}

impl MobileTerminalFrame {
    fn comparable_screen<'a>(&self, previous: &'a Self) -> Option<&'a Projection> {
        if Arc::ptr_eq(&self.screen_scope, &previous.screen_scope)
            && previous.revision < self.revision
            && previous.display_epoch == self.display_epoch
            && previous.status.rows == self.status.rows
            && previous.status.cols == self.status.cols
        {
            return previous.screen.as_deref();
        }
        None
    }
}

fn screen_row_changes(
    screen: &Projection,
    previous: Option<&Projection>,
) -> Vec<MobileTerminalRowChange> {
    screen
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            if previous
                .and_then(|base| base.rows.get(index))
                .is_some_and(|prior| Arc::ptr_eq(prior, row))
            {
                return None;
            }
            Some(MobileTerminalRowChange {
                index: index as u16,
                row: MobileTerminalRow {
                    text: row.text.clone(),
                    styles: row.styles.clone(),
                },
            })
        })
        .collect()
}

// The epoch, its gate and the lease change together under one lock.
struct Focus {
    epoch: u64,
    writer: WriterGate,
    lease: Option<u64>,
    cancelled: CancellationToken,
}

impl Focus {
    fn clear(&mut self) {
        self.writer.blur();
        self.lease = None;
        self.cancelled.cancel();
    }

    /// Ends the old lease and moves to the writer epoch of a renewed connection.
    fn renew(&mut self, epoch: u64, replay_through: u64) -> Result<()> {
        self.clear();
        if !self.writer.renew(epoch, replay_through) {
            return Err(Error::Unknown);
        }
        self.epoch = epoch;
        Ok(())
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Control {
    source: Arc<MobileTerminalSource>,
    display_epoch: AtomicU64,
    stop: CancellationToken,
    /// The terminal is being ended. No queued command is sent any more.
    ending: CancellationToken,
    /// The worker sent a close whose outcome it did not learn.
    end_sent: AtomicBool,
    /// The last confirmed generation of this window's terminal.
    terminal: Mutex<TerminalRef>,
    focus: Mutex<Focus>,
    // Always locked before the parser, never while holding it.
    text: Mutex<TextSlot>,
}

impl Control {
    fn live(&self) -> bool {
        !self.stop.is_cancelled() && self.source.require_live().is_ok()
    }

    fn advance_display_epoch(&self) -> Result<()> {
        self.display_epoch
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                epoch.checked_add(1)
            })
            .map(|_| ())
            .map_err(|_| Error::Unknown)
    }

    fn focus(&self) -> MutexGuard<'_, Focus> {
        locked(&self.focus)
    }

    fn text(&self) -> MutexGuard<'_, TextSlot> {
        locked(&self.text)
    }

    fn allowed(&self, lease: u64, epoch: u64) -> Option<CancellationToken> {
        let focus = self.focus();
        (self.live() && focus.writer.permits(lease, epoch)).then(|| focus.cancelled.clone())
    }

    async fn retired(&self) {
        tokio::select! { biased;
            () = self.stop.cancelled() => {},
            () = self.source.retired() => {},
        }
    }
}

#[derive(uniffi::Object)]
pub struct MobileTerminalWindow {
    control: Arc<Control>,
    commands: mpsc::Sender<Command>,
    frames: watch::Receiver<Arc<MobileTerminalFrame>>,
    input_limit: usize,
    resize_requests: AtomicU64,
    // Weak, so the live text goes away with the worker.
    parser: Weak<Mutex<VtBuffer>>,
    // Admits one end at a time and remembers the last state it saw.
    ended: tokio::sync::Mutex<Option<MobileTerminalStatus>>,
}

enum Command {
    Input {
        lease: u64,
        epoch: u64,
        bytes: Vec<u8>,
        keyboard: bool,
    },
    CursorKey {
        lease: u64,
        epoch: u64,
        key: MobileTerminalCursorKey,
    },
    Paste {
        lease: u64,
        epoch: u64,
        bytes: Vec<u8>,
    },
    Resize {
        lease: u64,
        epoch: u64,
        request: u64,
        size: TerminalSize,
    },
    Scroll {
        lease: u64,
        epoch: u64,
        display_epoch: u64,
        delta: i16,
        row: u16,
        col: u16,
    },
    Detach,
}

impl Command {
    fn writer(&self) -> Option<(u64, u64)> {
        match *self {
            Self::Input { lease, epoch, .. }
            | Self::CursorKey { lease, epoch, .. }
            | Self::Paste { lease, epoch, .. }
            | Self::Resize { lease, epoch, .. }
            | Self::Scroll { lease, epoch, .. } => Some((lease, epoch)),
            Self::Detach => None,
        }
    }

    fn matches_input_view(&self, current: u64, resizing: bool) -> bool {
        !matches!(self, Self::Scroll { display_epoch, .. } if resizing || *display_epoch != current)
    }

    fn follows_live_output(&self) -> bool {
        matches!(
            self,
            Self::Input { keyboard: true, .. } | Self::CursorKey { .. } | Self::Paste { .. }
        )
    }
}

async fn deferred_focus_revoked(focus: Option<&CancellationToken>) {
    match focus {
        Some(focus) => focus.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn wait_for_command_capacity(
    commands: &mpsc::Sender<Command>,
    focus: &CancellationToken,
    retired: impl Future<Output = ()>,
) -> bool {
    tokio::select! { biased;
        () = retired => false,
        () = focus.cancelled() => false,
        // The temporary permit is dropped here. This wait never enqueues.
        permit = commands.reserve() => permit.is_ok(),
    }
}

// A due frame can give the FIFO head one dispatch opportunity without
// waiting for a new command or an acknowledgement.
fn command_before_frame(
    deferred: &mut Option<Command>,
    inbox: &mut mpsc::Receiver<Command>,
) -> Result<()> {
    if deferred.is_none() {
        match inbox.try_recv() {
            Ok(command) => *deferred = Some(command),
            Err(mpsc::error::TryRecvError::Empty) => {}
            Err(mpsc::error::TryRecvError::Disconnected) => return Err(Error::Unknown),
        }
    }
    Ok(())
}

fn command_is_ready(command: &Command, immediate: bool, idle: bool, frame_due: bool) -> bool {
    if frame_due {
        // A bulk keyboard commit waits until the scheduled frame is published.
        return immediate;
    }
    // A scroll that was not converted to PTY input only moves the local viewport.
    immediate || idle || matches!(command, Command::Scroll { .. })
}

enum TerminalIo {
    Command(Option<Command>),
    Event(Result<TerminalEvent>),
    FrameDue,
}

// A due frame can dispatch a queued key. After a write, give a ready receipt
// its turn first. Once an event wins, the frame outranks both busy directions.
async fn next_terminal_io(
    inbox: Option<&mut mpsc::Receiver<Command>>,
    event: impl Future<Output = Result<TerminalEvent>>,
    frame: impl Future<Output = ()>,
    prefer_event: bool,
) -> TerminalIo {
    let command = async {
        match inbox {
            Some(inbox) => inbox.recv().await,
            None => std::future::pending().await,
        }
    };
    if prefer_event {
        tokio::select! { biased;
            event = event => TerminalIo::Event(event),
            () = frame => TerminalIo::FrameDue,
            command = command => TerminalIo::Command(command),
        }
    } else {
        tokio::select! { biased;
            () = frame => TerminalIo::FrameDue,
            command = command => TerminalIo::Command(command),
            event = event => TerminalIo::Event(event),
        }
    }
}

async fn send_while_focused(
    focus: &CancellationToken,
    send: impl Future<Output = Result<()>>,
) -> Result<bool> {
    let mut started = false;
    let result = tokio::select! { biased;
        () = focus.cancelled() => None,
        result = async {
            started = true;
            send.await
        } => Some(result),
    };
    match result {
        Some(result) => result.map(|()| true),
        // A polled send may have handed bytes to the socket before cancellation.
        None if started => Err(Error::Unknown),
        None => Ok(false),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FrameAfterEvent {
    Coalesce,
    CheckEcho,
    PublishNow,
}

// A receipt may share a socket read with its PTY output. Check once before
// a due frame or the next FIFO command can start a backpressured write.
// Never wait for an echo: the remote application may have disabled it.
async fn ready_after_receipt(
    retired: impl Future<Output = ()>,
    event: impl Future<Output = Result<TerminalEvent>>,
) -> Result<Option<TerminalEvent>> {
    tokio::select! { biased;
        () = retired => Err(Error::Unknown),
        event = event => event.map(Some),
        () = std::future::ready(()) => Ok(None),
    }
}

// Output can become readable after the receipt probe or behind a resize reply.
// Give it one more chance before a queued write can block the same socket.
// Consume the chance even on a miss, so a busy PTY cannot starve the FIFO.
async fn ready_before_write(
    deadline: &mut Option<Instant>,
    now: Instant,
    retired: impl Future<Output = ()>,
    event: impl Future<Output = Result<TerminalEvent>>,
) -> Result<Option<TerminalEvent>> {
    if deadline.take().is_some_and(|until| now < until) {
        return ready_after_receipt(retired, event).await;
    }
    Ok(None)
}

fn frame_after_event(
    echo: &mut VecDeque<Instant>,
    event: &TerminalEvent,
    now: Instant,
) -> FrameAfterEvent {
    while echo.front().is_some_and(|deadline| *deadline <= now) {
        echo.pop_front();
    }
    match event {
        // The listener sends the input receipt before publishing subsequent
        // PTY output. Consecutive receipts can precede separate echoes.
        TerminalEvent::InputConsumed { bytes, .. } if *bytes != 0 => {
            if echo.len() == ECHO_SLOTS {
                echo.pop_front();
            }
            echo.push_back(now + ECHO_WINDOW);
            FrameAfterEvent::CheckEcho
        }
        TerminalEvent::OutputGap { .. } => {
            echo.clear();
            FrameAfterEvent::PublishNow
        }
        TerminalEvent::Output(_) => {
            if echo.pop_front().is_some() {
                FrameAfterEvent::PublishNow
            } else {
                FrameAfterEvent::Coalesce
            }
        }
        TerminalEvent::Resized(_) | TerminalEvent::ResizeRefused(_) => FrameAfterEvent::PublishNow,
        _ => FrameAfterEvent::Coalesce,
    }
}

fn paste_wire_len(len: usize, bracketed: bool) -> usize {
    if bracketed {
        len.saturating_add(PASTE_START.len() + PASTE_END.len())
    } else {
        len
    }
}

fn frame_paste(
    bytes: &mut Vec<u8>,
    bracketed: bool,
    input_limit: usize,
) -> std::result::Result<(), MobileTerminalStreamIssue> {
    let len = bytes.len();
    let wire_len = paste_wire_len(len, bracketed);
    if wire_len > input_limit {
        return Err(MobileTerminalStreamIssue::PasteLimit);
    }
    if bracketed {
        if [PASTE_END, PASTE_END_C1]
            .into_iter()
            .any(|end| bytes.windows(end.len()).any(|window| window == end))
        {
            return Err(MobileTerminalStreamIssue::PasteTerminator);
        }
        bytes.resize(wire_len, 0);
        bytes.copy_within(..len, PASTE_START.len());
        bytes[..PASTE_START.len()].copy_from_slice(PASTE_START);
        bytes[PASTE_START.len() + len..].copy_from_slice(PASTE_END);
    }
    Ok(())
}

enum Pending {
    Input(usize),
    Resize { request: u64, size: TerminalSize },
    Detach,
}

fn same_terminal(current: &MobileTerminalStatus, next: &MobileTerminalStatus) -> bool {
    next.terminal_id == current.terminal_id
        && next.request_id == current.request_id
        && next.profile == current.profile
}

// The host accepted the end or already reported a final state.
fn is_ended(phase: Phase) -> bool {
    match phase {
        Phase::Closing | Phase::Exited | Phase::Revoked | Phase::Lost => true,
        Phase::Attached | Phase::Detached | Phase::Unknown => false,
    }
}

/// A fresh connection for one end. It attaches nothing.
trait EndLink {
    /// Asks for the current state, or requests the end of exactly this terminal.
    fn request(&mut self, end: bool) -> impl Future<Output = Result<MobileTerminalStatus>> + Send;
}

/// Ends a terminal over a fresh connection. It asks for the state first and
/// sends at most one close. `sent` means that an earlier close may have arrived,
/// so this call only observes.
async fn end_elsewhere<L: EndLink>(
    dial: impl Future<Output = Result<L>>,
    last: MobileTerminalStatus,
    sent: bool,
) -> Result<MobileTerminalEnd> {
    let looked_up = async {
        let mut link = dial.await?;
        let observed = link.request(false).await?;
        Ok::<_, Error>((link, observed))
    }
    .await;
    let (mut link, observed) = match looked_up {
        Ok(found) => found,
        Err(_) if sent => {
            return Ok(MobileTerminalEnd {
                status: last,
                confirmed: false,
            });
        }
        // A status query has no effect, so nothing is unknown about it.
        Err(Error::Unknown) => return Err(Error::Unavailable),
        Err(error) => return Err(error),
    };
    if sent || is_ended(observed.phase) {
        return Ok(MobileTerminalEnd {
            confirmed: is_ended(observed.phase),
            status: observed,
        });
    }
    match link.request(true).await {
        Ok(status) => Ok(MobileTerminalEnd {
            confirmed: is_ended(status.phase),
            status,
        }),
        Err(Error::Unknown) => Ok(MobileTerminalEnd {
            status: observed,
            confirmed: false,
        }),
        Err(error) => Err(error),
    }
}

struct FreshLink {
    source: Arc<MobileTerminalSource>,
    connection: TerminalConnection,
    terminal: TerminalRef,
    last: MobileTerminalStatus,
}

impl FreshLink {
    // Needs no window permit, because nothing is attached.
    async fn dial(
        source: Arc<MobileTerminalSource>,
        terminal: TerminalRef,
        last: MobileTerminalStatus,
    ) -> Result<Self> {
        let connection = source.connected().await?;
        source.require_account(&connection, &last.profile, &last.account)?;
        Ok(Self {
            source,
            connection,
            terminal,
            last,
        })
    }
}

impl EndLink for FreshLink {
    async fn request(&mut self, end: bool) -> Result<MobileTerminalStatus> {
        let Self {
            source,
            connection,
            terminal,
            last,
        } = self;
        let event = source
            .live(Error::Unknown, async {
                if end {
                    connection.begin_close(terminal).await?;
                } else {
                    connection.begin_status(terminal).await?;
                }
                connection.next_event().await
            })
            .await??;
        match event {
            TerminalEvent::Status(snapshot) => {
                let observed = status(
                    &last.node_id,
                    &last.account,
                    &snapshot,
                    last.start_directory.as_deref(),
                );
                if !same_terminal(last, &observed) {
                    return Err(Error::Unknown);
                }
                // A lookup accepts an older generation, a close needs this one.
                *terminal = snapshot.terminal().clone();
                Ok(observed)
            }
            TerminalEvent::Refused(code) => Err(super::refusal(code)),
            _ => Err(Error::Unknown),
        }
    }
}

// Whether the renewed attachment continues exactly this window. The parser has
// rendered output up to `rendered`; the rest still follows on the new socket.
fn continues(current: &MobileTerminalStatus, next: &MobileTerminalStatus, rendered: u64) -> bool {
    same_terminal(current, next)
        && next.phase == Phase::Attached
        && next.writer_epoch > current.writer_epoch
        && (next.rows, next.cols) == (current.rows, current.cols)
        && next.input_offset >= current.input_offset
        && rendered <= next.output_end
}

fn disconnect_notice(
    pending: &VecDeque<Pending>,
    sending_input: bool,
) -> MobileTerminalStreamIssue {
    if sending_input
        || pending
            .iter()
            .any(|entry| matches!(entry, Pending::Input(_)))
    {
        MobileTerminalStreamIssue::InputUnconfirmed
    } else {
        MobileTerminalStreamIssue::Ended
    }
}

impl MobileTerminalWindow {
    pub(super) fn spawn(
        source: Arc<MobileTerminalSource>,
        connection: TerminalConnection,
        terminal: TerminalRef,
        mut status: MobileTerminalStatus,
        offset: u64,
        slot: OwnedSemaphorePermit,
    ) -> Result<Arc<Self>> {
        let TerminalSize { rows, cols } = dimensions(status.rows, status.cols)?;
        if status.phase != Phase::Attached || status.writer_epoch == 0 {
            return Err(Error::Unknown);
        }
        let input_limit = connection.limits().max_block_bytes.min(16 * 1024) as usize;
        let replay_through = status.output_end;
        status.output_end = offset;
        let control = Arc::new(Control {
            source: source.clone(),
            display_epoch: AtomicU64::new(0),
            stop: CancellationToken::new(),
            ending: CancellationToken::new(),
            end_sent: AtomicBool::new(false),
            terminal: Mutex::new(terminal),
            focus: Mutex::new(Focus {
                epoch: status.writer_epoch,
                writer: WriterGate::new(status.writer_epoch, replay_through),
                lease: None,
                cancelled: CancellationToken::new(),
            }),
            text: Mutex::new(TextSlot::default()),
        });
        let mut parser = VtBuffer::new(rows, cols, offset);
        let screen = Arc::new(parser.project());
        let parser = Arc::new(Mutex::new(parser));
        let text_parser = Arc::downgrade(&parser);
        let screen_scope = Arc::new(());
        let (commands, inbox) = mpsc::channel(COMMAND_CAPACITY);
        let (publisher, frames) = watch::channel(Arc::new(MobileTerminalFrame {
            revision: 1,
            screen_scope: screen_scope.clone(),
            display_epoch: 0,
            status: status.clone(),
            screen: Some(screen.clone()),
            notice: None,
            partial_input: None,
            resize_receipt: None,
        }));
        source.runtime.spawn(
            Worker {
                control: control.clone(),
                connection,
                inbox,
                publisher,
                parser,
                input_limit,
                screen,
                screen_scope,
                status,
                revision: 1,
                pending: VecDeque::new(),
                notice: None,
                partial_input: None,
                resize_receipt: None,
                dirty: false,
                screen_dirty: false,
                input_echo: VecDeque::with_capacity(ECHO_SLOTS),
                sending_input: false,
                _slot: slot,
            }
            .run(),
        );
        Ok(Arc::new(Self {
            control,
            commands,
            frames,
            input_limit,
            resize_requests: AtomicU64::new(0),
            parser: text_parser,
            ended: tokio::sync::Mutex::new(None),
        }))
    }

    // The worker and the platform's frame observer both stop this window once
    // the worker has finished, so only the source decides about the rest.
    async fn end(&self) -> Result<MobileTerminalEnd> {
        let mut ended = self.ended.try_lock().map_err(|_| Error::Busy)?;
        self.control.ending.cancel();
        self.control.focus().clear();
        // The worker drops the publisher after its last frame. Each of its
        // steps is bounded by a reply deadline.
        let mut frames = self.frames.clone();
        while frames.changed().await.is_ok() {}
        let remembered = ended.clone();
        let last = remembered.unwrap_or_else(|| frames.borrow().status.clone());
        if is_ended(last.phase) {
            return Ok(MobileTerminalEnd {
                status: last,
                confirmed: true,
            });
        }
        let sent = self.control.end_sent.swap(false, Ordering::AcqRel);
        let source = Arc::clone(&self.control.source);
        let terminal = locked(&self.control.terminal).clone();
        let dial = FreshLink::dial(source, terminal, last.clone());
        let end = end_elsewhere(dial, last, sent).await?;
        *ended = Some(end.status.clone());
        Ok(end)
    }
}

#[uniffi::export]
impl MobileTerminalWindow {
    pub fn focus_writer(&self, epoch: u64) -> Option<u64> {
        let mut focus = self.control.focus();
        if !self.control.live() || self.control.ending.is_cancelled() || epoch != focus.epoch {
            return None;
        }
        focus.clear();
        let lease = focus.writer.focus(epoch)?;
        focus.lease = Some(lease);
        focus.cancelled = CancellationToken::new();
        Some(lease)
    }

    pub fn replay_through(&self) -> u64 {
        self.control.focus().writer.replay_through()
    }

    // The platform confirms the receipt and the output it has drawn for this writer.
    pub fn acknowledge_display(
        &self,
        lease: u64,
        epoch: u64,
        request_id: String,
        output_end: u64,
    ) -> bool {
        let frame = self.frames.borrow();
        if frame.status.phase != Phase::Attached
            || frame.status.request_id != request_id
            || output_end > frame.status.output_end
            || !self.control.live()
        {
            return false;
        }
        self.control
            .focus()
            .writer
            .displayed(lease, epoch, output_end)
    }

    pub fn blur_writer(&self, lease: u64) {
        let mut focus = self.control.focus();
        if focus.lease == Some(lease) {
            focus.clear();
        }
    }

    pub fn send_terminal_input(&self, lease: u64, epoch: u64, bytes: Vec<u8>) -> bool {
        if bytes.is_empty()
            || bytes.len() > self.input_limit
            || self.control.allowed(lease, epoch).is_none()
        {
            return false;
        }
        self.commands
            .try_send(Command::Input {
                lease,
                epoch,
                bytes,
                keyboard: true,
            })
            .is_ok()
    }

    pub fn send_terminal_cursor_key(
        &self,
        lease: u64,
        epoch: u64,
        key: MobileTerminalCursorKey,
    ) -> bool {
        if CURSOR_KEY_BYTES > self.input_limit || self.control.allowed(lease, epoch).is_none() {
            return false;
        }
        self.commands
            .try_send(Command::CursorKey { lease, epoch, key })
            .is_ok()
    }

    pub fn paste_terminal_input(&self, lease: u64, epoch: u64, bytes: Vec<u8>) -> bool {
        if bytes.is_empty()
            || bytes.len() > self.input_limit
            || self.control.allowed(lease, epoch).is_none()
        {
            return false;
        }
        self.commands
            .try_send(Command::Paste {
                lease,
                epoch,
                bytes,
            })
            .is_ok()
    }

    pub fn resize_terminal(&self, lease: u64, epoch: u64, rows: u16, cols: u16) -> Option<u64> {
        let size = dimensions(rows, cols).ok()?;
        self.control.allowed(lease, epoch)?;
        let permit = self.commands.try_reserve().ok()?;
        let prior = self
            .resize_requests
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |prior| {
                prior.checked_add(1)
            })
            .ok()?;
        let request = prior + 1;
        permit.send(Command::Resize {
            lease,
            epoch,
            request,
            size,
        });
        Some(request)
    }

    /// Waits for local queue space without reserving it across the FFI call
    /// or sending the resize. The platform must recheck its viewport intent
    /// and synchronously try admission again after the wait.
    pub async fn wait_for_resize_capacity(
        self: Arc<Self>,
        lease: u64,
        epoch: u64,
        rows: u16,
        cols: u16,
    ) -> bool {
        if dimensions(rows, cols).is_err()
            || self.resize_requests.load(Ordering::Relaxed) == u64::MAX
        {
            return false;
        }
        let Some(focus) = self.control.allowed(lease, epoch) else {
            return false;
        };
        wait_for_command_capacity(&self.commands, &focus, self.control.retired()).await
    }

    pub fn scroll_terminal(
        &self,
        lease: u64,
        epoch: u64,
        display_epoch: u64,
        delta: i16,
        row: u16,
        col: u16,
    ) -> bool {
        if delta == 0
            || self.control.display_epoch.load(Ordering::Acquire) != display_epoch
            || self.control.allowed(lease, epoch).is_none()
        {
            return false;
        }
        self.commands
            .try_send(Command::Scroll {
                lease,
                epoch,
                display_epoch,
                delta,
                row,
                col,
            })
            .is_ok()
    }

    pub fn detach_terminal(&self) -> bool {
        let submitted = self.commands.try_send(Command::Detach).is_ok();
        if submitted {
            self.control.focus().clear();
        }
        submitted
    }

    /// Ends exactly this terminal on its host, over the attached connection or,
    /// if that is gone, over a fresh one. Queued input is not sent any more and
    /// the window closes. The state is the last known one.
    ///
    /// An error means that this call sent no end request or that the host
    /// definitely refused it. A result without `confirmed` means that the
    /// request may have arrived. Each call sends at most one end request with
    /// an uncertain outcome. A new call asks for the state first.
    pub async fn end_remote(self: Arc<Self>) -> Result<MobileTerminalEnd> {
        let window = self.clone();
        super::on_runtime(
            &self.control.source.runtime,
            async move { window.end().await },
        )
        .await
    }

    pub fn stop_terminal(&self) {
        self.control.stop.cancel();
        self.control.text().clear();
        self.control.focus().clear();
    }

    pub fn can_read_screen(&self) -> bool {
        self.control.live() && self.frames.borrow().screen.is_some()
    }

    /// Frozen text belongs to the source view and the intact renderer epoch
    /// from which it was selected. A gap, resize or screen switch retires it immediately.
    pub fn can_read_selection(&self, display_epoch: u64) -> bool {
        self.can_read_screen()
            && self.control.display_epoch.load(Ordering::Acquire) == display_epoch
    }

    /// Reads up to 64 rows of a frozen copy of all retained text, starting at
    /// the absolute row `from_row`. Without `snapshot` the current text is
    /// frozen and replaces the previous copy. With the `epoch` of a result
    /// further pages of that same copy follow, whatever the terminal prints,
    /// scrolls or resizes meanwhile. Absent once the terminal is closed or the
    /// epoch is no longer held; an old epoch never starts a new copy.
    pub fn terminal_text(
        &self,
        from_row: u32,
        max_rows: u32,
        snapshot: Option<u64>,
    ) -> Option<MobileTerminalText> {
        // Every close cancels `stop` before it empties the slot, so this check
        // under the slot lock cannot leave text behind for a closed session.
        let mut slot = self.control.text();
        if !self.control.live() {
            return None;
        }
        let epoch = match snapshot {
            Some(epoch) => epoch,
            None => {
                let parser = self.parser.upgrade()?;
                let (display_epoch, text) = {
                    let mut parser = locked(&parser);
                    (
                        self.control.display_epoch.load(Ordering::Acquire),
                        parser.freeze(),
                    )
                };
                slot.replace(display_epoch, text)?
            }
        };
        slot.page(epoch, from_row, max_rows)
    }

    /// Frees the frozen text if `epoch` is still the one held.
    pub fn release_terminal_text(&self, epoch: u64) {
        self.control.text().release(epoch);
    }

    pub async fn next_frame(self: Arc<Self>, after: u64) -> Option<Arc<MobileTerminalFrame>> {
        let mut frames = self.frames.clone();
        loop {
            let frame = frames.borrow_and_update().clone();
            if frame.revision > after && (frame.screen.is_none() || self.control.live()) {
                return Some(frame);
            }
            frames.changed().await.ok()?;
        }
    }
}

impl Drop for MobileTerminalWindow {
    fn drop(&mut self) {
        self.control.stop.cancel();
        self.control.text().clear();
    }
}

struct Worker {
    control: Arc<Control>,
    connection: TerminalConnection,
    inbox: mpsc::Receiver<Command>,
    publisher: watch::Sender<Arc<MobileTerminalFrame>>,
    parser: Arc<Mutex<VtBuffer>>,
    input_limit: usize,
    screen: Arc<Projection>,
    screen_scope: Arc<()>,
    status: MobileTerminalStatus,
    revision: u64,
    pending: VecDeque<Pending>,
    notice: Option<MobileTerminalStreamIssue>,
    partial_input: Option<MobileTerminalPartialInput>,
    resize_receipt: Option<MobileTerminalResizeReceipt>,
    dirty: bool,
    screen_dirty: bool,
    input_echo: VecDeque<Instant>,
    sending_input: bool,
    _slot: OwnedSemaphorePermit,
}

impl Worker {
    async fn run(mut self) {
        if let Err(error) = self.drive().await {
            self.status.phase = Phase::Unknown;
            self.partial_input = None;
            if error == Error::GrantRequired {
                self.notice = Some(MobileTerminalStreamIssue::Denied);
            } else if let Some(receipt) = self.connection.partial_input_receipt()
                && self.control.live()
            {
                self.status.input_offset = receipt.offset;
                self.notice = None;
                self.record_partial_input(receipt.consumed_bytes, receipt.requested_bytes, true);
            } else {
                self.notice = Some(disconnect_notice(&self.pending, self.sending_input));
            }
        }
        self.control.stop.cancel();
        self.control.text().clear();
        let mut focus = self.control.focus();
        focus.clear();
        focus.writer.retire();
        drop(focus);
        self.publish(false);
    }

    async fn drive(&mut self) -> Result<()> {
        let mut render = tokio::time::interval(FRAME_INTERVAL);
        let mut deferred = None;
        let mut frame_due = false;
        let mut prefer_event = false;
        let mut echo_before_write = None;
        render.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // The successor uses the same pinned dial. This window keeps its slot.
        let source = Arc::clone(&self.control.source);
        let mut renewal = self.connection.renew_with(move || {
            let source = Arc::clone(&source);
            async move { source.connected().await }
        })?;
        loop {
            let ending = self.control.ending.is_cancelled();
            if ending && self.pending.is_empty() {
                return self.end_attached().await;
            }
            if renewal.is_prepared() && self.pending.is_empty() {
                // Show what has arrived. The move takes a few round trips.
                if std::mem::take(&mut self.dirty) {
                    self.publish(true);
                }
                frame_due = false;
                // Never cancelled: an abandoned detach has an unknown outcome.
                let moved = self.connection.hand_over(&mut renewal).await?;
                if !self.control.live() {
                    return Err(Error::Unknown);
                }
                if let Some(snapshot) = moved {
                    self.renewed(&snapshot)?;
                } else {
                    // Nothing moved. If the terminal ended meanwhile, its last
                    // output and final state are queued and precede any command.
                    while let Some(event) = ready_after_receipt(self.control.retired(), async {
                        self.connection.next_event().await.map_err(Error::from)
                    })
                    .await?
                    {
                        if self.handle_event(event, &mut render).await? {
                            return Ok(());
                        }
                    }
                }
                render.reset();
            }
            // New input waits until the outstanding receipts allow the move.
            // Once the end has begun, queued commands are never sent.
            let holding = ending || renewal.is_prepared();
            if frame_due {
                command_before_frame(&mut deferred, &mut self.inbox)?;
            }
            let display_epoch = self.control.display_epoch.load(Ordering::Acquire);
            let resizing = self
                .pending
                .iter()
                .any(|entry| matches!(entry, Pending::Resize { .. }));
            if deferred
                .as_ref()
                .is_some_and(|command| !command.matches_input_view(display_epoch, resizing))
            {
                deferred = None;
            }
            let mut deferred_focus = None;
            if let Some((lease, epoch)) = deferred.as_ref().and_then(Command::writer) {
                deferred_focus = self.control.allowed(lease, epoch);
                if deferred_focus.is_none()
                    && let Some(command) = deferred.take()
                {
                    let renewed = epoch != self.control.focus().epoch;
                    if let Command::Resize { request, size, .. } = command {
                        self.resize_completed(request, size, None);
                    } else if renewed && command.follows_live_output() {
                        // Accepted locally for the previous writer, never sent.
                        self.notice = Some(MobileTerminalStreamIssue::InputRefused);
                        self.dirty = true;
                    }
                }
            }
            let candidate = deferred.as_ref();
            // Only dispatch these bytes on this turn. Output may change the
            // mouse mode while the original gesture waits behind a receipt.
            let encoded_scroll = match candidate {
                Some(Command::Scroll {
                    lease,
                    epoch,
                    delta,
                    row,
                    col,
                    ..
                }) => locked(&self.parser)
                    .scroll_input(*delta, *row, *col)
                    .map(|bytes| Command::Input {
                        lease: *lease,
                        epoch: *epoch,
                        bytes,
                        keyboard: false,
                    }),
                _ => None,
            };
            let candidate = encoded_scroll.as_ref().or(candidate);
            // A v2 resize and short keystrokes share the same ordered writer.
            // A paste still uses the mode of the confirmed grid.
            let immediate = match candidate {
                Some(Command::Input {
                    bytes, keyboard, ..
                }) => {
                    (!resizing || *keyboard)
                        && self.connection.can_send_immediate_input(bytes.len())
                }
                Some(Command::CursorKey { .. }) => {
                    self.connection.can_send_immediate_input(CURSOR_KEY_BYTES)
                }
                Some(Command::Resize { .. }) => self.connection.can_send_immediate_resize(),
                Some(Command::Paste { bytes, .. }) if !resizing => {
                    self.connection.can_send_immediate_input(paste_wire_len(
                        bytes.len(),
                        locked(&self.parser).bracketed_paste(),
                    ))
                }
                _ => false,
            };
            let ready = !holding
                && candidate.is_some_and(|command| {
                    command_is_ready(command, immediate, self.pending.is_empty(), frame_due)
                });
            if ready
                && echo_before_write.is_some()
                && !matches!(candidate, Some(Command::Scroll { .. } | Command::Detach))
                && let Some(event) = ready_before_write(
                    &mut echo_before_write,
                    Instant::now(),
                    self.control.retired(),
                    async { self.connection.next_event().await.map_err(Error::from) },
                )
                .await?
            {
                if self.handle_event(event, &mut render).await? {
                    return Ok(());
                }
                // An immediate publication satisfies a due frame. Recheck the
                // original command against the new VT modes, lease and credits.
                frame_due &= self.dirty;
                continue;
            }
            if ready && let Some(command) = deferred.take() {
                self.dispatch(
                    encoded_scroll.unwrap_or(command),
                    immediate,
                    deferred_focus.take(),
                )
                .await?;
                // Poll a ready receipt or echo before draining further queued input.
                prefer_event = true;
            }
            if frame_due {
                frame_due = false;
                self.dirty = false;
                self.publish(true);
                render.reset();
                continue;
            }
            let next_event = self.connection.next_event();
            tokio::select! { biased;
                () = self.control.retired() => return Err(Error::Unknown),
                // Wakes an idle worker to end the terminal.
                () = self.control.ending.cancelled(), if !ending => {},
                // A stale FIFO head must not hold up the next writer while an
                // already submitted input or resize is waiting for its receipt.
                () = deferred_focus_revoked(deferred_focus.as_ref()) => {},
                // Stays pending while a successor waits for its handover.
                () = renewal.prepare() => {},
                ready = next_terminal_io(
                    (!holding && deferred.is_none()).then_some(&mut self.inbox),
                    async { next_event.await.map_err(Error::from) },
                    async {
                        if self.dirty {
                            render.tick().await;
                        } else {
                            std::future::pending().await
                        }
                    },
                    prefer_event,
                ) => {
                    match ready {
                        TerminalIo::FrameDue => frame_due = true,
                        TerminalIo::Command(command) => {
                            deferred = Some(command.ok_or(Error::Unknown)?);
                        }
                        TerminalIo::Event(event) => {
                            prefer_event = false;
                            if self.handle_event(event?, &mut render).await? {
                                return Ok(());
                            }
                            echo_before_write = self.input_echo.back().copied();
                        }
                    }
                }
            }
        }
    }

    async fn end_attached(&mut self) -> Result<()> {
        let control = Arc::clone(&self.control);
        tokio::select! { biased;
            () = control.retired() => Err(Error::Unknown),
            ended = self.detach_and_close() => ended,
        }
    }

    /// Only an unattached connection can close a terminal, so this detaches
    /// first. The detached generation is the one this window was writing to.
    async fn detach_and_close(&mut self) -> Result<()> {
        self.connection.begin_detach().await?;
        loop {
            let event = self.connection.next_event().await?;
            if self.update(event)? {
                break;
            }
        }
        if self.status.phase != Phase::Detached {
            // The terminal ended by itself.
            return Ok(());
        }
        let terminal = locked(&self.control.terminal).clone();
        self.control.end_sent.store(true, Ordering::Release);
        if let Err(error) = self.connection.begin_close(&terminal).await {
            let error = Error::from(error);
            // Any other error comes before the first byte of the request.
            self.control
                .end_sent
                .store(error == Error::Unknown, Ordering::Release);
            return Err(error);
        }
        match self.connection.next_event().await? {
            TerminalEvent::Status(snapshot) => {
                let closed = status(
                    &self.status.node_id,
                    &self.status.account,
                    &snapshot,
                    self.status.start_directory.as_deref(),
                );
                if !same_terminal(&self.status, &closed) {
                    return Err(Error::Unknown);
                }
                self.status = closed;
                Ok(())
            }
            TerminalEvent::Refused(code) => {
                self.control.end_sent.store(false, Ordering::Release);
                Err(super::refusal(code))
            }
            _ => Err(Error::Unknown),
        }
    }

    /// Continues this window as the next writer. The screen, its row diffs and
    /// the rendered output offset stay; the rest of the output still follows.
    fn renewed(&mut self, snapshot: &TerminalSnapshot) -> Result<()> {
        let next = status(
            &self.status.node_id,
            &self.status.account,
            snapshot,
            self.status.start_directory.as_deref(),
        );
        let rendered = locked(&self.parser).offset;
        if !continues(&self.status, &next, rendered) {
            return Err(Error::Unknown);
        }
        // The platform can only focus the published epoch once the gate moved.
        self.control
            .focus()
            .renew(next.writer_epoch, next.output_end)?;
        *locked(&self.control.terminal) = snapshot.terminal().clone();
        self.status.writer_epoch = next.writer_epoch;
        self.status.input_offset = next.input_offset;
        self.dirty = false;
        self.publish(true);
        Ok(())
    }

    async fn handle_event(
        &mut self,
        mut event: TerminalEvent,
        render: &mut tokio::time::Interval,
    ) -> Result<bool> {
        loop {
            let frame = frame_after_event(&mut self.input_echo, &event, Instant::now());
            if self.update(event)? {
                return Ok(true);
            }
            match frame {
                FrameAfterEvent::Coalesce => return Ok(false),
                FrameAfterEvent::PublishNow => {
                    self.dirty = false;
                    self.publish(true);
                    render.reset();
                    return Ok(false);
                }
                FrameAfterEvent::CheckEcho => {
                    // Each repeat consumes a pending input receipt. The in-flight
                    // limit bounds this loop even if several receipts arrive together.
                    let Some(next) = ready_after_receipt(self.control.retired(), async {
                        self.connection.next_event().await.map_err(Error::from)
                    })
                    .await?
                    else {
                        return Ok(false);
                    };
                    event = next;
                }
            }
        }
    }

    async fn dispatch(
        &mut self,
        mut command: Command,
        immediate: bool,
        focus: Option<CancellationToken>,
    ) -> Result<()> {
        if !self.control.live() {
            return Err(Error::Unknown);
        }
        let focus = match focus {
            Some(focus) => focus,
            None if matches!(command, Command::Detach) => CancellationToken::new(),
            None => return Err(Error::Unknown),
        };
        if focus.is_cancelled() {
            if let Command::Resize { request, size, .. } = command {
                self.resize_completed(request, size, None);
            }
            return Ok(());
        }
        let pending = match &mut command {
            Command::Input { bytes, .. } => Pending::Input(bytes.len()),
            Command::CursorKey { .. } => Pending::Input(CURSOR_KEY_BYTES),
            Command::Paste { bytes, .. } => {
                // The parser may change while this command waits for older inputs.
                let bracketed = locked(&self.parser).bracketed_paste();
                if let Err(notice) = frame_paste(bytes, bracketed, self.input_limit) {
                    self.notice = Some(notice);
                    self.dirty = true;
                    return Ok(());
                }
                Pending::Input(bytes.len())
            }
            Command::Resize { request, size, .. } => {
                if (size.rows, size.cols) == (self.status.rows, self.status.cols) {
                    self.resize_completed(*request, *size, Some(true));
                    return Ok(());
                }
                Pending::Resize {
                    request: *request,
                    size: *size,
                }
            }
            Command::Scroll { delta, .. } => {
                locked(&self.parser).scroll(*delta);
                self.screen_dirty = true;
                self.dirty = true;
                return Ok(());
            }
            Command::Detach => Pending::Detach,
        };
        let follow_live = command.follows_live_output();
        let sent = tokio::select! { biased;
            () = self.control.retired() => return Err(Error::Unknown),
            result = send_while_focused(&focus, async {
                // A failed or cancelled write can have reached the transport
                // before it was recorded in the queue of pending replies.
                self.sending_input = matches!(pending, Pending::Input(_));
                match command {
                    Command::Input { bytes, .. } | Command::Paste { bytes, .. } if immediate => {
                        self.connection.send_immediate_input(&bytes).await
                    }
                    Command::Input { bytes, .. } | Command::Paste { bytes, .. } => {
                        self.connection.send_input(&bytes).await
                    }
                    Command::CursorKey { key, .. } => {
                        let bytes = key.encode(locked(&self.parser).application_cursor());
                        if immediate {
                            self.connection.send_immediate_input(&bytes).await
                        } else {
                            self.connection.send_input(&bytes).await
                        }
                    }
                    Command::Resize { size, .. } if immediate => self.connection.send_immediate_resize(size).await,
                    Command::Resize { size, .. } => self.connection.begin_resize(size).await,
                    Command::Detach => self.connection.begin_detach().await,
                    _ => unreachable!("local scroll handled above"),
                }?;
                Ok(())
            }) => result?,
        };
        self.sending_input = false;
        if sent {
            self.pending.push_back(pending);
            // Return to the live viewport on send. A later receipt must never
            // undo a newer scroll, and only PTY output can supply the echo.
            if follow_live && !focus.is_cancelled() {
                let mut parser = locked(&self.parser);
                if parser.return_to_live() {
                    self.control.advance_display_epoch()?;
                    self.screen_dirty = true;
                    self.dirty = true;
                }
            }
        } else if let Pending::Resize { request, size } = pending {
            self.resize_completed(request, size, None);
        }
        Ok(())
    }

    // The parser and the display epoch change under one guard, so a frozen
    // text always carries the epoch it belongs to.
    fn update(&mut self, event: TerminalEvent) -> Result<bool> {
        match event {
            TerminalEvent::Output(block) => {
                let mut parser = locked(&self.parser);
                let was_alternate = parser.alternate_screen();
                if !parser.push(block.offset, &block.bytes) {
                    return Err(Error::Unknown);
                }
                if parser.alternate_screen() != was_alternate {
                    // The previous view's mouse gestures or selection must not
                    // carry over into the new view, even at the same dimensions.
                    self.control.advance_display_epoch()?;
                }
                self.status.output_end = parser.offset;
                self.screen_dirty = true;
            }
            TerminalEvent::OutputGap { from, to } => {
                let mut parser = locked(&self.parser);
                if !parser.gap(from, to) {
                    return Err(Error::Unknown);
                }
                self.control.advance_display_epoch()?;
                self.status.output_start = to;
                self.status.output_end = to;
                self.screen_dirty = true;
            }
            TerminalEvent::Resized(size) => {
                dimensions(size.rows, size.cols)?;
                let Some(Pending::Resize {
                    request,
                    size: expected,
                }) = self.pending.pop_front()
                else {
                    return Err(Error::Unknown);
                };
                if size != expected {
                    return Err(Error::Unknown);
                }
                {
                    let mut parser = locked(&self.parser);
                    parser.resize(size.rows, size.cols);
                    self.control.advance_display_epoch()?;
                }
                self.status.rows = size.rows;
                self.status.cols = size.cols;
                self.screen_dirty = true;
                self.resize_completed(request, size, Some(true));
            }
            TerminalEvent::ResizeRefused(size) => {
                let Some(Pending::Resize {
                    request,
                    size: expected,
                }) = self.pending.pop_front()
                else {
                    return Err(Error::Unknown);
                };
                if size != expected {
                    return Err(Error::Unknown);
                }
                self.resize_completed(request, size, Some(false));
            }
            TerminalEvent::InputConsumed { offset, bytes } => {
                let Some(Pending::Input(sent)) = self.pending.pop_front() else {
                    return Err(Error::Unknown);
                };
                self.status.input_offset = offset;
                self.notice = None;
                if bytes < sent {
                    self.record_partial_input(bytes, sent, false);
                }
            }
            TerminalEvent::State(snapshot) | TerminalEvent::Detached(snapshot) => {
                let final_status = status(
                    &self.status.node_id,
                    &self.status.account,
                    &snapshot,
                    self.status.start_directory.as_deref(),
                );
                if final_status.terminal_id != self.status.terminal_id
                    || final_status.writer_epoch != self.status.writer_epoch
                    || final_status.request_id != self.status.request_id
                    || final_status.phase == Phase::Attached
                {
                    return Err(Error::Unknown);
                }
                self.status = final_status;
                return Ok(true);
            }
            TerminalEvent::Refused(TerminalRefusal::Backpressure)
                if matches!(self.pending.front(), Some(Pending::Input(_))) =>
            {
                self.pending.pop_front();
                self.notice = Some(MobileTerminalStreamIssue::InputRefused);
            }
            TerminalEvent::Refused(code) => return Err(super::refusal(code)),
            _ => return Err(Error::Unknown),
        }
        if !self.control.live() {
            return Err(Error::Unknown);
        }
        self.dirty = true;
        Ok(false)
    }

    fn resize_completed(&mut self, request: u64, size: TerminalSize, accepted: Option<bool>) {
        // Keep this result in subsequent frames. Watch can coalesce a resize
        // acknowledgment with newer output before Android reads it.
        self.resize_receipt = Some(MobileTerminalResizeReceipt {
            request,
            rows: size.rows,
            cols: size.cols,
            accepted,
        });
        self.dirty = true;
    }

    fn record_partial_input(
        &mut self,
        consumed: usize,
        sent: usize,
        later_input_unconfirmed: bool,
    ) {
        // The PTY wire maximum bounds both counts. Keep the receipt on
        // subsequent frames in case the Android watch coalesces updates.
        self.partial_input = Some(MobileTerminalPartialInput {
            revision: self.revision.saturating_add(1),
            consumed_bytes: consumed as u32,
            requested_bytes: sent as u32,
            later_input_unconfirmed,
        });
    }

    fn publish(&mut self, display: bool) {
        if display && std::mem::take(&mut self.screen_dirty) {
            self.screen = Arc::new(locked(&self.parser).project());
        }
        self.revision = self.revision.saturating_add(1);
        self.publisher.send_replace(Arc::new(MobileTerminalFrame {
            revision: self.revision,
            screen_scope: self.screen_scope.clone(),
            display_epoch: self.control.display_epoch.load(Ordering::Acquire),
            status: self.status.clone(),
            screen: display.then(|| self.screen.clone()),
            notice: self.notice,
            partial_input: self.partial_input,
            resize_receipt: self.resize_receipt,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_warns_for_attempted_input_without_a_receipt() {
        let controls = VecDeque::from([
            Pending::Resize {
                request: 1,
                size: TerminalSize { rows: 24, cols: 80 },
            },
            Pending::Detach,
        ]);
        assert_eq!(
            disconnect_notice(&controls, false),
            MobileTerminalStreamIssue::Ended
        );
        assert_eq!(
            disconnect_notice(&controls, true),
            MobileTerminalStreamIssue::InputUnconfirmed
        );

        let mut pending = controls;
        pending.push_front(Pending::Input(3));
        assert_eq!(
            disconnect_notice(&pending, false),
            MobileTerminalStreamIssue::InputUnconfirmed
        );
        assert!(matches!(pending.pop_front(), Some(Pending::Input(3))));
        assert_eq!(
            disconnect_notice(&pending, false),
            MobileTerminalStreamIssue::Ended
        );
    }

    #[test]
    fn ready_frame_defers_bulk_input_but_allows_immediate_keys() {
        let short_key = Command::Input {
            lease: 1,
            epoch: 1,
            bytes: vec![b'x'],
            keyboard: true,
        };
        let bulk_commit = Command::Input {
            lease: 1,
            epoch: 1,
            bytes: vec![b'x'; 1024],
            keyboard: true,
        };
        let paste = Command::Paste {
            lease: 1,
            epoch: 1,
            bytes: vec![b'x'; 1024],
        };
        assert!(command_is_ready(&short_key, true, true, true));
        assert!(command_is_ready(&short_key, true, false, true));
        assert!(!command_is_ready(&bulk_commit, false, true, true));
        assert!(!command_is_ready(&bulk_commit, false, false, false));
        assert!(command_is_ready(&bulk_commit, false, true, false));
        assert!(!command_is_ready(&paste, false, true, true));
        assert!(command_is_ready(&paste, false, true, false));
    }

    #[test]
    fn old_grid_scrolls_are_discarded_without_holding_up_keyboard_input() {
        let scroll = Command::Scroll {
            lease: 1,
            epoch: 1,
            display_epoch: 7,
            delta: 1,
            row: 20,
            col: 60,
        };
        assert!(scroll.matches_input_view(7, false));
        assert!(!scroll.matches_input_view(7, true));
        assert!(!scroll.matches_input_view(8, false));

        let key = Command::Input {
            lease: 1,
            epoch: 1,
            bytes: vec![b'k'],
            keyboard: true,
        };
        assert!(key.matches_input_view(8, true));
    }

    #[test]
    fn typing_and_pasting_follow_live_output_but_encoded_scroll_does_not() {
        let input = |keyboard| Command::Input {
            lease: 1,
            epoch: 1,
            bytes: b"\x1b[A".to_vec(),
            keyboard,
        };
        let cursor = Command::CursorKey {
            lease: 1,
            epoch: 1,
            key: MobileTerminalCursorKey::Up,
        };
        let paste = Command::Paste {
            lease: 1,
            epoch: 1,
            bytes: vec![b'x'],
        };

        assert!(input(true).follows_live_output());
        assert!(!input(false).follows_live_output());
        assert!(cursor.follows_live_output());
        assert!(paste.follows_live_output());
        assert!(!Command::Detach.follows_live_output());
    }

    #[test]
    fn cursor_keys_follow_the_live_parser_mode_before_the_next_projection() {
        let mut parser = VtBuffer::new(4, 12, 0);
        let keys = [
            (MobileTerminalCursorKey::Up, b'A'),
            (MobileTerminalCursorKey::Down, b'B'),
            (MobileTerminalCursorKey::Right, b'C'),
            (MobileTerminalCursorKey::Left, b'D'),
            (MobileTerminalCursorKey::Home, b'H'),
            (MobileTerminalCursorKey::End, b'F'),
        ];
        let _ = parser.project();
        for (key, suffix) in keys {
            assert_eq!(
                key.encode(parser.application_cursor()),
                [0x1b, b'[', suffix]
            );
        }

        assert!(parser.push(0, b"\x1b[?1h"));
        for (key, suffix) in keys {
            assert_eq!(
                key.encode(parser.application_cursor()),
                [0x1b, b'O', suffix]
            );
        }
        assert!(parser.push(parser.offset, b"\x1b[?1l"));
        assert_eq!(
            MobileTerminalCursorKey::Up.encode(parser.application_cursor()),
            *b"\x1b[A"
        );
    }

    fn attached_status() -> MobileTerminalStatus {
        MobileTerminalStatus {
            request_id: "request".into(),
            node_id: "node".into(),
            account: "account".into(),
            profile: "profile".into(),
            terminal_id: "terminal".into(),
            writer_epoch: 1,
            phase: Phase::Attached,
            rows: 4,
            cols: 12,
            input_offset: 0,
            output_start: 0,
            output_end: 6,
            exit_code: None,
            signal: None,
            start_directory: None,
        }
    }

    fn in_phase(phase: Phase) -> MobileTerminalStatus {
        MobileTerminalStatus {
            phase,
            start_directory: Some("/srv/project".into()),
            ..attached_status()
        }
    }

    /// Answers in order and records whether each request was an end.
    struct FakeHost {
        replies: VecDeque<Result<Phase>>,
        requests: Vec<bool>,
    }

    impl FakeHost {
        fn new(replies: impl IntoIterator<Item = Result<Phase>>) -> Self {
            Self {
                replies: replies.into_iter().collect(),
                requests: Vec::new(),
            }
        }

        fn closes(&self) -> usize {
            self.requests.iter().filter(|end| **end).count()
        }

        async fn end(&mut self, last: Phase, sent: bool) -> Result<MobileTerminalEnd> {
            let dial = async move { Ok(FakeLink(self)) };
            end_elsewhere(dial, in_phase(last), sent).await
        }
    }

    struct FakeLink<'a>(&'a mut FakeHost);

    impl EndLink for FakeLink<'_> {
        async fn request(&mut self, end: bool) -> Result<MobileTerminalStatus> {
            self.0.requests.push(end);
            self.0.replies.pop_front().unwrap().map(in_phase)
        }
    }

    fn ended_as(end: Result<MobileTerminalEnd>, phase: Phase, confirmed: bool) -> bool {
        end.is_ok_and(|end| {
            end.status.phase == phase
                && end.confirmed == confirmed
                && end.status.start_directory.as_deref() == Some("/srv/project")
        })
    }

    #[test]
    fn only_an_accepted_or_final_state_counts_as_ended() {
        for phase in [Phase::Closing, Phase::Exited, Phase::Revoked, Phase::Lost] {
            assert!(is_ended(phase));
        }
        for phase in [Phase::Attached, Phase::Detached, Phase::Unknown] {
            assert!(!is_ended(phase));
        }
    }

    #[tokio::test]
    async fn a_failed_dial_is_an_error_only_while_no_close_was_sent() {
        let dial = |error| async move { Err::<FakeLink<'static>, _>(error) };
        for (error, reported) in [
            (Error::Unavailable, Error::Unavailable),
            (Error::Unknown, Error::Unavailable),
            (Error::ProfileChanged, Error::ProfileChanged),
        ] {
            let unsent = end_elsewhere(dial(error), in_phase(Phase::Unknown), false).await;
            assert_eq!(unsent.err(), Some(reported));
            let sent = end_elsewhere(dial(error), in_phase(Phase::Unknown), true).await;
            assert!(ended_as(sent, Phase::Unknown, false));
        }
    }

    #[tokio::test]
    async fn a_running_terminal_is_closed_exactly_once() {
        let mut host = FakeHost::new([Ok(Phase::Detached), Ok(Phase::Closing)]);
        assert!(ended_as(
            host.end(Phase::Unknown, false).await,
            Phase::Closing,
            true
        ));
        assert_eq!(host.requests, [false, true]);
    }

    #[tokio::test]
    async fn a_sent_close_is_only_observed_and_an_ended_terminal_never_closed_again() {
        let mut running = FakeHost::new([Ok(Phase::Detached)]);
        assert!(ended_as(
            running.end(Phase::Unknown, true).await,
            Phase::Detached,
            false
        ));
        assert_eq!(running.requests, [false]);

        for sent in [false, true] {
            let mut exited = FakeHost::new([Ok(Phase::Exited)]);
            assert!(ended_as(
                exited.end(Phase::Unknown, sent).await,
                Phase::Exited,
                true
            ));
            assert_eq!(exited.requests, [false]);
        }

        let mut lost = FakeHost::new([Err(Error::Unknown), Err(Error::Unknown)]);
        assert!(ended_as(
            lost.end(Phase::Unknown, true).await,
            Phase::Unknown,
            false
        ));
        assert_eq!(
            lost.end(Phase::Unknown, false).await.err(),
            Some(Error::Unavailable)
        );
        assert_eq!(lost.closes(), 0);
    }

    #[tokio::test]
    async fn a_lost_close_reply_is_unconfirmed_and_the_next_call_asks_first() {
        let mut host = FakeHost::new([
            Ok(Phase::Detached),
            Err(Error::Unknown),
            Ok(Phase::Detached),
            Ok(Phase::Closing),
        ]);
        assert!(ended_as(
            host.end(Phase::Unknown, false).await,
            Phase::Detached,
            false
        ));
        assert_eq!(host.closes(), 1);
        assert!(ended_as(
            host.end(Phase::Detached, false).await,
            Phase::Closing,
            true
        ));
        assert_eq!(host.requests, [false, true, false, true]);
    }

    #[tokio::test]
    async fn a_definite_refusal_of_the_close_is_an_error() {
        let mut host = FakeHost::new([Ok(Phase::Attached), Err(Error::Stale)]);
        assert_eq!(
            host.end(Phase::Unknown, false).await.err(),
            Some(Error::Stale)
        );
        assert_eq!(host.closes(), 1);
    }

    #[test]
    fn a_renewed_writer_ends_the_old_lease_and_moves_the_epoch_once() {
        let mut focus = Focus {
            epoch: 7,
            writer: WriterGate::new(7, 0),
            lease: None,
            cancelled: CancellationToken::new(),
        };
        let old = focus.writer.focus(7).unwrap();
        focus.lease = Some(old);
        assert!(focus.writer.displayed(old, 7, 0));
        let cancelled = focus.cancelled.clone();

        assert_eq!(focus.renew(8, 40), Ok(()));
        assert!(cancelled.is_cancelled());
        assert_eq!(focus.lease, None);
        assert_eq!(focus.epoch, 8);
        assert_eq!(focus.writer.replay_through(), 40);
        assert!(!focus.writer.permits(old, 7));
        assert!(!focus.writer.permits(old, 8));

        assert_eq!(focus.renew(8, 50), Err(Error::Unknown));
        assert_eq!(focus.epoch, 8);
        assert_eq!(focus.writer.replay_through(), 40);
    }

    #[test]
    fn only_the_next_generation_of_the_same_terminal_continues_a_window() {
        let current = MobileTerminalStatus {
            input_offset: 3,
            ..attached_status()
        };
        let next = MobileTerminalStatus {
            writer_epoch: 2,
            output_start: 4,
            output_end: 9,
            ..current.clone()
        };
        assert!(continues(&current, &next, 6));
        assert!(continues(&current, &next, 9));
        assert!(!continues(&current, &next, 10));

        let changes: [fn(&mut MobileTerminalStatus); 9] = [
            |next| next.terminal_id = "other".into(),
            |next| next.request_id = "other".into(),
            |next| next.profile = "other".into(),
            |next| next.writer_epoch = 1,
            |next| next.phase = Phase::Detached,
            |next| next.phase = Phase::Unknown,
            |next| next.rows = 5,
            |next| next.cols = 13,
            |next| next.input_offset = 2,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut changed = next.clone();
            change(&mut changed);
            assert!(!continues(&current, &changed, 6), "change {index}");
        }
    }

    #[test]
    fn a_renewed_writer_keeps_the_screen_and_its_row_diffs() {
        let mut parser = VtBuffer::new(4, 12, 0);
        assert!(parser.push(0, b"before"));
        let screen = Arc::new(parser.project());
        let before = Arc::new(MobileTerminalFrame {
            revision: 1,
            screen_scope: Arc::new(()),
            display_epoch: 0,
            status: attached_status(),
            screen: Some(screen.clone()),
            notice: None,
            partial_input: None,
            resize_receipt: None,
        });
        let after = MobileTerminalFrame {
            revision: 2,
            screen_scope: before.screen_scope.clone(),
            display_epoch: 0,
            status: MobileTerminalStatus {
                writer_epoch: 2,
                ..before.status.clone()
            },
            screen: Some(screen),
            notice: None,
            partial_input: None,
            resize_receipt: None,
        };
        let update = after.screen_update_since(Some(before)).unwrap();
        assert!(!update.replace);
        assert!(update.changed.is_empty());
    }

    #[test]
    fn terminal_gap_replaces_screen_even_at_the_same_geometry() {
        let mut parser = VtBuffer::new(4, 12, 0);
        assert!(parser.push(0, b"before"));
        let before = Arc::new(MobileTerminalFrame {
            revision: 1,
            screen_scope: Arc::new(()),
            display_epoch: 0,
            status: attached_status(),
            screen: Some(Arc::new(parser.project())),
            notice: None,
            partial_input: None,
            resize_receipt: None,
        });
        assert!(parser.gap(6, 12));
        let after = MobileTerminalFrame {
            revision: 4,
            screen_scope: before.screen_scope.clone(),
            display_epoch: 1,
            status: MobileTerminalStatus {
                output_start: 12,
                output_end: 12,
                ..before.status.clone()
            },
            screen: Some(Arc::new(parser.project())),
            notice: None,
            partial_input: None,
            resize_receipt: None,
        };
        let update = after.screen_update_since(Some(before)).unwrap();
        assert!(update.replace);
        assert_eq!(update.display_epoch, 1);
        assert_eq!(update.changed.len(), 4);
        assert!(
            update
                .changed
                .iter()
                .all(|change| !change.row.text.contains("before"))
        );
    }

    #[test]
    fn screen_delta_covers_every_changed_row_between_nonadjacent_frames() {
        let mut parser = VtBuffer::new(4, 12, 0);
        assert!(parser.push(0, b"\x1b[?25l"));
        let initial = parser.project();
        assert!(parser.push(parser.offset, b"one"));
        let middle = parser.project();
        assert!(parser.push(parser.offset, b"\x1b[3;1Hthree"));
        let latest = parser.project();

        assert_eq!(screen_row_changes(&latest, None).len(), 4);
        let successive = screen_row_changes(&latest, Some(&middle));
        assert_eq!(
            successive
                .iter()
                .map(|change| change.index)
                .collect::<Vec<_>>(),
            vec![2]
        );
        let coalesced = screen_row_changes(&latest, Some(&initial));
        assert_eq!(
            coalesced
                .iter()
                .map(|change| change.index)
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert!(coalesced[0].row.text.starts_with("one"));
        assert!(coalesced[1].row.text.starts_with("three"));
        assert!(screen_row_changes(&latest, Some(&latest)).is_empty());
    }

    #[tokio::test]
    async fn revoked_deferred_focus_wakes_the_queue_without_waiting_for_a_reply() {
        let focus = CancellationToken::new();
        let revoke = async {
            tokio::task::yield_now().await;
            focus.cancel();
        };
        let held_reply = std::future::pending::<()>();
        let queue = async {
            tokio::select! {
                () = deferred_focus_revoked(Some(&focus)) => {},
                () = held_reply => unreachable!("the previous operation still awaits a reply"),
            }
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(revoke, queue);
        })
        .await
        .expect("focus loss must wake the deferred queue");
    }

    #[tokio::test]
    async fn resize_capacity_wait_never_enqueues_or_holds_a_permit() {
        let (sender, mut inbox) = mpsc::channel(1);
        assert!(sender.try_send(Command::Detach).is_ok());
        let focus = CancellationToken::new();
        let wait = wait_for_command_capacity(&sender, &focus, std::future::pending());
        tokio::pin!(wait);
        tokio::select! { biased;
            _ = &mut wait => panic!("a full queue must keep the readiness wait pending"),
            () = std::future::ready(()) => {},
        }

        assert!(matches!(inbox.try_recv(), Ok(Command::Detach)));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), wait)
                .await
                .unwrap()
        );
        assert!(matches!(
            inbox.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(sender.try_send(Command::Detach).is_ok());
    }

    #[tokio::test]
    async fn resize_capacity_wait_aborts_when_the_writer_is_revoked() {
        let (sender, mut inbox) = mpsc::channel(1);
        assert!(sender.try_send(Command::Detach).is_ok());
        let focus = CancellationToken::new();
        let wait = wait_for_command_capacity(&sender, &focus, std::future::pending());
        tokio::pin!(wait);
        tokio::select! { biased;
            _ = &mut wait => panic!("a full queue must keep the readiness wait pending"),
            () = std::future::ready(()) => {},
        }

        focus.cancel();
        assert!(
            !tokio::time::timeout(Duration::from_secs(1), wait)
                .await
                .unwrap()
        );
        assert!(matches!(inbox.try_recv(), Ok(Command::Detach)));
        assert!(matches!(
            inbox.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn ready_receipt_gets_one_turn_between_queued_keystrokes() {
        use std::future::pending;

        let (sender, mut inbox) = mpsc::channel(2);
        for key in [b'a', b'b'] {
            assert!(
                sender
                    .try_send(Command::Input {
                        lease: 1,
                        epoch: 1,
                        bytes: vec![key],
                        keyboard: true,
                    })
                    .is_ok()
            );
        }
        let receipt = || {
            std::future::ready(Ok(TerminalEvent::InputConsumed {
                offset: 1,
                bytes: 1,
            }))
        };

        assert!(matches!(
            next_terminal_io(Some(&mut inbox), receipt(), pending(), false).await,
            TerminalIo::Command(Some(Command::Input { bytes, .. })) if bytes == b"a"
        ));
        assert!(matches!(
            next_terminal_io(Some(&mut inbox), receipt(), pending(), true).await,
            TerminalIo::Event(Ok(TerminalEvent::InputConsumed {
                offset: 1,
                bytes: 1
            }))
        ));
        assert!(matches!(
            next_terminal_io(Some(&mut inbox), pending(), pending(), true).await,
            TerminalIo::Command(Some(Command::Input { bytes, .. })) if bytes == b"b"
        ));
    }

    #[tokio::test]
    async fn due_frame_cannot_dispatch_a_second_key_ahead_of_a_ready_receipt() {
        use std::future::ready;

        let (sender, mut inbox) = mpsc::channel(1);
        assert!(
            sender
                .try_send(Command::Input {
                    lease: 1,
                    epoch: 1,
                    bytes: vec![b'b'],
                    keyboard: true,
                })
                .is_ok()
        );
        let receipt = ready(Ok(TerminalEvent::InputConsumed {
            offset: 1,
            bytes: 1,
        }));
        assert!(matches!(
            next_terminal_io(Some(&mut inbox), receipt, ready(()), true).await,
            TerminalIo::Event(Ok(TerminalEvent::InputConsumed {
                offset: 1,
                bytes: 1
            }))
        ));

        // The socket stays readable. The next frame still gets its FIFO turn.
        let output = TerminalEvent::Output(harwness_sdk::TerminalOutput::new(0, vec![b'a']));
        assert!(matches!(
            next_terminal_io(Some(&mut inbox), ready(Ok(output)), ready(()), false).await,
            TerminalIo::FrameDue
        ));
        let mut deferred = None;
        command_before_frame(&mut deferred, &mut inbox).unwrap();
        assert!(matches!(deferred, Some(Command::Input { bytes, .. }) if bytes == b"b"));
    }

    #[tokio::test]
    async fn due_frame_never_waits_for_a_receipt_even_with_a_deferred_command() {
        use std::future::{pending, ready};

        let turn = tokio::select! { biased;
            turn = next_terminal_io(None, pending(), ready(()), true) => turn,
            () = ready(()) => panic!("a pending receipt blocked a due frame"),
        };
        assert!(matches!(turn, TerminalIo::FrameDue));
    }

    #[tokio::test]
    async fn revoked_focus_discards_an_unstarted_send_without_losing_the_socket() {
        let focus = CancellationToken::new();
        focus.cancel();
        let mut polled = false;
        let outcome = send_while_focused(&focus, async {
            polled = true;
            Ok(())
        })
        .await;
        assert_eq!(outcome, Ok(false));
        assert!(!polled);
    }

    #[tokio::test]
    async fn revoked_focus_after_the_send_is_polled_keeps_the_outcome_unknown() {
        let focus = CancellationToken::new();
        let outcome = send_while_focused(&focus, async {
            focus.cancel();
            std::future::pending().await
        })
        .await;
        assert_eq!(outcome, Err(Error::Unknown));
    }

    #[tokio::test]
    async fn buffered_pty_echo_can_publish_before_the_next_queued_key() {
        use std::future::{pending, ready};

        let (sender, mut inbox) = mpsc::channel(1);
        assert!(
            sender
                .try_send(Command::Input {
                    lease: 1,
                    epoch: 1,
                    bytes: vec![b'b'],
                    keyboard: true,
                })
                .is_ok()
        );
        let receipt = TerminalEvent::InputConsumed {
            offset: 1,
            bytes: 1,
        };
        let mut echo = VecDeque::new();
        let now = Instant::now();
        assert_eq!(
            frame_after_event(&mut echo, &receipt, now),
            FrameAfterEvent::CheckEcho
        );
        let output = TerminalEvent::Output(harwness_sdk::TerminalOutput::new(0, vec![b'a']));
        let event = tokio::select! { biased;
            next = ready_after_receipt(pending(), ready(Ok(output))) => next.unwrap().unwrap(),
            _ = inbox.recv() => panic!("a ready echo was deferred behind a queued write"),
        };
        assert_eq!(
            frame_after_event(&mut echo, &event, now),
            FrameAfterEvent::PublishNow
        );
        assert!(matches!(
            next_terminal_io(Some(&mut inbox), pending(), pending(), false).await,
            TerminalIo::Command(Some(Command::Input { bytes, .. })) if bytes == b"b"
        ));
    }

    #[tokio::test]
    async fn echo_that_became_ready_after_a_receipt_or_resize_precedes_the_next_write() {
        use FrameAfterEvent::{CheckEcho, PublishNow};
        use std::future::{pending, ready};

        let now = Instant::now();
        for resize in [false, true] {
            let mut echo = VecDeque::new();
            let receipt = TerminalEvent::InputConsumed {
                offset: 1,
                bytes: 1,
            };
            assert_eq!(frame_after_event(&mut echo, &receipt, now), CheckEcho);
            if resize {
                let resized = TerminalEvent::Resized(TerminalSize { rows: 24, cols: 80 });
                let next = ready_after_receipt(pending(), ready(Ok(resized)))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(frame_after_event(&mut echo, &next, now), PublishNow);
            } else {
                assert!(
                    ready_after_receipt(pending(), pending())
                        .await
                        .unwrap()
                        .is_none()
                );
            }

            let mut deadline = echo.back().copied();
            let output = TerminalEvent::Output(harwness_sdk::TerminalOutput::new(0, vec![b'a']));
            let event = tokio::select! { biased;
                next = ready_before_write(&mut deadline, now, pending(), ready(Ok(output))) => {
                    next.unwrap().unwrap()
                }
                () = ready(()) => panic!("a ready echo was left behind the next write"),
            };
            assert_eq!(frame_after_event(&mut echo, &event, now), PublishNow);
            assert!(echo.is_empty());
            let next = ready_before_write(&mut deadline, now, pending(), async {
                panic!("a second read would delay the queued command")
            })
            .await;
            assert!(matches!(next, Ok(None)));
        }
    }

    #[tokio::test]
    async fn queued_write_never_waits_for_an_echo_or_reads_outside_the_window() {
        use std::future::{pending, ready};

        let now = Instant::now();
        let mut deadline = Some(now + ECHO_WINDOW);
        let miss = tokio::select! { biased;
            next = ready_before_write(&mut deadline, now, pending(), pending()) => next,
            () = ready(()) => panic!("an echo-disabled terminal blocked the command"),
        };
        assert!(matches!(miss, Ok(None)));
        assert!(deadline.is_none());

        deadline = Some(now);
        let expired = ready_before_write(&mut deadline, now, pending(), async {
            panic!("an expired echo must not trigger a socket read")
        })
        .await;
        assert!(matches!(expired, Ok(None)));

        deadline = Some(now + ECHO_WINDOW);
        let retired = ready_before_write(&mut deadline, now, ready(()), async {
            panic!("a retired terminal must not poll the socket")
        })
        .await;
        assert!(matches!(retired, Err(Error::Unknown)));
    }

    #[tokio::test]
    async fn echo_check_never_waits_or_reads_after_retirement() {
        use std::future::{pending, ready};

        let empty = tokio::select! { biased;
            result = ready_after_receipt(pending(), pending()) => result,
            () = ready(()) => panic!("checking for an echo blocked the next turn"),
        };
        assert!(matches!(empty, Ok(None)));
        let result = ready_after_receipt(ready(()), async {
            panic!("a retired terminal must not poll the socket")
        })
        .await;
        assert!(matches!(result, Err(Error::Unknown)));
        let error = ready_after_receipt(pending(), ready(Err(Error::GrantRequired))).await;
        assert!(matches!(error, Err(Error::GrantRequired)));
    }

    #[test]
    fn consecutive_receipts_give_separate_echo_frames_low_latency() {
        use FrameAfterEvent::{CheckEcho, Coalesce, PublishNow};

        let output = TerminalEvent::Output(harwness_sdk::TerminalOutput::new(0, vec![b'x']));
        let receipt = |offset, bytes| TerminalEvent::InputConsumed { offset, bytes };
        let mut echo = VecDeque::new();
        let now = Instant::now();

        assert_eq!(frame_after_event(&mut echo, &output, now), Coalesce);
        assert_eq!(frame_after_event(&mut echo, &receipt(0, 0), now), Coalesce);
        assert_eq!(frame_after_event(&mut echo, &output, now), Coalesce);

        for offset in 1..=2 {
            assert_eq!(
                frame_after_event(&mut echo, &receipt(offset, 1), now),
                CheckEcho
            );
        }
        assert_eq!(frame_after_event(&mut echo, &output, now), PublishNow);
        assert_eq!(frame_after_event(&mut echo, &output, now), PublishNow);
        assert_eq!(frame_after_event(&mut echo, &output, now), Coalesce);

        for offset in 1..=ECHO_SLOTS + 1 {
            frame_after_event(&mut echo, &receipt(offset as u64, 1), now);
        }
        assert_eq!(echo.len(), ECHO_SLOTS);
        assert_eq!(
            frame_after_event(&mut echo, &output, now + ECHO_WINDOW),
            Coalesce,
        );
    }

    #[test]
    fn delayed_pty_echo_bypasses_the_frame_timer() {
        use FrameAfterEvent::{CheckEcho, Coalesce, PublishNow};

        let now = Instant::now();
        let mut echo = VecDeque::new();
        let receipt = TerminalEvent::InputConsumed {
            offset: 1,
            bytes: 1,
        };
        let output = TerminalEvent::Output(harwness_sdk::TerminalOutput::new(0, vec![b'x']));
        assert_eq!(frame_after_event(&mut echo, &receipt, now), CheckEcho);
        let arrival = now + Duration::from_millis(80);
        assert_eq!(frame_after_event(&mut echo, &output, arrival), PublishNow);
        assert_eq!(frame_after_event(&mut echo, &output, arrival), Coalesce);
    }

    #[test]
    fn resize_replies_preserve_the_echo_slot_and_output_gaps_retire_it() {
        use FrameAfterEvent::{Coalesce, PublishNow};

        let size = TerminalSize { rows: 24, cols: 80 };
        let now = Instant::now();
        let mut echo = VecDeque::new();
        assert_eq!(
            frame_after_event(&mut echo, &TerminalEvent::Resized(size), now),
            PublishNow,
        );
        assert!(echo.is_empty());
        let receipt = TerminalEvent::InputConsumed {
            offset: 1,
            bytes: 1,
        };
        frame_after_event(&mut echo, &receipt, now);
        assert_eq!(
            frame_after_event(&mut echo, &TerminalEvent::ResizeRefused(size), now),
            PublishNow,
        );
        assert_eq!(echo.len(), 1);
        assert_eq!(
            frame_after_event(&mut echo, &TerminalEvent::OutputGap { from: 1, to: 5 }, now),
            PublishNow,
        );
        assert!(echo.is_empty());
        let output = TerminalEvent::Output(harwness_sdk::TerminalOutput::new(5, vec![b'x']));
        assert_eq!(frame_after_event(&mut echo, &output, now), Coalesce);
    }

    #[test]
    fn paste_uses_the_current_vt_mode_and_counts_framing_in_the_limit() {
        let mut parser = VtBuffer::new(24, 80, 0);
        let content = "first\n第二".as_bytes();
        let mut plain = content.to_vec();
        assert_eq!(
            frame_paste(&mut plain, parser.bracketed_paste(), content.len()),
            Ok(())
        );
        assert_eq!(plain, content);

        let enable = b"\x1b[?2004h";
        assert!(parser.push(0, enable));
        let wire_len = paste_wire_len(content.len(), true);
        let mut bracketed = content.to_vec();
        assert!(frame_paste(&mut bracketed, parser.bracketed_paste(), wire_len - 1).is_err());
        assert_eq!(bracketed, content);
        assert_eq!(
            frame_paste(&mut bracketed, parser.bracketed_paste(), wire_len),
            Ok(())
        );
        assert_eq!(bracketed, [PASTE_START, content, PASTE_END].concat());

        assert!(parser.push(enable.len() as u64, b"\x1b[?2004l"));
        let mut plain_again = content.to_vec();
        assert_eq!(
            frame_paste(&mut plain_again, parser.bracketed_paste(), content.len()),
            Ok(())
        );
        assert_eq!(plain_again, content);
    }

    #[test]
    fn bracketed_paste_rejects_an_embedded_terminator_without_a_partial_frame() {
        for raw in [
            b"first\x1b[201~\nsecond".as_slice(),
            b"first\x9b201~\nsecond".as_slice(),
        ] {
            let mut content = raw.to_vec();
            assert!(frame_paste(&mut content, true, 64).is_err());
            assert_eq!(content, raw);
        }
    }

    #[test]
    fn a_due_frame_admits_only_one_ready_command_and_does_not_skip_the_fifo_head() {
        let (sender, mut inbox) = mpsc::channel(2);
        assert!(
            sender
                .try_send(Command::Input {
                    lease: 1,
                    epoch: 1,
                    bytes: vec![b'k'],
                    keyboard: true,
                })
                .is_ok()
        );
        assert!(sender.try_send(Command::Detach).is_ok());

        let mut deferred = Some(Command::Resize {
            lease: 1,
            epoch: 1,
            request: 1,
            size: TerminalSize { rows: 24, cols: 80 },
        });
        assert!(command_before_frame(&mut deferred, &mut inbox).is_ok());
        assert!(matches!(deferred.take(), Some(Command::Resize { .. })));

        assert!(command_before_frame(&mut deferred, &mut inbox).is_ok());
        assert!(matches!(deferred.take(), Some(Command::Input { bytes, .. }) if bytes == b"k"));
        assert!(matches!(inbox.try_recv(), Ok(Command::Detach)));
    }
}

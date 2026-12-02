//! One worker and one bounded command queue per exact terminal writer.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use harwness_sdk::{TerminalConnection, TerminalEvent, TerminalRefusal, TerminalSize};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::{
    MobileTerminalError as Error, MobileTerminalPhase as Phase, MobileTerminalSource,
    MobileTerminalStatus, Result, dimensions,
    screen::{MobileTerminalStyle, Projection, VtBuffer},
    status,
    writer::WriterGate,
};

const COMMAND_CAPACITY: usize = 64;
const FRAME_INTERVAL: Duration = Duration::from_millis(8);

#[derive(uniffi::Object)]
pub struct MobileTerminalFrame {
    revision: u64,
    status: MobileTerminalStatus,
    screen: Option<Projection>,
    notice: Option<String>,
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
        self.notice.clone()
    }
    pub fn lines(&self) -> Vec<String> {
        self.screen
            .as_ref()
            .map(|screen| screen.lines.clone())
            .unwrap_or_default()
    }
    pub fn styles(&self, row: u16) -> Vec<MobileTerminalStyle> {
        self.screen
            .as_ref()
            .and_then(|screen| screen.styles.get(usize::from(row)))
            .cloned()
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

struct Focus {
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
}

struct Control {
    source: Arc<MobileTerminalSource>,
    stop: CancellationToken,
    focus: Mutex<Focus>,
    epoch: u64,
}

impl Control {
    fn live(&self) -> bool {
        !self.stop.is_cancelled() && self.source.require_live().is_ok()
    }

    fn focus(&self) -> MutexGuard<'_, Focus> {
        self.focus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    input_limit: u32,
}

enum Command {
    Input {
        lease: u64,
        epoch: u64,
        bytes: Vec<u8>,
    },
    Resize {
        lease: u64,
        epoch: u64,
        size: TerminalSize,
    },
    Scroll {
        lease: u64,
        epoch: u64,
        delta: i16,
    },
    Detach,
}

enum Pending {
    Input(usize),
    Resize,
    Detach,
}

impl MobileTerminalWindow {
    pub(super) fn spawn(
        source: Arc<MobileTerminalSource>,
        connection: TerminalConnection,
        mut status: MobileTerminalStatus,
        offset: u64,
        slot: OwnedSemaphorePermit,
    ) -> Result<Arc<Self>> {
        let TerminalSize { rows, cols } = dimensions(status.rows, status.cols)?;
        if status.phase != Phase::Attached || status.writer_epoch == 0 {
            return Err(Error::Unknown);
        }
        let input_limit = connection.limits().max_block_bytes.min(16 * 1024);
        status.output_end = offset;
        let control = Arc::new(Control {
            source: source.clone(),
            stop: CancellationToken::new(),
            epoch: status.writer_epoch,
            focus: Mutex::new(Focus {
                writer: WriterGate::new(status.writer_epoch),
                lease: None,
                cancelled: CancellationToken::new(),
            }),
        });
        let parser = VtBuffer::new(rows, cols, offset);
        let (commands, inbox) = mpsc::channel(COMMAND_CAPACITY);
        let (publisher, frames) = watch::channel(Arc::new(MobileTerminalFrame {
            revision: 1,
            status: status.clone(),
            screen: Some(parser.project()),
            notice: None,
        }));
        source.runtime.spawn(
            Worker {
                control: control.clone(),
                connection,
                inbox,
                publisher,
                parser,
                status,
                revision: 1,
                pending: VecDeque::new(),
                notice: None,
                dirty: false,
                _slot: slot,
            }
            .run(),
        );
        Ok(Arc::new(Self {
            control,
            commands,
            frames,
            input_limit,
        }))
    }
}

#[uniffi::export]
impl MobileTerminalWindow {
    pub fn focus_writer(&self, epoch: u64) -> Option<u64> {
        let mut focus = self.control.focus();
        if !self.control.live() || epoch != self.control.epoch {
            return None;
        }
        focus.clear();
        let lease = focus.writer.focus(epoch)?;
        focus.lease = Some(lease);
        focus.cancelled = CancellationToken::new();
        Some(lease)
    }

    // The platform confirms that the complete receipt and exact epoch were displayed.
    pub fn acknowledge_display(&self, lease: u64, epoch: u64, request_id: String) -> bool {
        let frame = self.frames.borrow();
        if frame.status.phase != Phase::Attached
            || frame.status.request_id != request_id
            || !self.control.live()
        {
            return false;
        }
        self.control.focus().writer.displayed(lease, epoch)
    }

    pub fn blur_writer(&self, lease: u64) {
        let mut focus = self.control.focus();
        if focus.lease == Some(lease) {
            focus.clear();
        }
    }

    pub fn send_terminal_input(&self, lease: u64, epoch: u64, bytes: Vec<u8>) -> bool {
        if bytes.is_empty()
            || bytes.len() > self.input_limit as usize
            || self.control.allowed(lease, epoch).is_none()
        {
            return false;
        }
        self.commands
            .try_send(Command::Input {
                lease,
                epoch,
                bytes,
            })
            .is_ok()
    }

    pub fn resize_terminal(&self, lease: u64, epoch: u64, rows: u16, cols: u16) -> bool {
        let Ok(size) = dimensions(rows, cols) else {
            return false;
        };
        if self.control.allowed(lease, epoch).is_none() {
            return false;
        }
        self.commands
            .try_send(Command::Resize { lease, epoch, size })
            .is_ok()
    }

    pub fn scroll_terminal(&self, lease: u64, epoch: u64, delta: i16) -> bool {
        if self.control.allowed(lease, epoch).is_none() {
            return false;
        }
        self.commands
            .try_send(Command::Scroll {
                lease,
                epoch,
                delta,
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

    pub fn stop_terminal(&self) {
        self.control.stop.cancel();
        self.control.focus().clear();
    }

    pub fn can_read_screen(&self) -> bool {
        self.control.live() && self.frames.borrow().screen.is_some()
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
    }
}

struct Worker {
    control: Arc<Control>,
    connection: TerminalConnection,
    inbox: mpsc::Receiver<Command>,
    publisher: watch::Sender<Arc<MobileTerminalFrame>>,
    parser: VtBuffer,
    status: MobileTerminalStatus,
    revision: u64,
    pending: VecDeque<Pending>,
    notice: Option<String>,
    dirty: bool,
    _slot: OwnedSemaphorePermit,
}

impl Worker {
    async fn run(mut self) {
        if let Err(error) = self.drive().await {
            self.status.phase = Phase::Unknown;
            self.notice = Some(
                if error == Error::GrantRequired {
                    "Terminal stream denied. The final state is unknown."
                } else {
                    "Terminal stream ended. Refresh the original source to check the receipt."
                }
                .into(),
            );
        }
        self.control.stop.cancel();
        let mut focus = self.control.focus();
        focus.clear();
        focus.writer.retire();
        drop(focus);
        self.publish(false);
    }

    async fn drive(&mut self) -> Result<()> {
        let mut render = tokio::time::interval(FRAME_INTERVAL);
        let mut deferred = None;
        render.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let immediate = match &deferred {
                Some(Command::Input { bytes, .. }) => {
                    self.connection.can_send_immediate_input(bytes.len())
                }
                _ => false,
            };
            if (immediate || self.pending.is_empty())
                && let Some(command) = deferred.take()
            {
                self.dispatch(command, immediate).await?;
            }
            tokio::select! { biased;
                () = self.control.retired() => return Err(Error::Unknown),
                _ = render.tick(), if self.dirty => {
                    self.dirty = false;
                    self.publish(true);
                    render.reset();
                }
                cmd = self.inbox.recv(), if deferred.is_none() => {
                    deferred = Some(cmd.ok_or(Error::Unknown)?);
                }
                event = self.connection.next_event() => {
                    if self.update(event?)? { return Ok(()); }
                }
            }
        }
    }

    async fn dispatch(&mut self, command: Command, immediate: bool) -> Result<()> {
        if !self.control.live() {
            return Err(Error::Unknown);
        }
        let (focus, pending) = match &command {
            Command::Input {
                lease,
                epoch,
                bytes,
            } => (
                self.control.allowed(*lease, *epoch),
                Pending::Input(bytes.len()),
            ),
            Command::Resize { lease, epoch, size } => {
                if (size.rows, size.cols) == (self.status.rows, self.status.cols) {
                    return Ok(());
                }
                (self.control.allowed(*lease, *epoch), Pending::Resize)
            }
            Command::Scroll {
                lease,
                epoch,
                delta,
            } => {
                if self.control.allowed(*lease, *epoch).is_some() {
                    self.parser.scroll(*delta);
                    self.dirty = true;
                }
                return Ok(());
            }
            Command::Detach => (Some(CancellationToken::new()), Pending::Detach),
        };
        let Some(focus) = focus else {
            return Ok(());
        };
        tokio::select! { biased;
            () = self.control.retired() => return Err(Error::Unknown),
            // An interrupted WebSocket send cannot safely resume on this socket.
            () = focus.cancelled() => return Err(Error::Unknown),
            result = async {
                match command {
                    Command::Input { bytes, .. } if immediate => {
                        self.connection.send_immediate_input(&bytes).await
                    }
                    Command::Input { bytes, .. } => self.connection.send_input(&bytes).await,
                    Command::Resize { size, .. } => self.connection.begin_resize(size).await,
                    Command::Detach => self.connection.begin_detach().await,
                    _ => unreachable!("local scroll handled above"),
                }
            } => result?,
        }
        self.pending.push_back(pending);
        Ok(())
    }

    fn update(&mut self, event: TerminalEvent) -> Result<bool> {
        match event {
            TerminalEvent::Output(block) => {
                if !self.parser.push(block.offset, &block.bytes) {
                    return Err(Error::Unknown);
                }
                self.status.output_end = self.parser.offset;
            }
            TerminalEvent::OutputGap { from, to } => {
                if !self.parser.gap(from, to) {
                    return Err(Error::Unknown);
                }
                self.status.output_end = to;
                self.notice =
                    Some("Earlier output is no longer retained. The screen was reset.".into());
            }
            TerminalEvent::Resized(size) => {
                dimensions(size.rows, size.cols)?;
                if !matches!(self.pending.pop_front(), Some(Pending::Resize)) {
                    return Err(Error::Unknown);
                }
                self.parser.resize(size.rows, size.cols);
                self.status.rows = size.rows;
                self.status.cols = size.cols;
            }
            TerminalEvent::InputConsumed { offset, bytes } => {
                let Some(Pending::Input(sent)) = self.pending.pop_front() else {
                    return Err(Error::Unknown);
                };
                self.status.input_offset = offset;
                self.notice = (bytes < sent).then(|| {
                    "The host accepted part of the input. The remainder was discarded.".into()
                });
            }
            TerminalEvent::State(snapshot) | TerminalEvent::Detached(snapshot) => {
                let final_status = status(&self.status.node_id, &self.status.account, &snapshot);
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
                self.notice = Some("The host accepted no input. Nothing will be resent.".into());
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

    fn publish(&mut self, display: bool) {
        self.revision = self.revision.saturating_add(1);
        self.publisher.send_replace(Arc::new(MobileTerminalFrame {
            revision: self.revision,
            status: self.status.clone(),
            screen: display.then(|| self.parser.project()),
            notice: self.notice.clone(),
        }));
    }
}

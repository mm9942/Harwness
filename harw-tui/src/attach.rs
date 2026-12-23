//! Thin attach view over a [`harw_protocol::SessionPort`] (W00 W06, S09).
//!
//! The view works on any port (local UDS, node transport, in-process), so
//! it never learns which transport is behind it. It is a line-oriented
//! view, not the full-screen TUI: turn events are rendered through the
//! existing history cells ([`crate::history_cell`]), plain input lines are
//! submitted as turns, and slash commands steer the session.
//!
//! Commands: `/approve [ID]`, `/once [ID]`, `/reject [ID]`,
//! `/answer ID JSON`, `/interrupt`, `/continue`, `/attachments`, `/help`, `/detach`
//! (also `/quit`, `/q`, EOF).
//!
//! A chat line that mentions files as `@path` uploads them first and is
//! submitted once with them. Input that ends meanwhile waits for that.
//!
//! Live token deltas are not rendered; a finished item is printed when the
//! host reports it (replay and live therefore look the same). A wait for a
//! provider rate limit is one line, however often the host repeats it.

use std::collections::VecDeque;
use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachAck, AttachParams, CreateParams, DEFAULT_TAIL_ITEMS, HelloParams,
    InterruptParams, RespondResult, SESSION_WIRE_MINOR, SubmitImage, SubmitParams, SubmitResult,
};
use harw_protocol::{
    ApprovalKind, ApprovalRequest, ContentPart, Cursor, FrameEnvelope, FrameSource, PortError,
    SessionEvent, SessionFrame, SessionPort, StreamProfile, ToolCallResult, TurnEvent, TurnItem,
};
use harw_session_client::{ApprovalRequestIdentity, AttachmentGrants, PendingApprovalsV1};
use harw_tool_plan::ask_user::{self, AskUserArgs};
use harw_types::{ApprovalId, ItemId, ReviewDecision, SessionId};
use ratatui::text::Line;
use tokio::sync::mpsc;

use crate::app::hosted::attachments::{
    AttachmentCommand, Outcome, ShownAttachments, StepResult, Transfer, TransferNote, list_lines,
    missing_text, resolve_mentions, save_target, usage_text,
};
#[cfg(all(unix, feature = "onion-operator-command"))]
use crate::app::pinned_command::{CommandSourceFactory, LineCursor, Workspace};
use crate::history_cell::{
    AssistantHistoryCell, HistoryCell, ReasoningHistoryCell, UserHistoryCell,
};
use crate::hosted::{ConnectionRenewal, HostedConnection, chat_features};
use crate::i18n::{current_language, tr, tr_args};
use crate::style::Theme;

/// Render width when the terminal size is unknown.
const RENDER_WIDTH: u16 = 100;
/// Bound on consecutive re-attaches (resync/lagged) without any new frame.
const MAX_REATTACH: u32 = 8;
/// Bound on attaching to the successor of a renewed connection. The old
/// connection waits meanwhile.
const RENEWAL_ATTACH_TIMEOUT: Duration = Duration::from_secs(12);
/// A rate-limit wait gets a new line only when it ends later than the printed
/// one by more than this. The host repeats a running wait every few seconds.
const RETRY_NOTICE_SLACK: Duration = Duration::from_secs(5);
/// Bound on asking the host which attachments it takes.
const HELLO_TIMEOUT: Duration = Duration::from_secs(12);
/// Percent between two progress lines of one upload.
const PROGRESS_STEP: u8 = 25;
const APPROVAL_CONFLICT: &str =
    "! conflicting request with the same ID. Reopen this chat to review it.";
const ROSTER_LOADING: &str = "! wait for this chat to finish loading its pending requests";

/// Failures of the attach view.
#[derive(Debug)]
#[non_exhaustive]
pub enum AttachError {
    /// Skeleton stub: not implemented yet.
    NotImplemented(&'static str),
    /// The session port failed.
    Port(String),
    /// The connection ended before a call or stream could be completed.
    Transport(String),
    /// The caller's authority was revoked.
    Revoked,
    /// No session matches the given id or prefix.
    NoMatch(String),
    /// More than one session matches; the list is in the message.
    Ambiguous(String),
    /// The host is shutting down.
    HostDraining {
        /// Suggested reconnect delay.
        retry_after_ms: u64,
    },
    /// The frame stream ended without a detach.
    StreamEnded,
    /// Writing to the output failed.
    Output(String),
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotImplemented(what) => write!(f, "not implemented: {what}"),
            Self::Port(detail) | Self::Transport(detail) => write!(f, "session port: {detail}"),
            Self::Revoked => f.write_str("session access revoked"),
            Self::NoMatch(id) => write!(f, "no session matches `{id}`"),
            Self::Ambiguous(list) => write!(f, "several sessions match; choose one: {list}"),
            Self::HostDraining { retry_after_ms } => {
                write!(f, "host is draining; retry after {retry_after_ms} ms")
            }
            Self::StreamEnded => f.write_str("session stream ended"),
            Self::Output(detail) => write!(f, "output: {detail}"),
        }
    }
}

impl std::error::Error for AttachError {}

impl From<PortError> for AttachError {
    fn from(error: PortError) -> Self {
        match error {
            PortError::Revoked => Self::Revoked,
            error @ PortError::Transport(_) => Self::Transport(error.to_string()),
            other => Self::Port(other.to_string()),
        }
    }
}

impl From<std::io::Error> for AttachError {
    fn from(error: std::io::Error) -> Self {
        Self::Output(error.to_string())
    }
}

/// Resolve a session id or unique prefix against the host's session list.
///
/// An exact id always wins over prefix matches.
///
/// # Errors
/// [`AttachError::NoMatch`] / [`AttachError::Ambiguous`] or the port error.
pub async fn resolve_session(
    port: &dyn SessionPort,
    query: &str,
) -> Result<SessionId, AttachError> {
    let sessions = port.list().await?;
    let mut matches: Vec<&SessionId> = Vec::new();
    for summary in &sessions {
        if summary.session_id.as_str() == query {
            return Ok(summary.session_id.clone());
        }
        if summary.session_id.as_str().starts_with(query) {
            matches.push(&summary.session_id);
        }
    }
    match matches.as_slice() {
        [] => Err(AttachError::NoMatch(query.to_owned())),
        [one] => Ok((*one).clone()),
        many => Err(AttachError::Ambiguous(
            many.iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

/// Attach to `session` (or pick one when `None`) and run the interactive
/// view on stdin/stdout until detach.
///
/// With `None`: exactly one hosted session is attached; none creates a new
/// one; several are listed and refused ([`AttachError::Ambiguous`]).
///
/// # Errors
/// See [`AttachError`].
pub async fn run_attach(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
) -> Result<(), AttachError> {
    run_stdio(
        port,
        session,
        None,
        #[cfg(feature = "onion-dod")]
        None,
        #[cfg(all(unix, feature = "onion-operator-command"))]
        None,
    )
    .await
}

/// Mounts `/dod` on an interactive attachment to its already-selected source.
#[cfg(feature = "onion-dod")]
pub async fn run_attach_with_dod(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
    dod: Arc<dyn crate::hosted_dod::HostedDodConnector>,
) -> Result<(), AttachError> {
    run_stdio(
        port,
        session,
        None,
        Some(dod),
        #[cfg(all(unix, feature = "onion-operator-command"))]
        None,
    )
    .await
}

/// The authenticated successor and its signed locator generation.
pub type AttachReconnectFuture =
    Pin<Box<dyn Future<Output = Result<Option<(Arc<dyn SessionPort>, u64)>, AttachError>> + Send>>;

/// A freshly authenticated connection and its signed locator generation.
pub struct AttachSuccessor {
    pub connection: HostedConnection,
    pub generation: u64,
}

/// The successor of one attachment, or `None` when there is no newer one.
pub type AttachSuccessorFuture =
    Pin<Box<dyn Future<Output = Result<Option<AttachSuccessor>, AttachError>> + Send>>;

/// One desktop attachment and its exact successor selector.
pub struct AttachReconnect {
    generation: u64,
    /// `Some(previous)`: signed successor after a loss. `None`: fresh
    /// handshake for a due renewal.
    connect: Box<dyn Fn(Option<u64>) -> AttachSuccessorFuture + Send + Sync>,
    renewal: Option<Arc<dyn ConnectionRenewal>>,
    dial: Option<AttachSuccessorFuture>,
}

impl AttachReconnect {
    /// Resume only after a loss and only on a newer signed generation.
    pub fn new(
        generation: u64,
        connect: impl Fn(u64) -> AttachReconnectFuture + Send + Sync + 'static,
    ) -> Self {
        Self::renewable(generation, None, move |previous| {
            let next = previous.map(&connect);
            Box::pin(async move {
                let Some(next) = next else {
                    return Ok(None);
                };
                Ok(next.await?.map(|(port, generation)| AttachSuccessor {
                    connection: HostedConnection {
                        port,
                        renewal: None,
                    },
                    generation,
                }))
            })
        })
    }

    /// Also replace the connection in time when its `renewal` is due.
    pub fn renewable(
        generation: u64,
        renewal: Option<Arc<dyn ConnectionRenewal>>,
        connect: impl Fn(Option<u64>) -> AttachSuccessorFuture + Send + Sync + 'static,
    ) -> Self {
        Self {
            generation,
            connect: Box::new(connect),
            renewal,
            dial: None,
        }
    }
}

/// Run a managed attachment whose verified successor can resume the same view.
#[cfg(feature = "onion-dod")]
pub async fn run_attach_with_managed_route(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
    dod: Option<Arc<dyn crate::hosted_dod::HostedDodConnector>>,
    reconnect: AttachReconnect,
) -> Result<(), AttachError> {
    run_stdio(
        port,
        session,
        Some(reconnect),
        dod,
        #[cfg(all(unix, feature = "onion-operator-command"))]
        None,
    )
    .await
}

/// Runs the hosted chat view with a separate, explicitly selected command client.
///
/// # Errors
/// See [`AttachError`].
#[cfg(all(unix, feature = "onion-operator-command"))]
pub async fn run_attach_with_commands(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
    factory: Arc<dyn CommandSourceFactory>,
) -> Result<(), AttachError> {
    let workspace = Workspace::new(factory, tokio::runtime::Handle::current(), None);
    run_stdio(
        port,
        session,
        None,
        #[cfg(feature = "onion-dod")]
        None,
        Some(workspace),
    )
    .await
}

/// Runs line attach with independently admitted controls and the exact signed
/// reconnect selector. Supply DoD only for an authorized interactive view.
///
/// # Errors
/// See [`AttachError`].
pub async fn run_attach_with_sources(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
    reconnect: Option<AttachReconnect>,
    #[cfg(feature = "onion-dod")] dod: Option<Arc<dyn crate::hosted_dod::HostedDodConnector>>,
    #[cfg(all(unix, feature = "onion-operator-command"))] commands: Option<
        Arc<dyn CommandSourceFactory>,
    >,
) -> Result<(), AttachError> {
    run_stdio(
        port,
        session,
        reconnect,
        #[cfg(feature = "onion-dod")]
        dod,
        #[cfg(all(unix, feature = "onion-operator-command"))]
        commands.map(|factory| Workspace::new(factory, tokio::runtime::Handle::current(), None)),
    )
    .await
}

async fn run_stdio(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
    reconnect: Option<AttachReconnect>,
    #[cfg(feature = "onion-dod")] dod: Option<Arc<dyn crate::hosted_dod::HostedDodConnector>>,
    #[cfg(all(unix, feature = "onion-operator-command"))] commands: Option<Workspace>,
) -> Result<(), AttachError> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (advance, reader) = std::sync::mpsc::channel();
    let _ = advance.send(());
    // The alternate-screen DoD view takes input ownership between line reads.
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        while reader.recv().is_ok() {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx
                        .send(line.trim_end_matches(['\r', '\n']).to_owned())
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    let mut out = std::io::stdout();
    attach_loop_inner(
        port,
        session,
        AttachInput {
            lines: rx,
            advance: Some(advance),
            reconnect,
            #[cfg(feature = "onion-dod")]
            dod,
        },
        &mut out,
        #[cfg(all(unix, feature = "onion-operator-command"))]
        commands,
    )
    .await
}

fn render_cell(cell: &dyn HistoryCell, out: &mut dyn Write) -> Result<(), AttachError> {
    for line in cell.display_lines(RENDER_WIDTH, Theme::Dark) {
        writeln!(out, "{}", plain(&line))?;
    }
    Ok(())
}

fn plain(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn text_of(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            ContentPart::Text { text } => text.clone(),
            ContentPart::ImageUrl { .. } | ContentPart::Media { .. } => "[image]".to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What was printed already and must not be printed again.
#[derive(Default)]
struct RecentNotices {
    // Keep one attach tail of printed notice IDs across lag recovery and managed
    // reconnect. A live item and its durable replay can have different cursors.
    shown: VecDeque<(SessionId, ItemId)>,
    /// When the rate-limit wait that was printed last ends.
    retry_due: Option<Instant>,
}

impl RecentNotices {
    fn new() -> Self {
        Self::default()
    }

    /// The line for a rate-limit wait that ends in `wait`; `None` when the
    /// printed one still holds.
    fn retry_line(&mut self, wait: Duration) -> Option<String> {
        let due = Instant::now().checked_add(wait)?;
        if self
            .retry_due
            .is_some_and(|shown| due.saturating_duration_since(shown) <= RETRY_NOTICE_SLACK)
        {
            return None;
        }
        self.retry_due = Some(due);
        let seconds = wait
            .as_secs()
            .saturating_add(u64::from(wait.subsec_nanos() > 0));
        let line = tr_args(
            "chrome.provider_retry",
            "{spinner} Rate limited · Retry in {seconds}s · ",
            &[("spinner", "--"), ("seconds", &seconds.to_string())],
        );
        Some(line.trim_end_matches(" · ").to_owned())
    }
}

fn render_turn(
    event: &TurnEvent,
    recipient: &SessionId,
    origin: Option<&str>,
    notices: &mut RecentNotices,
    out: &mut dyn Write,
) -> Result<(), AttachError> {
    let tag = origin.map(|role| format!("[{role}] ")).unwrap_or_default();
    match event {
        TurnEvent::ItemAdded { turn_id, item } => match item {
            TurnItem::UserMessage(m) => render_cell(
                &UserHistoryCell {
                    text: text_of(&m.content),
                },
                out,
            )?,
            TurnItem::AssistantMessage(m) => {
                render_cell(
                    &AssistantHistoryCell {
                        source: text_of(&m.content),
                    },
                    out,
                )?;
            }
            TurnItem::Reasoning(r) => {
                let mut cell = ReasoningHistoryCell::new(r.summary_text.join(" "));
                if let Some(role) = origin {
                    cell = cell.with_origin(role);
                }
                render_cell(&cell, out)?;
            }
            TurnItem::ToolCall(call) => {
                writeln!(
                    out,
                    "{tag}* tool {}",
                    crate::sanitize::sanitize_inline(&call.tool_name)
                )?;
            }
            TurnItem::ToolResult(result) => {
                let status = match &result.result {
                    ToolCallResult::Success { .. } => "ok".to_owned(),
                    ToolCallResult::Error { message } => {
                        format!("error: {}", crate::sanitize::sanitize_inline(message))
                    }
                };
                writeln!(out, "{tag}  -> {status} ({} ms)", result.duration_ms)?;
            }
            TurnItem::BackgroundResult(item) => {
                if &item.turn == turn_id && item.result.valid_for(recipient) {
                    let key = (recipient.clone(), item.result.id().clone());
                    if notices.shown.contains(&key) {
                        return Ok(());
                    }
                    let text = crate::sanitize::sanitize_display(item.result.body());
                    writeln!(out, "{tag}{}", text)?;
                    if notices.shown.len() >= DEFAULT_TAIL_ITEMS as usize {
                        notices.shown.pop_front();
                    }
                    notices.shown.push_back(key);
                }
            }
            TurnItem::Error(e) => {
                writeln!(
                    out,
                    "{tag}! {}",
                    crate::sanitize::sanitize_inline(&e.message)
                )?;
            }
        },
        TurnEvent::TurnFailed { reason, .. } => {
            writeln!(
                out,
                "{tag}! turn failed: {}",
                crate::sanitize::sanitize_inline(reason)
            )?;
        }
        TurnEvent::TurnAborted { .. } => writeln!(out, "{tag}! turn interrupted")?,
        _ => {}
    }
    Ok(())
}

fn render_approval(request: &ApprovalRequest, out: &mut dyn Write) -> Result<(), AttachError> {
    if let Some(arguments) = request.kind.question_arguments() {
        return render_question(request, arguments, out);
    }
    let what = match &request.kind {
        ApprovalKind::Exec { command, cwd, .. } => format!("exec `{}` in {cwd}", command.join(" ")),
        ApprovalKind::Patch { changes, .. } => format!("patch of {} file(s)", changes.len()),
        ApprovalKind::DynamicTool { tool_name, .. } => format!("tool {tool_name}"),
    };
    let id = request.id.as_str();
    writeln!(
        out,
        "? approval {id} ({:?}) requires a decision: {}\n  {}",
        request.risk,
        crate::sanitize::sanitize_inline(&what),
        crate::sanitize::sanitize_inline(&request.summary)
    )?;
    for choice in &request.decisions {
        let name = match choice {
            ReviewDecision::Approved => "approve",
            ReviewDecision::ApprovedOnce => "once",
            ReviewDecision::Rejected => "reject",
        };
        writeln!(out, "  /{name} {id}")?;
    }
    Ok(())
}

fn render_question(
    request: &ApprovalRequest,
    arguments: &serde_json::Value,
    out: &mut dyn Write,
) -> Result<(), AttachError> {
    let id = request.id.as_str();
    writeln!(out, "? question {id}")?;
    let Some(args) = serde_json::from_value::<AskUserArgs>(arguments.clone())
        .ok()
        .filter(|args| ask_user::validate(args).is_ok())
    else {
        writeln!(out, "  Question unavailable.")?;
        if request.decisions.contains(&ReviewDecision::Rejected) {
            writeln!(out, "  /reject {id} to skip")?;
        }
        return Ok(());
    };
    for question in &args.questions {
        let selection = if question.multi_select {
            "choose one or more"
        } else {
            "choose one"
        };
        writeln!(
            out,
            "  {} ({selection})",
            crate::sanitize::sanitize_inline(&question.question)
        )?;
        for option in &question.options {
            let label = crate::sanitize::sanitize_inline(&option.label);
            if let Some(description) = &option.description {
                writeln!(
                    out,
                    "    {label} — {}",
                    crate::sanitize::sanitize_inline(description)
                )?;
            } else {
                writeln!(out, "    {label}")?;
            }
        }
    }
    let answers: Vec<_> = args
        .questions
        .iter()
        .map(|question| serde_json::json!({ "question": question.question, "selected": [] }))
        .collect();
    let template = serde_json::json!({ "answers": answers });
    if request.decisions.contains(&ReviewDecision::Approved) {
        writeln!(
            out,
            "  Fill in each selected list with exact labels, or add an other string for free text."
        )?;
        writeln!(out, "  /answer {id} {template}")?;
    }
    if request.decisions.contains(&ReviewDecision::Rejected) {
        writeln!(out, "  /reject {id} to skip")?;
    }
    Ok(())
}

/// Outcome of handling one frame.
enum Flow {
    Continue,
    /// Re-attach from this cursor (resync / lagged).
    Reattach(Cursor),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalRoster {
    Loading,
    Ready,
    Incomplete,
}

struct View<'a> {
    port: Arc<dyn SessionPort>,
    session: SessionId,
    head: Cursor,
    replay_cursor: Cursor,
    host_epoch: u64,
    can_steer: bool,
    can_approve: bool,
    roster: ApprovalRoster,
    pending: PendingApprovalsV1,
    notices: RecentNotices,
    keys: harw_session_client::IdempotencyKeys,
    #[cfg(all(unix, feature = "onion-operator-command"))]
    commands: Option<Workspace>,
    #[cfg(all(unix, feature = "onion-operator-command"))]
    command_cursor: LineCursor,
    out: &'a mut dyn Write,
}

impl View<'_> {
    fn on_frame(&mut self, env: &FrameEnvelope) -> Result<Flow, AttachError> {
        if env.session_id != self.session {
            return Ok(Flow::Continue);
        }
        let incomplete = matches!(&env.frame,
            SessionFrame::Session(SessionEvent::SessionError { session_id, message, retryable: true })
            if session_id == &self.session && message == harw_protocol::approvals::APPROVAL_REPLAY_INCOMPLETE_NOTICE
        );
        let approval_control = incomplete
            || matches!(
                env.frame,
                SessionFrame::ApprovalRequested(_) | SessionFrame::ApprovalResolved { .. }
            );
        if (approval_control || matches!(env.frame, SessionFrame::Presence { .. }))
            && env.cursor.generation != self.head.generation
        {
            return Ok(Flow::Continue);
        }
        if incomplete {
            self.roster = ApprovalRoster::Incomplete;
        }
        if !approval_control && env.cursor.is_durably_ahead_of(&self.head) {
            self.head = env.cursor;
        }
        match &env.frame {
            SessionFrame::Turn(event) => {
                if matches!(
                    event,
                    TurnEvent::TurnStarted { .. }
                        | TurnEvent::TurnCompleted { .. }
                        | TurnEvent::TurnFailed { .. }
                        | TurnEvent::TurnAborted { .. }
                ) {
                    self.notices.retry_due = None;
                }
                render_turn(event, &self.session, None, &mut self.notices, self.out)?;
            }
            SessionFrame::Child {
                agent, role, event, ..
            } => {
                render_turn(
                    event,
                    agent,
                    Some(role.as_str()),
                    &mut self.notices,
                    self.out,
                )?;
            }
            SessionFrame::Session(SessionEvent::SessionError { message, .. }) => {
                writeln!(
                    self.out,
                    "! session error: {}",
                    crate::sanitize::sanitize_inline(message)
                )?;
            }
            SessionFrame::Session(SessionEvent::SessionClosed { reason, .. }) => {
                writeln!(
                    self.out,
                    "session closed{}",
                    reason
                        .as_deref()
                        .map(|r| format!(": {r}"))
                        .unwrap_or_default()
                )?;
            }
            SessionFrame::ApprovalRequested(request) => {
                let now = jiff::Timestamp::now();
                if self.pending.observe(request.clone(), now) {
                    render_approval(request, self.out)?;
                } else if self.pending.is_conflicting(&request.id) {
                    // The entry stays without an answer until a resolution or
                    // a new authenticated attachment replaces this view.
                    writeln!(self.out, "{APPROVAL_CONFLICT}")?;
                } else if request.is_expired(now) && self.pending.get(&request.id).is_none() {
                    writeln!(self.out, "-- approval {} expired", request.id.as_str())?;
                }
            }
            SessionFrame::ApprovalResolved {
                request_id,
                decision,
                by,
            } => {
                self.pending.resolve(request_id);
                writeln!(
                    self.out,
                    "approval {} resolved ({decision:?}) by {by}",
                    request_id.as_str()
                )?;
            }
            SessionFrame::Snapshot { assistant_text, .. } => {
                render_cell(
                    &AssistantHistoryCell {
                        source: assistant_text.clone(),
                    },
                    self.out,
                )?;
            }
            SessionFrame::Resync { reason, head } => {
                writeln!(self.out, "-- resync ({reason}); reloading view")?;
                return Ok(Flow::Reattach(*head));
            }
            SessionFrame::Lagged { resume_from } => {
                writeln!(self.out, "-- fell behind; resuming")?;
                return Ok(Flow::Reattach(*resume_from));
            }
            SessionFrame::HostDraining { retry_after_ms } => {
                return Err(AttachError::HostDraining {
                    retry_after_ms: *retry_after_ms,
                });
            }
            SessionFrame::Revoked => return Err(AttachError::Revoked),
            SessionFrame::Presence { attached } => {
                if self.roster == ApprovalRoster::Loading {
                    self.roster = ApprovalRoster::Ready;
                }
                writeln!(
                    self.out,
                    "-- presence: {}",
                    attached
                        .iter()
                        .map(|e| e.label.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
            }
            SessionFrame::RateLimit {
                retry_after_ms: Some(ms),
            } => {
                if let Some(line) = self.notices.retry_line(Duration::from_millis(*ms)) {
                    writeln!(self.out, "{line}")?;
                }
            }
            SessionFrame::RateLimit {
                retry_after_ms: None,
            } => self.notices.retry_due = None,
            _ => {}
        }
        if !approval_control {
            self.replay_cursor = self.replay_cursor.max(env.cursor);
        }
        Ok(Flow::Continue)
    }

    fn next_msg_id(&mut self) -> String {
        self.keys.next_key()
    }

    /// Handle one input line. `Ok(true)` means detach.
    async fn on_input(&mut self, line: &str) -> Result<bool, AttachError> {
        let line = line.trim();
        if line.is_empty() {
            return Ok(false);
        }
        #[cfg(all(unix, feature = "onion-operator-command"))]
        if Workspace::is_command(line)
            && let Some(commands) = &mut self.commands
        {
            let share = commands.input(line);
            commands.write_line_panel(line, self.out)?;
            commands.write_line_updates(&mut self.command_cursor, self.out)?;
            if let Some(text) = share {
                writeln!(
                    self.out,
                    "Review the draft and submit it as a chat line when ready.
{}",
                    text.replace('\n', " "),
                )?;
            }
            self.out.flush()?;
            return Ok(false);
        }
        if let Some(command) = line.strip_prefix('/') {
            let command = command.trim_start();
            let (name, args) = command
                .split_once(char::is_whitespace)
                .unwrap_or((command, ""));
            let arg = args.split_whitespace().next();
            return match name {
                "detach" | "quit" | "q" => Ok(true),
                "help" => {
                    writeln!(
                        self.out,
                        "/approve [ID]  /once [ID]  /reject [ID]  /answer ID JSON  /interrupt  /continue  /detach"
                    )?;
                    writeln!(
                        self.out,
                        "/continue resumes an interrupted chat. Plain text sends a new message."
                    )?;
                    writeln!(self.out, "{}", usage_text(current_language()))?;
                    #[cfg(all(unix, feature = "onion-operator-command"))]
                    if self.commands.is_some() {
                        writeln!(
                            self.out,
                            "/command lists the available operator command actions"
                        )?;
                    }
                    Ok(false)
                }
                "continue" => {
                    if arg.is_some() {
                        writeln!(self.out, "! usage: /continue")?;
                    } else if !self.can_steer {
                        writeln!(
                            self.out,
                            "! resuming this chat requires steering permission"
                        )?;
                    } else {
                        let result = self.port.resume(self.session.clone()).await;
                        if result.is_ok() {
                            writeln!(
                                self.out,
                                "-- resume acknowledged. No message or approval decision was sent."
                            )?;
                        }
                        self.report(result)?;
                    }
                    Ok(false)
                }
                "interrupt" => {
                    if !self.can_steer {
                        writeln!(self.out, "! not allowed (observe-only)")?;
                        return Ok(false);
                    }
                    let result = self
                        .port
                        .interrupt(InterruptParams {
                            session_id: self.session.clone(),
                            turn_id: None,
                        })
                        .await;
                    self.report(result)?;
                    Ok(false)
                }
                "approve" | "once" | "reject" if args.split_whitespace().nth(1).is_some() => {
                    writeln!(self.out, "! usage: /{name} [ID]")?;
                    Ok(false)
                }
                "approve" => self
                    .decide(arg, ReviewDecision::Approved)
                    .await
                    .map(|()| false),
                "once" => self
                    .decide(arg, ReviewDecision::ApprovedOnce)
                    .await
                    .map(|()| false),
                "answer" => self.answer(args.trim()).await.map(|()| false),
                "reject" => self
                    .decide(arg, ReviewDecision::Rejected)
                    .await
                    .map(|()| false),
                other => {
                    writeln!(self.out, "! unknown command /{other} (try /help)")?;
                    Ok(false)
                }
            };
        }
        self.submit(line).await?;
        Ok(false)
    }

    async fn submit(&mut self, line: &str) -> Result<(), AttachError> {
        self.submit_with(line, Vec::new(), Vec::new())
            .await
            .map(|_| ())
    }

    /// Submits `line` once with uploaded attachments. `Ok(false)` means that
    /// the host did not take it.
    async fn submit_with(
        &mut self,
        line: &str,
        images: Vec<SubmitImage>,
        files: Vec<String>,
    ) -> Result<bool, AttachError> {
        if !self.can_steer {
            writeln!(self.out, "! not allowed: this attachment is observe-only")?;
            return Ok(false);
        }
        let params = SubmitParams {
            files,
            session_id: self.session.clone(),
            text: line.to_owned(),
            expect_head: self.head,
            client_msg_id: self.next_msg_id(),
            force: false,
            images,
            rewind_before: None,
        };
        let taken = match self.port.submit(params).await {
            Ok(SubmitResult::Accepted { position }) => {
                if position > 0 {
                    writeln!(self.out, "-- queued at position {position}")?;
                }
                true
            }
            Ok(SubmitResult::Stale { head }) => {
                self.head = head;
                writeln!(
                    self.out,
                    "! session moved on; review the new output and send again"
                )?;
                false
            }
            Ok(SubmitResult::QueueFull) => {
                writeln!(self.out, "! queue full; try again later")?;
                false
            }
            Ok(SubmitResult::Denied { reason }) => {
                writeln!(self.out, "! denied: {reason}")?;
                false
            }
            Err(error) => return Err(error.into()),
        };
        Ok(taken)
    }

    async fn decide(
        &mut self,
        arg: Option<&str>,
        decision: ReviewDecision,
    ) -> Result<(), AttachError> {
        if !self.can_approve {
            writeln!(self.out, "! not allowed: no approval capability")?;
            return Ok(());
        }
        let exact = arg.and_then(|text| self.pending.get(&ApprovalId::from_str(text)));
        let request = if exact.is_some() {
            exact
        } else {
            let mut matches = self
                .pending
                .live(jiff::Timestamp::now())
                .filter(|request| arg.is_none_or(|text| request.id.as_str().starts_with(text)));
            let first = matches.next();
            if matches.next().is_some() {
                writeln!(
                    self.out,
                    "! multiple pending requests match. Use the full request ID."
                )?;
                return Ok(());
            }
            first
        };
        let Some(request) = request else {
            return self.no_match("! no matching pending approval");
        };
        let id = request.id.clone();
        if request.kind.question_arguments().is_some() && decision != ReviewDecision::Rejected {
            writeln!(
                self.out,
                "! this question needs /answer {} JSON or /reject {} to skip",
                id.as_str(),
                id.as_str()
            )?;
            return Ok(());
        }
        self.send_decision(id, decision, None).await
    }

    async fn answer(&mut self, args: &str) -> Result<(), AttachError> {
        if !self.can_approve {
            writeln!(self.out, "! not allowed: no approval capability")?;
            return Ok(());
        }
        let Some((id, reply)) = args.split_once(char::is_whitespace) else {
            writeln!(self.out, "! usage: /answer ID JSON")?;
            return Ok(());
        };
        let Some(request) = self.pending.get(&ApprovalId::from_str(id)) else {
            return self.no_match("! no matching pending question; use its full request ID");
        };
        let Some(arguments) = request.kind.question_arguments() else {
            writeln!(
                self.out,
                "! this request is an approval; use /approve, /once, or /reject"
            )?;
            return Ok(());
        };
        let reply = reply.trim_start();
        if let Err(error) = ask_user::parse_hosted_answer(arguments, reply) {
            writeln!(self.out, "! {}", crate::sanitize::sanitize_inline(&error))?;
            return Ok(());
        }
        self.send_decision(
            request.id.clone(),
            ReviewDecision::Approved,
            Some(reply.to_owned()),
        )
        .await
    }

    /// While the list is loading, for example after a renewal, a missing
    /// request is not lost: the host has yet to replay it.
    fn no_match(&mut self, message: &str) -> Result<(), AttachError> {
        writeln!(self.out, "{message}")?;
        if self.roster == ApprovalRoster::Loading {
            writeln!(self.out, "{ROSTER_LOADING}")?;
        }
        Ok(())
    }

    async fn send_decision(
        &mut self,
        id: ApprovalId,
        decision: ReviewDecision,
        reason: Option<String>,
    ) -> Result<(), AttachError> {
        match self.roster {
            ApprovalRoster::Loading => {
                writeln!(self.out, "{ROSTER_LOADING}")?;
                return Ok(());
            }
            ApprovalRoster::Incomplete => {
                writeln!(
                    self.out,
                    "! request list incomplete. Reopen this chat before answering."
                )?;
                return Ok(());
            }
            ApprovalRoster::Ready => {}
        }
        let Some(row) = self.pending.get(&id) else {
            writeln!(self.out, "! no matching pending approval")?;
            return Ok(());
        };
        if self.pending.is_conflicting(&id) {
            writeln!(self.out, "{APPROVAL_CONFLICT}")?;
            return Ok(());
        }
        let now = jiff::Timestamp::now();
        if row.is_expired(now) {
            self.pending.discard(&id);
            writeln!(self.out, "-- approval expired")?;
            return Ok(());
        }
        let reserved = ApprovalRequestIdentity::from_request(row).and_then(|identity| {
            let attempt = self
                .pending
                .begin_response(&id, decision, reason.is_some(), now)?;
            Some((identity, attempt))
        });
        let Some((identity, attempt)) = reserved else {
            writeln!(self.out, "! that decision is unavailable for this request")?;
            return Ok(());
        };
        match self
            .port
            .respond(ApprovalRespondParams {
                request_id: id.clone(),
                decision,
                reason,
            })
            .await
        {
            Ok(RespondResult::Resolved) => {
                self.pending.resolve_confirmed(identity);
            }
            Ok(RespondResult::AlreadyResolved { by }) => {
                self.pending.resolve_confirmed(identity);
                writeln!(self.out, "-- already resolved by {by}")?;
            }
            Ok(RespondResult::Expired) => {
                self.pending.resolve_confirmed(identity);
                writeln!(self.out, "-- approval expired")?;
            }
            Ok(RespondResult::Denied { reason }) | Err(PortError::Denied(reason)) => {
                self.pending.release_attempt(&id, &attempt);
                writeln!(
                    self.out,
                    "! denied: {}",
                    crate::sanitize::sanitize_inline(&reason)
                )?;
            }
            Err(PortError::NotFound) => {
                self.pending.discard(&id);
                writeln!(self.out, "-- this approval is no longer available")?;
            }
            Err(PortError::Busy(_)) => {
                self.pending.release_attempt(&id, &attempt);
                writeln!(
                    self.out,
                    "! decision busy. Check this request before trying again."
                )?;
            }
            // The outcome is uncertain. The attempt stays reserved until the
            // roster of a new attachment settles it; it is never sent again.
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    fn report(&mut self, result: Result<(), PortError>) -> Result<(), AttachError> {
        match result {
            Ok(()) => Ok(()),
            Err(PortError::Denied(reason)) => {
                writeln!(self.out, "! denied: {reason}")?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
}

/// Transport- and terminal-independent core of [`run_attach`]: input lines
/// arrive on `input`, output goes to `out`.
///
/// # Errors
/// See [`AttachError`].
pub async fn attach_loop(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
    input: mpsc::UnboundedReceiver<String>,
    out: &mut dyn Write,
) -> Result<(), AttachError> {
    attach_loop_inner(
        port,
        session,
        AttachInput {
            lines: input,
            advance: None,
            reconnect: None,
            #[cfg(feature = "onion-dod")]
            dod: None,
        },
        out,
        #[cfg(all(unix, feature = "onion-operator-command"))]
        None,
    )
    .await
}

struct AttachInput {
    lines: mpsc::UnboundedReceiver<String>,
    advance: Option<std::sync::mpsc::Sender<()>>,
    reconnect: Option<AttachReconnect>,
    #[cfg(feature = "onion-dod")]
    dod: Option<Arc<dyn crate::hosted_dod::HostedDodConnector>>,
}

async fn attach_loop_inner(
    port: Arc<dyn SessionPort>,
    session: Option<SessionId>,
    mut input: AttachInput,
    out: &mut dyn Write,
    #[cfg(all(unix, feature = "onion-operator-command"))] commands: Option<Workspace>,
) -> Result<(), AttachError> {
    let session_id = match session {
        Some(id) => id,
        None => pick_session(port.as_ref(), out).await?,
    };
    let (ack, frames) = port
        .attach(AttachParams {
            session_id: session_id.clone(),
            from: None,
            profile: StreamProfile::Full,
            tail_items: DEFAULT_TAIL_ITEMS,
        })
        .await?;
    writeln!(
        out,
        "attached to {} ({}); /help for commands",
        session_id.as_str(),
        ack.session.title.as_deref().unwrap_or("untitled")
    )?;
    if ack.session.state == harw_protocol::HostedState::Interrupted && ack.granted.steer {
        writeln!(
            out,
            "-- Interrupted chat. Enter /continue, then submit a new message."
        )?;
    }
    #[cfg(feature = "onion-dod")]
    if input.dod.is_some() {
        writeln!(out, "/dod opens the security view for this pinned worker")?;
    }
    let mut view = View {
        port,
        session: session_id.clone(),
        head: ack.head,
        replay_cursor: ack.replay_from,
        host_epoch: ack.host_epoch,
        can_steer: ack.granted.steer,
        can_approve: ack.granted.approve,
        roster: ApprovalRoster::Loading,
        pending: PendingApprovalsV1::default(),
        notices: RecentNotices::new(),
        keys: harw_session_client::IdempotencyKeys::new("attach"),
        #[cfg(all(unix, feature = "onion-operator-command"))]
        commands,
        #[cfg(all(unix, feature = "onion-operator-command"))]
        command_cursor: LineCursor::default(),
        out,
    };
    let result = pump(&mut view, frames, &mut input).await;
    // Best effort: detach the current successor if the route changed.
    let _ = view.port.detach(session_id).await;
    result
}

/// What woke the pump.
enum Event {
    Frame(Box<Result<Option<FrameEnvelope>, PortError>>),
    Line(Option<String>),
    Renewed(Box<Result<Option<AttachSuccessor>, AttachError>>),
    Transfer(StepResult),
    #[cfg(all(unix, feature = "onion-operator-command"))]
    CommandChanged,
}

/// Whether `line` is a decision that names no request.
fn unnamed_decision(line: &str) -> bool {
    line.trim()
        .strip_prefix('/')
        .is_some_and(|command| matches!(command.trim(), "approve" | "once" | "reject"))
}

/// The argument of an `/attachments` line.
fn attachments_argument(line: &str) -> Option<&str> {
    let command = line.trim().strip_prefix('/')?.trim_start();
    let (name, argument) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    (name == "attachments").then_some(argument)
}

/// A running upload or save. An upload carries the line it belongs to and the
/// head that line was written for.
struct LineTransfer {
    transfer: Transfer,
    prompt: Option<(Cursor, String)>,
}

/// Attachment state of one line view.
struct LineFiles {
    /// The directory of the client, fixed at start.
    root: Option<PathBuf>,
    shown: ShownAttachments,
    /// What the host granted on a connection, asked once for each.
    offered: Option<(Arc<dyn SessionPort>, AttachmentGrants)>,
    running: Option<LineTransfer>,
    /// The next thing to act on, before anything else is read.
    outcome: Option<Outcome>,
    /// One chat line typed during an upload. It must not overtake it.
    held: Option<String>,
    /// The input ended; the view does too once the transfer is over.
    ended: bool,
    announced: Option<(String, u8)>,
}

impl LineFiles {
    fn new() -> Self {
        Self {
            root: std::env::current_dir().ok(),
            shown: ShownAttachments::default(),
            offered: None,
            running: None,
            outcome: None,
            held: None,
            ended: false,
            announced: None,
        }
    }

    fn uploading(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| running.prompt.is_some())
    }

    /// Cancel-safe: the running step stays stored in the transfer.
    async fn step(&mut self) -> StepResult {
        match self.running.as_mut() {
            Some(running) => running.transfer.next().await,
            None => std::future::pending().await,
        }
    }

    fn advance(&mut self, result: StepResult) {
        self.outcome = self
            .running
            .as_mut()
            .map(|running| running.transfer.advance(result));
    }

    /// Moves a running transfer to the connection the view uses now and
    /// releases the replaced one.
    fn follow(&mut self, port: &Arc<dyn SessionPort>) {
        if self
            .offered
            .as_ref()
            .is_some_and(|(asked, _)| !Arc::ptr_eq(asked, port))
        {
            self.offered = None;
        }
        if self.outcome.is_none()
            && let Some(running) = self.running.as_mut()
            && !running.transfer.runs_on(port)
        {
            self.outcome = Some(running.transfer.rebind(Arc::clone(port)));
        }
    }

    /// A port that cannot answer offers nothing. Never asked at start: an
    /// in-process connection refuses a second hello.
    async fn grants(&mut self, port: &Arc<dyn SessionPort>) -> AttachmentGrants {
        if let Some((asked, grants)) = &self.offered
            && Arc::ptr_eq(asked, port)
        {
            return *grants;
        }
        let hello = tokio::time::timeout(
            HELLO_TIMEOUT,
            port.hello(HelloParams {
                client_label: "harw attach".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: chat_features(),
                requested_caps: None,
            }),
        )
        .await;
        let grants = match hello {
            Ok(Ok(ack)) => AttachmentGrants::from_features(&ack.features),
            _ => AttachmentGrants::default(),
        };
        self.offered = Some((Arc::clone(port), grants));
        grants
    }

    /// Takes a chat line that mentions files. `false` leaves the line to
    /// [`View::on_input`].
    async fn on_chat(&mut self, view: &mut View<'_>, line: &str) -> Result<bool, AttachError> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('/') {
            return Ok(false);
        }
        if self.uploading() {
            self.held = Some(line.to_owned());
            return Ok(true);
        }
        if !view.can_steer {
            return Ok(false);
        }
        let language = current_language();
        let found = match resolve_mentions(line, self.root.as_deref()) {
            Ok(found) => found,
            Err(refusal) => {
                writeln!(view.out, "! {}", refusal.text(language))?;
                return Ok(true);
            }
        };
        for name in &found.missing {
            writeln!(view.out, "! {}", missing_text(language, name))?;
        }
        if found.files.is_empty() {
            return Ok(false);
        }
        let started = if self.running.is_some() {
            Err(TransferNote::Busy)
        } else {
            let grants = self.grants(&view.port).await;
            Transfer::upload(
                Arc::clone(&view.port),
                view.session.clone(),
                grants,
                found.files,
            )
        };
        match started {
            Ok(transfer) => self.begin(transfer, Some((view.head, line.to_owned()))),
            Err(note) => {
                writeln!(view.out, "! {}", note.text(language))?;
                self.give_back(view, line)?;
            }
        }
        Ok(true)
    }

    async fn on_command(&mut self, view: &mut View<'_>, argument: &str) -> Result<(), AttachError> {
        let language = current_language();
        match AttachmentCommand::parse(argument) {
            AttachmentCommand::List => {
                for line in list_lines(language, &self.shown) {
                    writeln!(view.out, "-- {line}")?;
                }
            }
            AttachmentCommand::Cancel => {
                if self.running.is_some() {
                    self.outcome = Some(Outcome::Ended(TransferNote::Cancelled));
                }
            }
            AttachmentCommand::Save(number) => {
                let found = save_target(language, &self.shown, number, self.root.as_deref());
                let (shown, target) = match found {
                    Ok(found) => found,
                    Err(text) => {
                        writeln!(view.out, "! {text}")?;
                        return Ok(());
                    }
                };
                let started = if self.running.is_some() {
                    Err(TransferNote::Busy)
                } else {
                    let grants = self.grants(&view.port).await;
                    Transfer::save(
                        Arc::clone(&view.port),
                        view.session.clone(),
                        grants,
                        shown,
                        target,
                    )
                };
                match started {
                    Ok(transfer) => self.begin(transfer, None),
                    Err(note) => writeln!(view.out, "! {}", note.text(language))?,
                }
            }
            AttachmentCommand::Usage => writeln!(view.out, "! {}", usage_text(language))?,
        }
        Ok(())
    }

    fn begin(&mut self, mut transfer: Transfer, prompt: Option<(Cursor, String)>) {
        self.announced = None;
        self.outcome = Some(transfer.start());
        self.running = Some(LineTransfer { transfer, prompt });
    }

    /// Acts on what the transfer reported. The message goes out once, after
    /// its last file and only while the transcript is where it was written.
    async fn settle(&mut self, view: &mut View<'_>, outcome: Outcome) -> Result<(), AttachError> {
        match outcome {
            Outcome::Running(None) => {}
            Outcome::Running(Some(note)) => {
                if self.announces(&note) {
                    writeln!(view.out, "-- {}", note.text(current_language()))?;
                }
            }
            Outcome::Uploaded { images, files } => {
                let prompt = self.running.take().and_then(|running| running.prompt);
                let Some((head, text)) = prompt else {
                    return Ok(());
                };
                if view.head.generation != head.generation || view.head.is_durably_ahead_of(&head) {
                    writeln!(
                        view.out,
                        "! {}",
                        tr(
                            "dialogs.attach_moved",
                            "The session moved on during the upload. Review the new output before sending again."
                        )
                    )?;
                    return self.give_back(view, &text);
                }
                match view.submit_with(&text, images, files).await {
                    Ok(true) => {}
                    Ok(false) => self.give_back(view, &text)?,
                    Err(error) => {
                        // The outcome is unknown, so only the line behind it
                        // is certainly unsent.
                        self.give_back_held(view)?;
                        return Err(error);
                    }
                }
            }
            Outcome::Ended(note) => {
                let prompt = self.running.take().and_then(|running| running.prompt);
                let mark = if matches!(note, TransferNote::Saved { .. }) {
                    "--"
                } else {
                    "!"
                };
                writeln!(view.out, "{mark} {}", note.text(current_language()))?;
                if let Some((_, text)) = prompt {
                    self.give_back(view, &text)?;
                }
            }
            Outcome::Revoked => return Err(AttachError::Revoked),
        }
        Ok(())
    }

    /// One line per file and per quarter, not one per chunk.
    fn announces(&mut self, note: &TransferNote) -> bool {
        let TransferNote::Progress { name, percent } = note else {
            return true;
        };
        let due = self.announced.as_ref().is_none_or(|(shown, last)| {
            shown != name || *percent >= last.saturating_add(PROGRESS_STEP)
        });
        if due {
            self.announced = Some((name.clone(), *percent));
        }
        due
    }

    /// Prints a line that was not sent, and the one that waited behind it.
    fn give_back(&mut self, view: &mut View<'_>, text: &str) -> Result<(), AttachError> {
        let text = crate::sanitize::sanitize_inline(text);
        writeln!(
            view.out,
            "! {}",
            tr_args(
                "dialogs.attach_not_sent",
                "Not sent: {text}",
                &[("text", &text)]
            )
        )?;
        self.give_back_held(view)
    }

    fn give_back_held(&mut self, view: &mut View<'_>) -> Result<(), AttachError> {
        match self.held.take() {
            Some(line) => {
                let line = crate::sanitize::sanitize_inline(&line);
                writeln!(
                    view.out,
                    "! {}",
                    tr_args(
                        "dialogs.attach_not_sent",
                        "Not sent: {text}",
                        &[("text", &line)]
                    )
                )?;
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// The view ends with an unfinished upload.
    fn abandon(&mut self, view: &mut View<'_>, note: &TransferNote) -> Result<(), AttachError> {
        match self.running.take().and_then(|running| running.prompt) {
            Some((_, text)) => {
                writeln!(view.out, "! {}", note.text(current_language()))?;
                self.give_back(view, &text)
            }
            None => self.give_back_held(view),
        }
    }

    /// One line per attachment below the message that carries it. Replay
    /// repeats messages.
    fn show(&mut self, view: &mut View<'_>, frame: &FrameEnvelope) -> Result<(), AttachError> {
        if let SessionFrame::Turn(TurnEvent::ItemAdded {
            item: TurnItem::UserMessage(message),
            ..
        }) = &frame.frame
            && frame.session_id == view.session
        {
            for shown in self.shown.add(message) {
                writeln!(view.out, "{}", shown.line(current_language()))?;
            }
        }
        Ok(())
    }
}

/// Drive frames and input until detach, error or end of stream.
async fn pump(
    view: &mut View<'_>,
    frames: Box<dyn FrameSource>,
    input: &mut AttachInput,
) -> Result<(), AttachError> {
    let mut files = LineFiles::new();
    let result = pump_with(view, frames, input, &mut files).await;
    let note = if result.is_ok() {
        TransferNote::Cancelled
    } else {
        TransferNote::Interrupted
    };
    // The reason why the view ended matters more than a failed last line.
    let _ = files.abandon(view, &note);
    result
}

/// Continue on a successor after an input whose result is unknown. Nothing is
/// sent again.
async fn after_lost_input(
    view: &mut View<'_>,
    input: &mut AttachInput,
    error: AttachError,
) -> Result<Box<dyn FrameSource>, AttachError> {
    if !matches!(error, AttachError::Transport(_)) || input.reconnect.is_none() {
        return Err(error);
    }
    let frames = reconnect_managed(view, input.reconnect.as_mut(), error).await?;
    writeln!(
        view.out,
        "! Check the result of your last command before trying it again."
    )?;
    Ok(frames)
}

async fn pump_with(
    view: &mut View<'_>,
    mut frames: Box<dyn FrameSource>,
    input: &mut AttachInput,
    files: &mut LineFiles,
) -> Result<(), AttachError> {
    let mut reattaches = 0_u32;
    let mut discard_predecessor_input = false;
    // A renewal replaced requests that were visible while input may have been
    // typed. Set until a decision without an ID is refused: other lines may
    // stand before it.
    let mut roster_reloaded = false;
    loop {
        // Every change of the connection is followed here, before the next
        // step of a transfer.
        files.follow(&view.port);
        if let Some(outcome) = files.outcome.take() {
            if let Err(error) = files.settle(view, outcome).await {
                frames = after_lost_input(view, input, error).await?;
                reattaches = 0;
            }
            continue;
        }
        if files.running.is_none() {
            if let Some(line) = files.held.take() {
                if !files.on_chat(view, &line).await?
                    && let Err(error) = view.on_input(&line).await
                {
                    frames = after_lost_input(view, input, error).await?;
                    reattaches = 0;
                }
                continue;
            }
            if files.ended {
                return Ok(());
            }
        }
        // A held line waits for the upload, and so does everything after it.
        let listening = files.held.is_none() && !files.ended;
        #[cfg(not(all(unix, feature = "onion-operator-command")))]
        let event = tokio::select! {
            frame = frames.next() => Event::Frame(Box::new(frame)),
            line = input.lines.recv(), if listening => Event::Line(line),
            next = successor(input.reconnect.as_mut()) => Event::Renewed(Box::new(next)),
            step = files.step() => Event::Transfer(step),
        };
        #[cfg(all(unix, feature = "onion-operator-command"))]
        let event = tokio::select! {
            frame = frames.next() => Event::Frame(Box::new(frame)),
            line = input.lines.recv(), if listening => Event::Line(line),
            next = successor(input.reconnect.as_mut()) => Event::Renewed(Box::new(next)),
            step = files.step() => Event::Transfer(step),
            () = async {
                match &view.commands {
                    Some(commands) => commands.changed().await,
                    None => std::future::pending().await,
                }
            } => Event::CommandChanged,
        };
        match event {
            #[cfg(all(unix, feature = "onion-operator-command"))]
            Event::CommandChanged => {
                if let Some(commands) = &view.commands {
                    commands.write_line_updates(&mut view.command_cursor, view.out)?;
                }
            }
            Event::Transfer(step) => files.advance(step),
            Event::Frame(frame) => {
                let handled = match *frame {
                    Ok(Some(env)) => match view.on_frame(&env) {
                        Ok(Flow::Continue) => files.show(view, &env).map(|()| Flow::Continue),
                        other => other,
                    },
                    Ok(None) => Err(AttachError::StreamEnded),
                    Err(error) => Err(error.into()),
                };
                match handled {
                    Ok(Flow::Continue) => reattaches = 0,
                    Ok(Flow::Reattach(from)) => {
                        reattaches += 1;
                        if reattaches > MAX_REATTACH {
                            return Err(AttachError::Port(
                                "too many consecutive re-attaches".to_owned(),
                            ));
                        }
                        let session = view.session.clone();
                        match reattach(&view.port, &session, from).await {
                            Ok((ack, new_frames)) => {
                                if ack.session.session_id != view.session
                                    || ack.host_epoch != view.host_epoch
                                    || !ack.granted.observe
                                {
                                    let _ = view.port.detach(view.session.clone()).await;
                                    return Err(AttachError::Port(
                                        "The refreshed attachment changed session or host epoch"
                                            .into(),
                                    ));
                                }
                                view.can_steer &= ack.granted.steer;
                                view.can_approve &= ack.granted.approve;
                                view.head = ack.head;
                                view.replay_cursor = ack.replay_from;
                                view.pending.clear_visible();
                                view.roster = ApprovalRoster::Loading;
                                frames = new_frames;
                            }
                            Err(error) => {
                                frames = reconnect_managed(view, input.reconnect.as_mut(), error)
                                    .await?;
                                discard_predecessor_input = input.advance.is_some();
                                reattaches = 0;
                            }
                        }
                    }
                    Err(error) => {
                        frames = reconnect_managed(view, input.reconnect.as_mut(), error).await?;
                        // The line reader may already own stdin on the predecessor.
                        // Its one outstanding line must not act on the new view.
                        discard_predecessor_input = input.advance.is_some();
                        reattaches = 0;
                    }
                }
            }
            Event::Renewed(result) => {
                // A line typed meanwhile was never sent, so it still goes to
                // the renewed connection.
                let shown = !view.pending.is_empty();
                if let Some(next) = renew(view, input.reconnect.as_mut(), *result).await {
                    frames = next;
                    roster_reloaded |= shown;
                }
            }
            // A piped message with files is still uploading: finish it first.
            Event::Line(None) => files.ended = true,
            Event::Line(Some(line)) => {
                if std::mem::take(&mut discard_predecessor_input) {
                    writeln!(
                        view.out,
                        "! Input from the prior view was discarded. Enter your command again."
                    )?;
                    if let Some(advance) = &input.advance {
                        let _ = advance.send(());
                    }
                    continue;
                }
                // The new list may hold another request than the one meant.
                if roster_reloaded && unnamed_decision(&line) {
                    roster_reloaded = false;
                    writeln!(
                        view.out,
                        "! {}",
                        tr(
                            "dialogs.approval_list_reloaded",
                            "The pending requests were reloaded. Use the full request ID."
                        )
                    )?;
                    if let Some(advance) = &input.advance {
                        let _ = advance.send(());
                    }
                    continue;
                }
                #[cfg(feature = "onion-dod")]
                if line.trim() == "/dod" {
                    if let Some(connector) = input.dod.clone() {
                        view.out.flush()?;
                        if let Err(error) = crate::app::hosted_dod::run(connector).await {
                            writeln!(view.out, "! DoD view: {error}")?;
                        }
                    } else {
                        writeln!(
                            view.out,
                            "! DoD requires an interactive pinned Onion attachment"
                        )?;
                    }
                    if let Some(advance) = &input.advance {
                        let _ = advance.send(());
                    }
                    continue;
                }
                let taken = match attachments_argument(&line) {
                    Some(argument) => {
                        files.on_command(view, argument).await?;
                        true
                    }
                    None => files.on_chat(view, &line).await?,
                };
                if !taken {
                    match view.on_input(&line).await {
                        Ok(true) => return Ok(()),
                        Ok(false) => {}
                        Err(error) => {
                            frames = after_lost_input(view, input, error).await?;
                            reattaches = 0;
                        }
                    }
                }
                if let Some(advance) = &input.advance {
                    let _ = advance.send(());
                }
            }
        }
    }
}

/// Wait until the connection is due for renewal and dial its successor while
/// the old one keeps working. Cancel-safe: the running dial is stored.
async fn successor(
    reconnect: Option<&mut AttachReconnect>,
) -> Result<Option<AttachSuccessor>, AttachError> {
    let Some(reconnect) = reconnect else {
        return std::future::pending().await;
    };
    if reconnect.dial.is_none() {
        match &reconnect.renewal {
            Some(renewal) => renewal.due().await,
            None => std::future::pending().await,
        }
        reconnect.dial = Some((reconnect.connect)(None));
    }
    let next = match reconnect.dial.as_mut() {
        Some(dial) => dial.await,
        None => std::future::pending().await,
    };
    reconnect.dial = None;
    next
}

/// Continue the view on the dialled successor. On any failure the view stays
/// on its old connection and the next attempt is postponed.
async fn renew(
    view: &mut View<'_>,
    reconnect: Option<&mut AttachReconnect>,
    result: Result<Option<AttachSuccessor>, AttachError>,
) -> Option<Box<dyn FrameSource>> {
    let reconnect = reconnect?;
    let current = reconnect.renewal.clone()?;
    let frames = continue_on(view, reconnect, current.connection(), result).await;
    if frames.is_none() {
        current.failed();
    }
    frames
}

async fn continue_on(
    view: &mut View<'_>,
    reconnect: &mut AttachReconnect,
    current: usize,
    result: Result<Option<AttachSuccessor>, AttachError>,
) -> Option<Box<dyn FrameSource>> {
    let AttachSuccessor {
        connection: HostedConnection { port, renewal },
        generation,
    } = result.ok().flatten()?;
    let renewal = renewal?;
    // A shared channel answers with the old connection when its own candidate
    // failed. A second attach there would replace the live subscription.
    if generation < reconnect.generation || renewal.connection() == current {
        return None;
    }
    let (ack, frames) = tokio::time::timeout(
        RENEWAL_ATTACH_TIMEOUT,
        reattach(&port, &view.session, view.replay_cursor),
    )
    .await
    .ok()?
    .ok()?;
    // On a new transcript generation the old stream reports the resync itself.
    if ack.session.session_id != view.session
        || ack.host_epoch != view.host_epoch
        || !ack.granted.observe
        || ack.head.generation != view.head.generation
    {
        return None;
    }
    // The shown head stays: the acknowledged one may cover output that the
    // replayed frames have yet to deliver.
    view.port = port;
    view.replay_cursor = ack.replay_from;
    view.can_steer &= ack.granted.steer;
    view.can_approve &= ack.granted.approve;
    view.pending.clear_visible();
    view.roster = ApprovalRoster::Loading;
    reconnect.generation = generation;
    reconnect.renewal = Some(renewal);
    Some(frames)
}

async fn reconnect_managed(
    view: &mut View<'_>,
    reconnect: Option<&mut AttachReconnect>,
    error: AttachError,
) -> Result<Box<dyn FrameSource>, AttachError> {
    if !matches!(
        error,
        AttachError::StreamEnded | AttachError::Transport(_) | AttachError::HostDraining { .. }
    ) {
        return Err(error);
    }
    let Some(reconnect) = reconnect else {
        return Err(error);
    };
    // The successor of a lost connection is chosen by its signed generation.
    reconnect.dial = None;
    let Some(AttachSuccessor {
        connection: HostedConnection { port, renewal },
        generation,
    }) = (reconnect.connect)(Some(reconnect.generation)).await?
    else {
        return Err(error);
    };
    if generation <= reconnect.generation {
        return Err(error);
    }
    let (ack, frames) = reattach(&port, &view.session, view.replay_cursor).await?;
    if ack.session.session_id != view.session
        || ack.host_epoch != view.host_epoch
        || !ack.granted.observe
    {
        let _ = port.detach(view.session.clone()).await;
        return Err(AttachError::Port(
            "The successor did not serve the original session and host epoch".into(),
        ));
    }
    view.port = port;
    view.head = ack.head;
    view.replay_cursor = ack.replay_from;
    view.can_steer &= ack.granted.steer;
    view.can_approve &= ack.granted.approve;
    view.pending.clear_visible();
    view.roster = ApprovalRoster::Loading;
    reconnect.generation = generation;
    reconnect.renewal = renewal;
    writeln!(
        view.out,
        "-- resumed this session on signed Onion generation {generation}"
    )?;
    Ok(frames)
}

async fn reattach(
    port: &Arc<dyn SessionPort>,
    session: &SessionId,
    from: Cursor,
) -> Result<(AttachAck, Box<dyn FrameSource>), AttachError> {
    let (ack, frames) = port
        .attach(AttachParams {
            session_id: session.clone(),
            from: Some(from),
            profile: StreamProfile::Full,
            tail_items: DEFAULT_TAIL_ITEMS,
        })
        .await?;
    Ok((ack, frames))
}

async fn pick_session(
    port: &dyn SessionPort,
    out: &mut dyn Write,
) -> Result<SessionId, AttachError> {
    let sessions = port.list().await?;
    match sessions.as_slice() {
        [] => Ok(port.create(CreateParams::default()).await?.session_id),
        [one] => Ok(one.session_id.clone()),
        many => {
            for s in many {
                writeln!(
                    out,
                    "{}  {}",
                    s.session_id.as_str(),
                    s.title.as_deref().unwrap_or("untitled")
                )?;
            }
            Err(AttachError::Ambiguous(
                many.iter()
                    .map(|s| s.session_id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    mod decisions;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_protocol::session_wire::{
        AttachAck, FileBeginParams, FileChunkParams, FileFinishParams, FileUploadState, HelloAck,
        HistoryParams, SessionFileRef, SessionSummary, SetEffortParams, SetModeParams,
        SetModelParams,
    };
    use harw_protocol::{ClientCaps, HostedState, PortFuture};

    use super::*;
    use crate::hosted::RenewalWait;

    fn notice_event(
        recipient: &SessionId,
        id: &ItemId,
        body: &str,
    ) -> Result<TurnEvent, AttachError> {
        use harw_protocol::items::BackgroundResultItem;
        use harw_types::TurnId;
        use harw_types::background_result::{BackgroundResult, BackgroundSource};

        let turn = TurnId::new();
        let result = BackgroundResult::capture_with_id(
            id.clone(),
            recipient.clone(),
            BackgroundSource::OperatorShell {
                request: id.clone(),
            },
            body.into(),
        )
        .ok_or_else(|| AttachError::Output("invalid fixture".into()))?;
        Ok(TurnEvent::ItemAdded {
            turn_id: turn.clone(),
            item: TurnItem::BackgroundResult(BackgroundResultItem { turn, result }),
        })
    }

    #[test]
    fn line_attach_only_prints_a_notice_for_its_recipient_and_turn() -> Result<(), AttachError> {
        let recipient = SessionId::new();
        let event = notice_event(&recipient, &ItemId::new(), "worker result")?;
        let mut wrong = event.clone();
        if let TurnEvent::ItemAdded { turn_id, .. } = &mut wrong {
            *turn_id = harw_types::TurnId::new();
        }
        let mut notices = RecentNotices::new();
        let mut out = Vec::new();
        render_turn(&event, &SessionId::new(), None, &mut notices, &mut out)?;
        render_turn(&wrong, &recipient, None, &mut notices, &mut out)?;
        assert!(out.is_empty());
        assert!(notices.shown.is_empty());
        render_turn(&event, &recipient, Some("worker"), &mut notices, &mut out)?;
        assert_eq!(out, b"[worker] worker result\n");
        Ok(())
    }

    #[test]
    fn line_notice_window_evicts_only_the_oldest_identity() -> Result<(), AttachError> {
        let recipient = SessionId::new();
        let mut notices = RecentNotices::new();
        let mut out = Vec::new();
        let oldest = ItemId::new();
        let first = notice_event(&recipient, &oldest, "same text")?;
        render_turn(&first, &recipient, None, &mut notices, &mut out)?;
        for _ in 0..DEFAULT_TAIL_ITEMS {
            let event = notice_event(&recipient, &ItemId::new(), "same text")?;
            render_turn(&event, &recipient, None, &mut notices, &mut out)?;
            render_turn(&event, &recipient, None, &mut notices, &mut out)?;
        }
        assert_eq!(notices.shown.len(), DEFAULT_TAIL_ITEMS as usize);
        assert!(!notices.shown.contains(&(recipient, oldest)));
        assert_eq!(
            out.len(),
            (DEFAULT_TAIL_ITEMS as usize + 1) * b"same text\n".len()
        );
        Ok(())
    }

    fn summary(id: &str) -> SessionSummary {
        SessionSummary {
            session_id: SessionId::from_str(id),
            title: Some("t".into()),
            tenant: None,
            state: HostedState::Idle,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        }
    }

    struct Frames(VecDeque<Result<Option<FrameEnvelope>, PortError>>);
    impl FrameSource for Frames {
        fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
            let item = self.0.pop_front().unwrap_or(Ok(None));
            Box::pin(async move {
                // Keep the stream open when scripted frames are exhausted so
                // input handling is what ends the test.
                match item {
                    Ok(None) => std::future::pending().await,
                    other => other,
                }
            })
        }
    }

    #[derive(Default)]
    struct Fake {
        sessions: Vec<SessionSummary>,
        attach_error: Option<PortError>,
        attach_head: Cursor,
        attach_from: Cursor,
        attach_epoch: Option<u64>,
        interrupted: bool,
        without_steer: bool,
        resumes: Mutex<Vec<SessionId>>,
        resume_error: Option<PortError>,
        attaches: Mutex<Vec<AttachParams>>,
        frames: Mutex<Vec<FrameEnvelope>>,
        stream_error: Option<PortError>,
        submits: Mutex<Vec<SubmitParams>>,
        submit_error: Option<PortError>,
        submit_result: Mutex<Option<SubmitResult>>,
        responds: Mutex<Vec<ApprovalRespondParams>>,
        respond_error: Option<PortError>,
        detached: Mutex<u32>,
        /// Granted by a hello; without any the port refuses it.
        features: Vec<String>,
        hellos: AtomicUsize,
        staged: Arc<Mutex<Staged>>,
        /// Chunks arrive here, but their answers never do.
        chunk_arrived: Option<Arc<tokio::sync::Notify>>,
    }

    /// The one upload a host holds. It outlives a connection.
    #[derive(Default)]
    struct Staged {
        begin: Option<FileBeginParams>,
        chunks: Vec<(u64, u64)>,
        finished: usize,
    }

    impl Staged {
        fn state(&self) -> FileUploadState {
            FileUploadState {
                file_id: "f-1".into(),
                offset: self.chunks.iter().map(|(_, length)| length).sum(),
            }
        }
    }

    fn staged(fake: &Fake) -> Result<std::sync::MutexGuard<'_, Staged>, PortError> {
        fake.staged
            .lock()
            .map_err(|_| PortError::Protocol("test files poisoned".into()))
    }

    fn offering() -> Fake {
        Fake {
            features: harw_session_client::attachment_features()
                .map(str::to_owned)
                .to_vec(),
            ..Fake::default()
        }
    }

    fn nope<T: Send + 'static>() -> PortFuture<'static, T> {
        Box::pin(async { Err(PortError::Protocol("unused".into())) })
    }

    impl SessionPort for Fake {
        fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
            self.hellos.fetch_add(1, Ordering::SeqCst);
            if self.features.is_empty() {
                return nope();
            }
            Box::pin(async {
                Ok(HelloAck {
                    wire_minor: SESSION_WIRE_MINOR,
                    features: self.features.clone(),
                    host_epoch: 1,
                    granted: ClientCaps::OPERATE,
                })
            })
        }
        fn file_begin(&self, p: FileBeginParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move {
                let mut staged = staged(self)?;
                staged.begin = Some(p);
                Ok(staged.state())
            })
        }
        fn file_chunk(&self, p: FileChunkParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move {
                let state = {
                    let encoded = p.data_b64.trim_end_matches('=').len() as u64;
                    let mut staged = staged(self)?;
                    staged.chunks.push((p.offset, encoded * 3 / 4));
                    staged.state()
                };
                if let Some(arrived) = &self.chunk_arrived {
                    arrived.notify_one();
                    return std::future::pending().await;
                }
                Ok(state)
            })
        }
        fn file_finish(&self, p: FileFinishParams) -> PortFuture<'_, SessionFileRef> {
            Box::pin(async move {
                let mut staged = staged(self)?;
                staged.finished += 1;
                let begin = staged.begin.clone().ok_or(PortError::NotFound)?;
                Ok(SessionFileRef {
                    file_id: p.file_id,
                    name: begin.name,
                    mime: begin.mime,
                    size_bytes: begin.size_bytes,
                    sha256: begin.sha256,
                })
            })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            let s = self.sessions.clone();
            Box::pin(async move { Ok(s) })
        }
        fn create(&self, _: CreateParams) -> PortFuture<'_, SessionSummary> {
            nope()
        }
        fn attach(&self, p: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
            if let Some(e) = self.attach_error.clone() {
                return Box::pin(async move { Err(e) });
            }
            if let Ok(mut attaches) = self.attaches.lock() {
                attaches.push(p.clone());
            }
            let frames: VecDeque<_> = self
                .frames
                .lock()
                .map(|f| f.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|f| Ok(Some(f)))
                .chain(self.stream_error.clone().map(Err))
                .collect();
            let head = self.attach_head;
            let replay_from = self.attach_from;
            let host_epoch = self.attach_epoch.unwrap_or(1);
            let mut session = summary(p.session_id.as_str());
            if self.interrupted {
                session.state = HostedState::Interrupted;
            }
            let steer = !self.without_steer;
            Box::pin(async move {
                let ack = AttachAck {
                    session,
                    granted: ClientCaps {
                        observe: true,
                        steer,
                        approve: true,
                        control: false,
                        ..ClientCaps::default()
                    },
                    head,
                    replay_from,
                    host_epoch,
                };
                Ok((ack, Box::new(Frames(frames)) as Box<dyn FrameSource>))
            })
        }
        fn detach(&self, _: SessionId) -> PortFuture<'_, ()> {
            if let Ok(mut n) = self.detached.lock() {
                *n += 1;
            }
            Box::pin(async { Ok(()) })
        }
        fn history(&self, _: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
            nope()
        }
        fn submit(&self, p: SubmitParams) -> PortFuture<'_, SubmitResult> {
            if let Ok(mut s) = self.submits.lock() {
                s.push(p);
            }
            if let Some(error) = self.submit_error.clone() {
                return Box::pin(async move { Err(error) });
            }
            let r = self
                .submit_result
                .lock()
                .ok()
                .and_then(|mut r| r.take())
                .unwrap_or(SubmitResult::Accepted { position: 0 });
            Box::pin(async move { Ok(r) })
        }
        fn interrupt(&self, _: InterruptParams) -> PortFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn resume(&self, id: SessionId) -> PortFuture<'_, ()> {
            if let Ok(mut calls) = self.resumes.lock() {
                calls.push(id);
            }
            let result = self.resume_error.clone().map_or(Ok(()), Err);
            Box::pin(async move { result })
        }
        fn close(&self, _: SessionId) -> PortFuture<'_, ()> {
            nope()
        }
        fn respond(&self, p: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
            if let Ok(mut r) = self.responds.lock() {
                r.push(p);
            }
            let result = self
                .respond_error
                .clone()
                .map_or(Ok(RespondResult::Resolved), Err);
            Box::pin(async move { result })
        }
        fn set_model(&self, _: SetModelParams) -> PortFuture<'_, ()> {
            nope()
        }
        fn set_mode(&self, _: SetModeParams) -> PortFuture<'_, ()> {
            nope()
        }
        fn set_effort(&self, _: SetEffortParams) -> PortFuture<'_, ()> {
            nope()
        }
    }

    async fn drive(
        fake: Arc<Fake>,
        session: Option<&str>,
        lines: &[&str],
    ) -> (Result<(), AttachError>, String) {
        let (tx, rx) = mpsc::unbounded_channel();
        for l in lines {
            let _ = tx.send((*l).to_owned());
        }
        // Non-empty input: close the channel so the loop sees EOF after the last line.
        let _keep = if lines.is_empty() {
            Some(tx)
        } else {
            drop(tx);
            None
        };
        let mut out = Vec::new();
        let port: Arc<dyn SessionPort> = fake;
        let result = attach_loop(port, session.map(SessionId::from_str), rx, &mut out).await;
        (result, String::from_utf8_lossy(&out).into_owned())
    }

    #[cfg(all(unix, feature = "onion-operator-command"))]
    #[tokio::test]
    async fn pinned_command_is_handled_locally_in_a_hosted_attach() -> Result<(), AttachError> {
        struct OfflineFactory;

        impl CommandSourceFactory for OfflineFactory {
            fn select<'a>(
                &'a self,
                _: &'a str,
            ) -> harwness_sdk::BoxFuture<
                'a,
                Result<Box<dyn crate::app::pinned_command::CommandSource>, String>,
            > {
                Box::pin(async { Err("offline fixture".into()) })
            }
        }

        let fake = Arc::new(Fake::default());
        let port: Arc<dyn SessionPort> = fake.clone();
        let workspace = Workspace::new(
            Arc::new(OfflineFactory),
            tokio::runtime::Handle::current(),
            None,
        );
        let (tx, rx) = mpsc::unbounded_channel();
        for line in [
            "/command",
            "/command profiles lab",
            "ordinary chat",
            "/detach",
        ] {
            let _ = tx.send(line.to_owned());
        }
        let mut out = Vec::new();
        let input = AttachInput {
            lines: rx,
            advance: None,
            reconnect: None,
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        attach_loop_inner(
            port,
            Some(SessionId::from_str("hosted")),
            input,
            &mut out,
            Some(workspace),
        )
        .await?;
        let output = String::from_utf8_lossy(&out);
        assert!(output.contains("/command profiles ALIAS"));
        assert!(!output.contains("unknown command /command"));
        let submits = fake
            .submits
            .lock()
            .map_err(|error| AttachError::Port(error.to_string()))?;
        assert_eq!(submits.len(), 1);
        assert_eq!(submits[0].text, "ordinary chat");
        Ok(())
    }

    #[cfg(all(unix, feature = "onion-operator-command"))]
    #[tokio::test]
    async fn hosted_operator_command_share_is_a_reviewable_line_and_no_session_submit()
    -> Result<(), AttachError> {
        let fake = Arc::new(Fake::default());
        let port: Arc<dyn SessionPort> = fake.clone();
        let workspace = crate::app::pinned_command::fixture_with_captured_output("review me")
            .map_err(AttachError::Port)?;
        let (tx, rx) = mpsc::unbounded_channel();
        for line in ["/command share lab", "/detach"] {
            let _ = tx.send(line.to_owned());
        }
        let mut out = Vec::new();
        let input = AttachInput {
            lines: rx,
            advance: None,
            reconnect: None,
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        attach_loop_inner(
            port,
            Some(SessionId::from_str("hosted")),
            input,
            &mut out,
            Some(workspace),
        )
        .await?;
        let output = String::from_utf8_lossy(&out);
        assert!(output.lines().any(|line| {
            line.starts_with("Untrusted operator command output from lab")
                && line.contains("review me")
        }));
        let submits = fake
            .submits
            .lock()
            .map_err(|error| AttachError::Port(error.to_string()))?;
        assert!(submits.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn attach_port_error_is_typed() {
        let fake = Arc::new(Fake {
            attach_error: Some(PortError::NotFound),
            ..Fake::default()
        });
        let (result, _) = drive(fake, Some("s1"), &[]).await;
        assert!(matches!(result, Err(AttachError::Port(_))));
    }

    #[tokio::test]
    async fn revoked_attach_maps_to_revoked() {
        let fake = Arc::new(Fake {
            attach_error: Some(PortError::Revoked),
            ..Fake::default()
        });
        let (result, _) = drive(fake, Some("s1"), &[]).await;
        assert!(matches!(result, Err(AttachError::Revoked)));
    }

    #[tokio::test]
    async fn managed_reattach_keeps_answers_and_deduplicates_notices_across_cursors()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_protocol::items::AssistantMessageItem;

        let session = SessionId::new();
        let child = SessionId::new();
        let id = ItemId::new();
        let notice = notice_event(&session, &id, "root notice")?;
        let envelope = |durable, frame| FrameEnvelope {
            session_id: session.clone(),
            cursor: Cursor {
                durable,
                ..Cursor::default()
            },
            frame,
        };
        let predecessor = Arc::new(Fake {
            frames: Mutex::new(vec![envelope(1, SessionFrame::Turn(notice.clone()))]),
            stream_error: Some(PortError::Transport("retired".into())),
            ..Fake::default()
        });
        let child_frame = SessionFrame::Child {
            event: notice_event(&child, &id, "child notice")?,
            agent: child,
            parent: Some(session.clone()),
            role: "worker".into(),
        };
        let answer = SessionFrame::Turn(TurnEvent::ItemAdded {
            turn_id: harw_types::TurnId::new(),
            item: TurnItem::AssistantMessage(AssistantMessageItem {
                id: ItemId::new(),
                content: vec![ContentPart::Text {
                    text: "ordinary answer".into(),
                }],
                phase: Some(harw_types::MessagePhase::FinalAnswer),
            }),
        });
        let successor = Arc::new(Fake {
            frames: Mutex::new(vec![
                envelope(2, SessionFrame::Turn(notice)),
                envelope(2, answer),
                envelope(3, child_frame.clone()),
                envelope(4, child_frame),
                envelope(5, SessionFrame::Revoked),
            ]),
            ..Fake::default()
        });
        let reconnect = AttachReconnect::new(4, move |previous| {
            assert_eq!(previous, 4);
            let port = Arc::clone(&successor) as Arc<dyn SessionPort>;
            Box::pin(async move { Ok(Some((port, 5))) })
        });
        let (_tx, lines) = mpsc::unbounded_channel();
        let input = AttachInput {
            lines,
            advance: None,
            reconnect: Some(reconnect),
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        let mut out = Vec::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            attach_loop_inner(
                predecessor,
                Some(session),
                input,
                &mut out,
                #[cfg(all(unix, feature = "onion-operator-command"))]
                None,
            ),
        )
        .await?;
        assert!(matches!(result, Err(AttachError::Revoked)));
        let output = String::from_utf8_lossy(&out);
        assert_eq!(output.matches("root notice").count(), 1);
        assert_eq!(output.matches("child notice").count(), 1);
        assert_eq!(output.matches("ordinary answer").count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn managed_reattach_uses_rendered_cursor_and_discards_predecessor_input()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::from_str("same-session");
        let shown = Cursor {
            generation: 1,
            durable: 8,
            live: 3,
        };
        let predecessor = Arc::new(Fake {
            attach_head: Cursor {
                durable: 15,
                ..shown
            },
            attach_from: Cursor {
                durable: 4,
                ..shown
            },
            frames: Mutex::new(vec![FrameEnvelope {
                session_id: session.clone(),
                cursor: shown,
                frame: SessionFrame::Heartbeat,
            }]),
            stream_error: Some(PortError::Transport("predecessor retired".into())),
            ..Fake::default()
        });
        let successor = Arc::new(Fake::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let (advance, _reader) = std::sync::mpsc::channel();
        let next = successor.clone();
        let reconnect = AttachReconnect::new(4, move |previous| {
            assert_eq!(previous, 4);
            let tx = tx.clone();
            let port = Arc::clone(&next) as Arc<dyn SessionPort>;
            Box::pin(async move {
                let _ = tx.send("predecessor text".into());
                #[cfg(all(unix, feature = "onion-operator-command"))]
                let _ = tx.send("/command share lab".into());
                #[cfg(feature = "onion-dod")]
                let _ = tx.send("/dod".into());
                let _ = tx.send("/detach".into());
                Ok(Some((port, 5)))
            })
        });
        #[cfg(all(unix, feature = "onion-operator-command"))]
        let workspace =
            crate::app::pinned_command::fixture_with_captured_output("kept across rollover")?;
        let mut out = Vec::new();
        let input = AttachInput {
            lines: rx,
            advance: Some(advance),
            reconnect: Some(reconnect),
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            attach_loop_inner(
                predecessor.clone(),
                Some(session.clone()),
                input,
                &mut out,
                #[cfg(all(unix, feature = "onion-operator-command"))]
                Some(workspace),
            ),
        )
        .await??;
        let attaches = successor.attaches.lock().map_err(|_| "attach lock")?;
        assert_eq!(attaches.len(), 1);
        assert_eq!(attaches[0].from, Some(shown));
        assert_eq!(attaches[0].session_id, session);
        assert!(
            predecessor
                .submits
                .lock()
                .map_err(|_| "submit lock")?
                .is_empty()
        );
        assert!(
            successor
                .submits
                .lock()
                .map_err(|_| "submit lock")?
                .is_empty()
        );
        assert_eq!(*successor.detached.lock().map_err(|_| "detach lock")?, 1);
        let output = String::from_utf8_lossy(&out);
        assert!(output.contains("prior view was discarded"));
        #[cfg(all(unix, feature = "onion-operator-command"))]
        assert!(
            output.lines().any(|line| {
                line.starts_with("Untrusted operator command output from lab")
                    && line.contains("kept across rollover")
            }),
            "{output}"
        );
        #[cfg(feature = "onion-dod")]
        assert!(
            output.contains("DoD requires an interactive pinned Onion attachment"),
            "{output}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn managed_reattach_never_resends_a_submit_with_unknown_outcome()
    -> Result<(), Box<dyn std::error::Error>> {
        let predecessor = Arc::new(Fake {
            submit_error: Some(PortError::Transport("outcome unknown".into())),
            ..Fake::default()
        });
        let successor = Arc::new(Fake::default());
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send("original submit".into())?;
        let next = successor.clone();
        let reconnect = AttachReconnect::new(1, move |_| {
            let tx = tx.clone();
            let port = Arc::clone(&next) as Arc<dyn SessionPort>;
            Box::pin(async move {
                let _ = tx.send("/detach".into());
                Ok(Some((port, 2)))
            })
        });
        let mut out = Vec::new();
        let input = AttachInput {
            lines: rx,
            advance: None,
            reconnect: Some(reconnect),
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            attach_loop_inner(
                predecessor.clone(),
                Some(SessionId::from_str("s1")),
                input,
                &mut out,
                #[cfg(all(unix, feature = "onion-operator-command"))]
                None,
            ),
        )
        .await??;
        let submits = predecessor.submits.lock().map_err(|_| "submit lock")?;
        assert_eq!(submits.len(), 1);
        assert_eq!(submits[0].text, "original submit");
        assert!(
            successor
                .submits
                .lock()
                .map_err(|_| "submit lock")?
                .is_empty()
        );
        assert!(String::from_utf8_lossy(&out).contains("Check the result of your last command"));
        Ok(())
    }

    #[tokio::test]
    async fn managed_reattach_refuses_revocation_and_a_changed_host_epoch()
    -> Result<(), Box<dyn std::error::Error>> {
        for error in [PortError::Revoked, PortError::Transport("closed".into())] {
            let revoked = matches!(error, PortError::Revoked);
            let predecessor = Arc::new(Fake {
                stream_error: Some(error),
                ..Fake::default()
            });
            let successor = Arc::new(Fake {
                attach_epoch: Some(2),
                ..Fake::default()
            });
            let next = successor.clone();
            let reconnect = AttachReconnect::new(1, move |_| {
                let port = Arc::clone(&next) as Arc<dyn SessionPort>;
                Box::pin(async move { Ok(Some((port, 2))) })
            });
            let (_tx, rx) = mpsc::unbounded_channel();
            let mut out = Vec::new();
            let input = AttachInput {
                lines: rx,
                advance: None,
                reconnect: Some(reconnect),
                #[cfg(feature = "onion-dod")]
                dod: None,
            };
            let result = attach_loop_inner(
                predecessor,
                Some(SessionId::from_str("s1")),
                input,
                &mut out,
                #[cfg(all(unix, feature = "onion-operator-command"))]
                None,
            )
            .await;
            if revoked {
                assert!(matches!(result, Err(AttachError::Revoked)));
                assert!(
                    successor
                        .attaches
                        .lock()
                        .map_err(|_| "attach lock")?
                        .is_empty()
                );
            } else {
                assert!(
                    matches!(result, Err(AttachError::Port(reason)) if reason.contains("host epoch"))
                );
            }
        }
        Ok(())
    }

    /// Due after one yield until its first failure, or never.
    struct Schedule {
        id: usize,
        fires: bool,
        failed: AtomicUsize,
    }

    fn schedule(id: usize, fires: bool) -> Arc<Schedule> {
        Arc::new(Schedule {
            id,
            fires,
            failed: AtomicUsize::new(0),
        })
    }

    impl ConnectionRenewal for Schedule {
        fn connection(&self) -> usize {
            self.id
        }
        fn due(&self) -> RenewalWait<'_> {
            Box::pin(async move {
                if !self.fires || self.failed.load(Ordering::SeqCst) > 0 {
                    std::future::pending::<()>().await;
                }
                tokio::task::yield_now().await;
            })
        }
        fn failed(&self) {
            self.failed.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn renewal_resumes_the_shown_view_and_keeps_unsent_input()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::from_str("same-session");
        let shown = Cursor {
            generation: 1,
            durable: 8,
            live: 3,
        };
        let predecessor = Arc::new(Fake {
            attach_head: Cursor {
                durable: 4,
                ..shown
            },
            attach_from: Cursor {
                durable: 4,
                ..shown
            },
            frames: Mutex::new(vec![FrameEnvelope {
                session_id: session.clone(),
                cursor: shown,
                frame: SessionFrame::Heartbeat,
            }]),
            ..Fake::default()
        });
        let successor = Arc::new(Fake {
            attach_head: Cursor {
                durable: 15,
                ..shown
            },
            attach_from: shown,
            ..Fake::default()
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let (advance, _reader) = std::sync::mpsc::channel();
        let current = schedule(1, true);
        let next = successor.clone();
        let reconnect = AttachReconnect::renewable(0, Some(current.clone()), move |previous| {
            assert_eq!(previous, None);
            let tx = tx.clone();
            let port = Arc::clone(&next) as Arc<dyn SessionPort>;
            Box::pin(async move {
                let _ = tx.send("typed during the renewal".into());
                let _ = tx.send("/detach".into());
                Ok(Some(AttachSuccessor {
                    connection: HostedConnection {
                        port,
                        renewal: Some(schedule(2, false)),
                    },
                    generation: 0,
                }))
            })
        });
        let mut out = Vec::new();
        let input = AttachInput {
            lines: rx,
            advance: Some(advance),
            reconnect: Some(reconnect),
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            attach_loop_inner(
                predecessor.clone(),
                Some(session),
                input,
                &mut out,
                #[cfg(all(unix, feature = "onion-operator-command"))]
                None,
            ),
        )
        .await??;
        assert!(
            predecessor
                .submits
                .lock()
                .map_err(|_| "submit lock")?
                .is_empty()
        );
        let submits = successor.submits.lock().map_err(|_| "submit lock")?;
        assert_eq!(submits.len(), 1);
        assert_eq!(submits[0].text, "typed during the renewal");
        assert_eq!(submits[0].expect_head, shown);
        let attaches = successor.attaches.lock().map_err(|_| "attach lock")?;
        assert_eq!(attaches.len(), 1);
        assert_eq!(attaches[0].from, Some(shown));
        assert_eq!(*successor.detached.lock().map_err(|_| "detach lock")?, 1);
        assert_eq!(current.failed.load(Ordering::SeqCst), 0);
        assert!(!String::from_utf8_lossy(&out).contains("discarded"));
        Ok(())
    }

    fn pending_request(id: &str) -> ApprovalRequest {
        let now = jiff::Timestamp::now();
        ApprovalRequest {
            id: ApprovalId::from_str(id),
            work_id: harw_types::WorkId::new(),
            kind: ApprovalKind::DynamicTool {
                turn_id: harw_types::TurnId::new(),
                tool_name: "fs.write".into(),
                arguments: serde_json::json!({}),
            },
            summary: "Review the request".into(),
            risk: harw_types::RiskLevel::Medium,
            requested_at: now,
            timeout_at: ApprovalRequest::default_timeout_at(now),
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        }
    }

    fn control(session: &SessionId, frame: SessionFrame) -> FrameEnvelope {
        FrameEnvelope {
            session_id: session.clone(),
            cursor: Cursor::default(),
            frame,
        }
    }

    fn approval_view<'a>(port: &Arc<Fake>, out: &'a mut Vec<u8>) -> View<'a> {
        View {
            port: port.clone(),
            session: SessionId::from_str("same-session"),
            head: Cursor::default(),
            replay_cursor: Cursor::default(),
            host_epoch: 1,
            can_steer: true,
            can_approve: true,
            roster: ApprovalRoster::Ready,
            pending: PendingApprovalsV1::default(),
            notices: RecentNotices::new(),
            keys: harw_session_client::IdempotencyKeys::new("attach"),
            #[cfg(all(unix, feature = "onion-operator-command"))]
            commands: None,
            #[cfg(all(unix, feature = "onion-operator-command"))]
            command_cursor: LineCursor::default(),
            out,
        }
    }

    #[test]
    fn a_rate_limit_wait_is_one_line_until_it_ends() -> Result<(), AttachError> {
        let port = Arc::new(Fake::default());
        let session = SessionId::from_str("same-session");
        let wait = |retry_after_ms| control(&session, SessionFrame::RateLimit { retry_after_ms });
        let child = control(
            &session,
            SessionFrame::Child {
                agent: SessionId::new(),
                parent: Some(session.clone()),
                role: "explorer".into(),
                event: TurnEvent::TurnCompleted {
                    turn_id: harw_types::TurnId::new(),
                    usage: None,
                },
            },
        );

        let mut out = Vec::new();
        let mut view = approval_view(&port, &mut out);
        // The host repeats the wait; a child of the turn does not end it.
        for frame in [
            wait(Some(20_000)),
            wait(Some(10_000)),
            child,
            wait(Some(10_000)),
            wait(None),
            wait(Some(5_000)),
        ] {
            view.on_frame(&frame)?;
        }
        drop(view);
        let text = String::from_utf8_lossy(&out);
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                "-- Rate limited · Retry in 20s",
                "-- Rate limited · Retry in 5s"
            ]
        );

        // Due now is not the end of the wait.
        let mut out = Vec::new();
        let mut view = approval_view(&port, &mut out);
        view.on_frame(&wait(Some(0)))?;
        view.on_frame(&wait(Some(0)))?;
        drop(view);
        assert_eq!(
            String::from_utf8_lossy(&out),
            "-- Rate limited · Retry in 0s\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn renewal_reloads_a_pending_request_and_answers_it_once_on_the_successor()
    -> Result<(), Box<dyn std::error::Error>> {
        let predecessor = Arc::new(Fake::default());
        let successor = Arc::new(Fake::default());
        let mut out = Vec::new();
        let mut view = approval_view(&predecessor, &mut out);
        let session = view.session.clone();
        let open = SessionFrame::ApprovalRequested(pending_request("review-a"));
        let settled = pending_request("review-c");
        let resolved = SessionFrame::ApprovalResolved {
            request_id: settled.id.clone(),
            decision: ReviewDecision::Approved,
            by: "other client".into(),
        };
        let settled = SessionFrame::ApprovalRequested(settled);
        for frame in [&open, &settled, &resolved] {
            view.on_frame(&control(&session, frame.clone()))?;
        }
        assert_eq!(view.pending.len(), 1);

        let mut reconnect = AttachReconnect::renewable(0, Some(schedule(1, false)), |_| {
            Box::pin(async { Ok(None) })
        });
        let next = AttachSuccessor {
            connection: HostedConnection {
                port: successor.clone(),
                renewal: Some(schedule(2, false)),
            },
            generation: 0,
        };
        assert!(
            continue_on(&mut view, &mut reconnect, 1, Ok(Some(next)))
                .await
                .is_some()
        );
        assert!(view.pending.is_empty());
        view.on_input("/approve review-a").await?;
        assert!(
            successor
                .responds
                .lock()
                .map_err(|_| "respond lock")?
                .is_empty()
        );

        let presence = SessionFrame::Presence {
            attached: Vec::new(),
        };
        for frame in [open, settled, presence] {
            view.on_frame(&control(&session, frame))?;
        }
        assert_eq!(view.pending.len(), 1);
        assert_eq!(
            view.pending.front().map(|request| request.id.as_str()),
            Some("review-a")
        );
        view.on_input("/approve review-a").await?;
        view.on_input("/approve review-a").await?;
        assert!(
            predecessor
                .responds
                .lock()
                .map_err(|_| "respond lock")?
                .is_empty()
        );
        let responds = successor.responds.lock().map_err(|_| "respond lock")?;
        assert_eq!(responds.len(), 1);
        assert_eq!(responds[0].request_id.as_str(), "review-a");
        assert!(String::from_utf8_lossy(&out).contains(ROSTER_LOADING));
        Ok(())
    }

    #[tokio::test]
    async fn an_unnamed_decision_typed_during_a_renewal_answers_no_other_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::from_str("same-session");
        let requested = |id| {
            let request = SessionFrame::ApprovalRequested(pending_request(id));
            control(&session, request)
        };
        let predecessor = Arc::new(Fake {
            frames: Mutex::new(vec![requested("review-a")]),
            ..Fake::default()
        });
        let presence = SessionFrame::Presence {
            attached: Vec::new(),
        };
        let successor = Arc::new(Fake {
            frames: Mutex::new(vec![requested("review-b"), control(&session, presence)]),
            ..Fake::default()
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let next = successor.clone();
        let reconnect = AttachReconnect::renewable(0, Some(schedule(1, true)), move |_| {
            let tx = tx.clone();
            let port = Arc::clone(&next) as Arc<dyn SessionPort>;
            Box::pin(async move {
                // A line before the decision must not use up the guard.
                let _ = tx.send("typed during the renewal".into());
                let _ = tx.send("/approve".into());
                let _ = tx.send("/detach".into());
                Ok(Some(AttachSuccessor {
                    connection: HostedConnection {
                        port,
                        renewal: Some(schedule(2, false)),
                    },
                    generation: 0,
                }))
            })
        });
        let mut out = Vec::new();
        let input = AttachInput {
            lines: rx,
            advance: None,
            reconnect: Some(reconnect),
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            attach_loop_inner(
                predecessor.clone(),
                Some(session.clone()),
                input,
                &mut out,
                #[cfg(all(unix, feature = "onion-operator-command"))]
                None,
            ),
        )
        .await??;
        for port in [&predecessor, &successor] {
            assert!(port.responds.lock().map_err(|_| "respond lock")?.is_empty());
        }
        assert!(
            String::from_utf8_lossy(&out)
                .contains("The pending requests were reloaded. Use the full request ID.")
        );
        Ok(())
    }

    #[test]
    fn only_a_decision_without_an_id_is_unnamed() {
        for line in ["/approve", " / once ", "/reject\t"] {
            assert!(unnamed_decision(line), "{line}");
        }
        for line in ["approve", "/approve review-a", "/answer", "/detach", ""] {
            assert!(!unnamed_decision(line), "{line}");
        }
    }

    #[tokio::test]
    async fn an_answered_request_is_not_shown_again_by_a_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        let fake = Arc::new(Fake::default());
        let mut out = Vec::new();
        let mut view = approval_view(&fake, &mut out);
        let session = view.session.clone();
        let request = SessionFrame::ApprovalRequested(pending_request("review-a"));
        view.on_frame(&control(&session, request.clone()))?;
        view.on_input("/approve review-a").await?;
        view.pending.clear_visible();
        view.on_frame(&control(&session, request))?;
        assert!(view.pending.is_empty());
        assert_eq!(fake.responds.lock().map_err(|_| "respond lock")?.len(), 1);
        let output = String::from_utf8_lossy(&out);
        assert_eq!(output.matches("? approval review-a ").count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_renewal_keeps_the_view_on_its_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        for case in [
            "dial",
            "no successor",
            "same connection",
            "older route",
            "other epoch",
            "other head generation",
        ] {
            let predecessor = Arc::new(Fake::default());
            let successor = Arc::new(Fake {
                attach_epoch: (case == "other epoch").then_some(2),
                attach_head: Cursor::start(u32::from(case == "other head generation")),
                ..Fake::default()
            });
            let (tx, rx) = mpsc::unbounded_channel();
            let current = schedule(1, true);
            let next = successor.clone();
            let reconnect = AttachReconnect::renewable(4, Some(current.clone()), move |previous| {
                assert_eq!(previous, None);
                let _ = tx.send("next line".into());
                let _ = tx.send("/detach".into());
                let result = match case {
                    "dial" => Err(AttachError::Revoked),
                    "no successor" => Ok(None),
                    _ => Ok(Some(AttachSuccessor {
                        connection: HostedConnection {
                            port: next.clone(),
                            renewal: Some(schedule(
                                if case == "same connection" { 1 } else { 2 },
                                false,
                            )),
                        },
                        generation: if case == "older route" { 3 } else { 4 },
                    })),
                };
                Box::pin(async move { result })
            });
            let mut out = Vec::new();
            let input = AttachInput {
                lines: rx,
                advance: None,
                reconnect: Some(reconnect),
                #[cfg(feature = "onion-dod")]
                dod: None,
            };
            tokio::time::timeout(
                Duration::from_secs(5),
                attach_loop_inner(
                    predecessor.clone(),
                    Some(SessionId::from_str("s1")),
                    input,
                    &mut out,
                    #[cfg(all(unix, feature = "onion-operator-command"))]
                    None,
                ),
            )
            .await??;
            let submits = predecessor.submits.lock().map_err(|_| "submit lock")?;
            assert_eq!(submits.len(), 1, "{case}");
            assert_eq!(submits[0].text, "next line", "{case}");
            assert!(
                successor
                    .submits
                    .lock()
                    .map_err(|_| "submit lock")?
                    .is_empty(),
                "{case}"
            );
            let attached = matches!(case, "other epoch" | "other head generation");
            assert_eq!(
                successor.attaches.lock().map_err(|_| "attach lock")?.len(),
                usize::from(attached),
                "{case}"
            );
            assert_eq!(current.failed.load(Ordering::SeqCst), 1, "{case}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn several_sessions_without_choice_is_ambiguous() {
        let fake = Arc::new(Fake {
            sessions: vec![summary("a"), summary("b")],
            ..Fake::default()
        });
        let (result, out) = drive(fake, None, &[]).await;
        assert!(matches!(result, Err(AttachError::Ambiguous(_))));
        assert!(out.contains('a') && out.contains('b'));
    }

    #[tokio::test]
    async fn single_session_is_attached_without_prompt() {
        let fake = Fake {
            sessions: vec![summary("only")],
            ..Fake::default()
        };
        let mut out = Vec::<u8>::new();
        let picked = pick_session(&fake, &mut out).await;
        assert_eq!(picked.map(|s| s.0).ok().as_deref(), Some("only"));
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn resolve_prefix_matches_and_rejects() {
        let fake = Fake {
            sessions: vec![summary("abc1"), summary("abd2")],
            ..Fake::default()
        };
        assert!(matches!(
            resolve_session(&fake, "ab").await,
            Err(AttachError::Ambiguous(_))
        ));
        assert!(matches!(
            resolve_session(&fake, "zz").await,
            Err(AttachError::NoMatch(_))
        ));
        assert_eq!(
            resolve_session(&fake, "abc")
                .await
                .map(|s| s.0)
                .ok()
                .as_deref(),
            Some("abc1")
        );
    }

    #[tokio::test]
    async fn input_is_submitted_and_detach_is_sent() {
        let fake = Arc::new(Fake::default());
        let (result, _) = drive(Arc::clone(&fake), Some("s1"), &["hello there"]).await;
        assert!(result.is_ok());
        let submits = fake.submits.lock().map(|s| s.clone()).unwrap_or_default();
        assert_eq!(submits.len(), 1);
        assert_eq!(submits[0].text, "hello there");
        assert!(!submits[0].force);
        assert_eq!(fake.detached.lock().map(|n| *n).unwrap_or(0), 1);
    }

    // The tests of a package run in its directory, so its manifest is a file
    // every client may mention.
    const WITH_FILE: &str = "see @Cargo.toml";

    fn submitted(fake: &Fake) -> Vec<(String, Vec<String>)> {
        fake.submits
            .lock()
            .map(|calls| {
                calls
                    .iter()
                    .map(|call| (call.text.clone(), call.files.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_piped_message_with_a_file_is_uploaded_and_sent_before_the_end()
    -> Result<(), Box<dyn std::error::Error>> {
        let fake = Arc::new(offering());
        let (result, out) = drive(Arc::clone(&fake), Some("s1"), &[WITH_FILE, "then this"]).await;
        assert!(result.is_ok(), "{out}");
        assert_eq!(
            submitted(&fake),
            [
                (WITH_FILE.to_owned(), vec!["f-1".to_owned()]),
                ("then this".to_owned(), Vec::new()),
            ]
        );
        assert_eq!(fake.hellos.load(Ordering::SeqCst), 1);
        let staged = staged(&fake)?;
        assert_eq!(
            staged.state().offset,
            std::fs::metadata("Cargo.toml")?.len()
        );
        assert_eq!(staged.finished, 1);
        assert!(out.contains("uploading Cargo.toml"));
        Ok(())
    }

    #[tokio::test]
    async fn a_host_without_attachments_gets_no_message_and_no_early_hello()
    -> Result<(), Box<dyn std::error::Error>> {
        let fake = Arc::new(Fake::default());
        let (result, out) = drive(Arc::clone(&fake), Some("s1"), &["plain", WITH_FILE]).await;
        assert!(result.is_ok());
        assert!(out.contains("did not offer file attachments"));
        assert!(out.contains("Not sent: see @Cargo.toml"));
        assert_eq!(submitted(&fake), [("plain".to_owned(), Vec::new())]);
        assert_eq!(fake.hellos.load(Ordering::SeqCst), 1);
        assert!(staged(&fake)?.begin.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_submit_after_an_upload_is_not_repeated() {
        let fake = Arc::new(Fake {
            submit_error: Some(PortError::Transport("reply lost".into())),
            ..offering()
        });
        let (result, out) = drive(Arc::clone(&fake), Some("s1"), &[WITH_FILE, "then this"]).await;
        assert!(matches!(result, Err(AttachError::Transport(_))));
        assert_eq!(submitted(&fake).len(), 1);
        assert!(!out.contains("Not sent: see"));
    }

    /// Due as soon as the first chunk reached the host.
    struct AfterChunk(Arc<tokio::sync::Notify>);

    impl ConnectionRenewal for AfterChunk {
        fn connection(&self) -> usize {
            1
        }
        fn due(&self) -> RenewalWait<'_> {
            Box::pin(self.0.notified())
        }
        fn failed(&self) {}
    }

    #[tokio::test]
    async fn a_renewal_during_an_upload_continues_it_on_the_successor()
    -> Result<(), Box<dyn std::error::Error>> {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let predecessor = Arc::new(Fake {
            chunk_arrived: Some(arrived.clone()),
            ..offering()
        });
        let successor = Arc::new(Fake {
            staged: predecessor.staged.clone(),
            ..offering()
        });
        let next = successor.clone();
        let renewal: Arc<dyn ConnectionRenewal> = Arc::new(AfterChunk(arrived));
        let reconnect = AttachReconnect::renewable(4, Some(renewal), move |_| {
            let port = next.clone();
            Box::pin(async move {
                Ok(Some(AttachSuccessor {
                    connection: HostedConnection {
                        port,
                        renewal: Some(schedule(2, false)),
                    },
                    generation: 4,
                }))
            })
        });
        let (tx, lines) = mpsc::unbounded_channel();
        tx.send(WITH_FILE.to_owned())?;
        drop(tx);
        let input = AttachInput {
            lines,
            advance: None,
            reconnect: Some(reconnect),
            #[cfg(feature = "onion-dod")]
            dod: None,
        };
        let mut out = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            attach_loop_inner(
                predecessor.clone(),
                Some(SessionId::from_str("s1")),
                input,
                &mut out,
                #[cfg(all(unix, feature = "onion-operator-command"))]
                None,
            ),
        )
        .await??;
        assert!(submitted(&predecessor).is_empty());
        assert_eq!(
            submitted(&successor),
            [(WITH_FILE.to_owned(), vec!["f-1".to_owned()])]
        );
        let staged = staged(&successor)?;
        let size = std::fs::metadata("Cargo.toml")?.len();
        assert_eq!(staged.chunks, [(0, size)]);
        assert_eq!(staged.finished, 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_replaced_connection_is_released_with_its_grants() {
        let first: Arc<dyn SessionPort> = Arc::new(offering());
        let next: Arc<dyn SessionPort> = Arc::new(offering());
        let mut files = LineFiles::new();
        assert!(files.grants(&first).await.files);
        files.follow(&first);
        assert_eq!(Arc::strong_count(&first), 2);
        files.follow(&next);
        assert_eq!(Arc::strong_count(&first), 1);
    }

    #[tokio::test]
    async fn attachments_of_a_replayed_message_are_listed_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let message = SessionFrame::Turn(TurnEvent::ItemAdded {
            turn_id: harw_types::TurnId::new(),
            item: TurnItem::UserMessage(harw_protocol::items::UserMessageItem {
                files: vec![SessionFileRef {
                    file_id: "f-1".into(),
                    name: "plan.txt".into(),
                    mime: "text/plain".into(),
                    size_bytes: 3,
                    sha256: "00".repeat(32),
                }],
                file_context: String::new(),
                id: ItemId::new(),
                content: Vec::new(),
            }),
        });
        let frame = |durable, frame| FrameEnvelope {
            session_id: SessionId::from_str("s1"),
            cursor: Cursor {
                durable,
                ..Cursor::default()
            },
            frame,
        };
        let fake = Arc::new(Fake {
            frames: Mutex::new(vec![
                frame(1, message.clone()),
                frame(1, message),
                frame(2, SessionFrame::Revoked),
            ]),
            ..Fake::default()
        });
        let (result, out) = drive(fake, Some("s1"), &[]).await;
        assert!(matches!(result, Err(AttachError::Revoked)));
        assert_eq!(
            out.matches("Attachment 1: plan.txt (text/plain, 3 B)")
                .count(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn line_continue_only_resumes_the_attached_chat_on_explicit_request() {
        let fake = Arc::new(Fake {
            interrupted: true,
            ..Fake::default()
        });
        let (result, out) = drive(
            Arc::clone(&fake),
            Some("earlier"),
            &["/help", "/continue another", "/continue", "/detach"],
        )
        .await;
        assert!(result.is_ok());
        assert!(out.contains("Interrupted chat. Enter /continue"));
        assert!(out.contains("/continue resumes an interrupted chat"));
        assert!(out.contains("usage: /continue"));
        assert!(out.contains("resume acknowledged"));
        let calls = fake
            .resumes
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default();
        assert_eq!(calls, [SessionId::from_str("earlier")]);
        assert!(fake.submits.lock().is_ok_and(|calls| calls.is_empty()));
        assert!(fake.responds.lock().is_ok_and(|calls| calls.is_empty()));
    }

    #[tokio::test]
    async fn line_continue_respects_steer_and_a_fresh_host_denial() {
        for without_steer in [true, false] {
            let fake = Arc::new(Fake {
                interrupted: true,
                without_steer,
                resume_error: Some(PortError::Denied("steering withdrawn".into())),
                ..Fake::default()
            });
            let (result, out) = drive(Arc::clone(&fake), Some("earlier"), &["/continue"]).await;
            assert!(result.is_ok());
            let expected = if without_steer {
                "requires steering permission"
            } else {
                "steering withdrawn"
            };
            assert!(out.contains(expected));
            assert!(!out.contains("resume acknowledged"));
            let count = usize::from(!without_steer);
            assert!(fake.resumes.lock().is_ok_and(|calls| calls.len() == count));
            assert!(fake.submits.lock().is_ok_and(|calls| calls.is_empty()));
            assert!(fake.responds.lock().is_ok_and(|calls| calls.is_empty()));
        }
    }

    #[tokio::test]
    async fn stale_submit_is_reported_not_forced() {
        let fake = Arc::new(Fake::default());
        if let Ok(mut r) = fake.submit_result.lock() {
            *r = Some(SubmitResult::Stale {
                head: Cursor {
                    generation: 0,
                    durable: 5,
                    live: 0,
                },
            });
        }
        let (result, out) = drive(Arc::clone(&fake), Some("s1"), &["x"]).await;
        assert!(result.is_ok());
        assert!(out.contains("moved on"));
    }

    #[tokio::test]
    async fn approval_command_without_pending_is_a_notice() {
        let fake = Arc::new(Fake::default());
        let (result, out) = drive(Arc::clone(&fake), Some("s1"), &["/approve", "/bogus"]).await;
        assert!(result.is_ok());
        assert!(out.contains("no matching pending approval"));
        assert!(out.contains("unknown command"));
        assert!(fake.responds.lock().map(|r| r.is_empty()).unwrap_or(false));
    }

    #[tokio::test]
    async fn hosted_question_requires_the_exact_id_and_structured_answer() {
        let fake = Arc::new(Fake::default());
        let mut out = Vec::new();
        let mut view = View {
            port: fake.clone(),
            session: SessionId::from_str("s1"),
            head: Cursor::default(),
            replay_cursor: Cursor::default(),
            host_epoch: 1,
            can_steer: true,
            can_approve: true,
            roster: ApprovalRoster::Ready,
            pending: PendingApprovalsV1::default(),
            notices: RecentNotices::new(),
            keys: harw_session_client::IdempotencyKeys::new("attach"),
            #[cfg(all(unix, feature = "onion-operator-command"))]
            commands: None,
            #[cfg(all(unix, feature = "onion-operator-command"))]
            command_cursor: LineCursor::default(),
            out: &mut out,
        };
        let request = ApprovalRequest {
            id: ApprovalId::from_str("ask-one"),
            work_id: harw_types::WorkId::new(),
            kind: ApprovalKind::DynamicTool {
                turn_id: harw_types::TurnId::new(),
                tool_name: "ask_user".into(),
                arguments: serde_json::json!({ "questions": [{
                    "question": "Choose a variant",
                    "options": [{"label": "Version one"}, {"label": "Version two"}]
                }] }),
            },
            summary: "Choose a variant".into(),
            risk: harw_types::RiskLevel::Medium,
            requested_at: jiff::Timestamp::now(),
            timeout_at: ApprovalRequest::default_timeout_at(jiff::Timestamp::now()),
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        };
        let mut frame = FrameEnvelope {
            session_id: view.session.clone(),
            cursor: Cursor::default(),
            frame: SessionFrame::ApprovalRequested(request.clone()),
        };
        assert!(view.on_frame(&frame).is_ok());
        let answer =
            r#"{"answers": [{"question": "Choose a variant", "selected": ["Version two"]}]}"#;
        for input in [
            "/approve ask-one".to_owned(),
            "/once".to_owned(),
            format!("/answer ask {answer}"),
            "/answer ask-one {}".to_owned(),
        ] {
            assert!(view.on_input(&input).await.is_ok());
        }
        assert!(
            fake.responds
                .lock()
                .map(|calls| calls.is_empty())
                .unwrap_or(false)
        );
        assert!(
            view.on_input(&format!("/answer ask-one {answer}"))
                .await
                .is_ok()
        );

        let skip_id = ApprovalId::from_str("ask-skip");
        frame.frame = SessionFrame::ApprovalRequested(ApprovalRequest {
            id: skip_id.clone(),
            ..request
        });
        assert!(view.on_frame(&frame).is_ok());
        assert!(view.on_input("/reject ask-skip").await.is_ok());
        let calls = fake
            .responds
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default();
        assert_eq!(
            calls,
            [
                ApprovalRespondParams {
                    request_id: ApprovalId::from_str("ask-one"),
                    decision: ReviewDecision::Approved,
                    reason: Some(answer.to_owned()),
                },
                ApprovalRespondParams {
                    request_id: skip_id,
                    decision: ReviewDecision::Rejected,
                    reason: None,
                }
            ]
        );
        assert!(String::from_utf8_lossy(&out).contains("/answer ask-one"));
    }

    #[tokio::test]
    async fn revoked_frame_ends_with_revoked() {
        let fake = Arc::new(Fake::default());
        if let Ok(mut f) = fake.frames.lock() {
            f.push(FrameEnvelope {
                session_id: SessionId::from_str("s1"),
                cursor: Cursor::default(),
                frame: SessionFrame::Revoked,
            });
        }
        let (result, _) = drive(fake, Some("s1"), &[]).await;
        assert!(matches!(result, Err(AttachError::Revoked)));
    }
}

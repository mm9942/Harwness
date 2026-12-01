//! Source-scoped SessionPort effects. The viewport consumes one ordered queue.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachAck, AttachParams, CatalogGetParams, CatalogLive, ClientCaps,
    CommandEffect, CommandEntry, CommandRunParams, CommandsListParams, CreateParams,
    DEFAULT_TAIL_ITEMS, HelloAck, HelloParams, HostedState, InterruptParams,
    MAX_COMMAND_LINE_BYTES, RespondResult, SESSION_WIRE_MINOR, SessionSummary, SetEffortParams,
    SetModeParams, SetModelParams, SubmitParams, SubmitResult, features,
};
use harw_protocol::{
    ApprovalRequest, Cursor, FrameEnvelope, FrameSource, PortError, SessionEvent, SessionFrame,
    SessionPort, StreamProfile, TurnEvent,
};
use harw_session_client::IdempotencyKeys;
use harw_types::{ApprovalId, ContentDigest, SessionId, TurnId};
use tokio::sync::{mpsc, oneshot};

use super::HostedConnector;
use super::replay::Replay;

const ACTION_QUEUE: usize = 16;
const EVENT_QUEUE: usize = 96;
const RPC_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_RECOVERY_ATTEMPTS: u32 = 6;

/// A session selection issued by this driver. Two sources can have the same
/// host-local ID without either becoming a target of the other's actions.
#[derive(Clone, Debug)]
pub(crate) struct SessionRef {
    source: Arc<()>,
    pub(crate) id: SessionId,
}

impl PartialEq for SessionRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.source, &other.source) && self.id == other.id
    }
}

impl Eq for SessionRef {}

/// The exact attachment visible when an input left the composer or modal.
#[derive(Clone, Debug)]
pub(crate) struct AttachmentRef {
    pub(crate) session: SessionRef,
    view: Arc<()>,
}

impl AttachmentRef {
    fn new(session: SessionRef) -> Self {
        Self {
            session,
            view: Arc::new(()),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Action {
    Discover,
    Attach(SessionRef),
    New(Option<String>),
    Submit(AttachmentRef, Cursor, String),
    Interrupt(AttachmentRef, TurnId),
    Approval(AttachmentRef, ApprovalRespondParams),
    Model(AttachmentRef, Option<String>),
    Mode(AttachmentRef, String),
    Effort(AttachmentRef, String),
    Resume(AttachmentRef),
    Commands(AttachmentRef),
    Command(AttachmentRef, String),
    Reconnect,
}

pub(crate) struct Attached {
    pub(crate) reference: AttachmentRef,
    pub(crate) summary: SessionSummary,
    pub(crate) caps: ClientCaps,
    pub(crate) reset: bool,
    pub(crate) ready_head: Option<Cursor>,
}

pub(crate) enum DriverEvent {
    Sources(Vec<(SessionRef, SessionSummary)>),
    Attached(Attached),
    Frame(SessionRef, SessionFrame, Option<Cursor>),
    Notice(String),
    Connection(&'static str),
    Catalog(SessionRef, CatalogLive),
    ApprovalDone(SessionRef, ApprovalId),
}

pub(crate) struct Driver {
    actions: mpsc::Sender<Action>,
    pub(crate) events: mpsc::Receiver<DriverEvent>,
    worker: tokio::task::JoinHandle<()>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Driver {
    pub(crate) fn start(source: Arc<dyn HostedConnector>, initial: Option<String>) -> Self {
        let (actions, inbox) = mpsc::channel(ACTION_QUEUE);
        let (updates, events) = mpsc::channel(EVENT_QUEUE);
        let (shutdown, quit) = oneshot::channel();
        let worker = tokio::spawn(RemoteSessionOps::new(source, updates).run(initial, inbox, quit));
        Self {
            actions,
            events,
            worker,
            shutdown: Some(shutdown),
        }
    }

    pub(crate) fn send(&self, action: Action) -> Result<(), Action> {
        self.actions
            .try_send(action)
            .map_err(mpsc::error::TrySendError::into_inner)
    }

    pub(crate) async fn finish(&mut self) {
        if self
            .shutdown
            .take()
            .is_some_and(|shutdown| shutdown.send(()).is_ok())
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut self.worker).await;
        }
        self.worker.abort();
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

struct Connected {
    port: Arc<dyn SessionPort>,
    hello: HelloAck,
}

struct Selection {
    reference: AttachmentRef,
    replay: Replay,
    caps: ClientCaps,
    state: HostedState,
    active: Option<TurnId>,
    approvals: BTreeMap<String, ApprovalRequest>,
    frames: Option<Box<dyn FrameSource>>,
}

struct RemoteSessionOps {
    source: Arc<dyn HostedConnector>,
    scope: Arc<()>,
    updates: mpsc::Sender<DriverEvent>,
    connection: Option<Connected>,
    selected: Option<Selection>,
    keys: IdempotencyKeys,
    initial: Option<String>,
    attempts: u32,
    recover_at: Option<tokio::time::Instant>,
    revoked: bool,
}

async fn call<T>(future: harw_protocol::PortFuture<'_, T>) -> Result<T, PortError> {
    tokio::time::timeout(RPC_TIMEOUT, future)
        .await
        .map_err(|_| PortError::Transport("remote request deadline elapsed".into()))?
}

impl RemoteSessionOps {
    fn new(source: Arc<dyn HostedConnector>, updates: mpsc::Sender<DriverEvent>) -> Self {
        Self {
            source,
            scope: Arc::new(()),
            updates,
            connection: None,
            selected: None,
            keys: IdempotencyKeys::new("harw-tui"),
            initial: None,
            attempts: 0,
            recover_at: None,
            revoked: false,
        }
    }

    fn reference(&self, id: SessionId) -> SessionRef {
        SessionRef {
            source: Arc::clone(&self.scope),
            id,
        }
    }

    fn emit(&self, event: DriverEvent) -> impl Future<Output = ()> + Send + 'static {
        let updates = self.updates.clone();
        async move {
            let _ = updates.send(event).await;
        }
    }

    fn notice(&self, text: impl Into<String>) -> impl Future<Output = ()> + Send + 'static {
        self.emit(DriverEvent::Notice(text.into()))
    }

    async fn run(
        mut self,
        initial: Option<String>,
        mut actions: mpsc::Receiver<Action>,
        mut quit: oneshot::Receiver<()>,
    ) {
        self.initial = initial;
        self.recover_at = Some(tokio::time::Instant::now());
        // Revoke an existing attachment when its enrolled source changes.
        let mut verify = tokio::time::interval(Duration::from_secs(2));
        verify.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let frame = async {
                match self
                    .selected
                    .as_mut()
                    .and_then(|selected| selected.frames.as_mut())
                {
                    Some(frames) => frames.next().await,
                    None => std::future::pending().await,
                }
            };
            let recover_at = self.recover_at;
            let wake = async move {
                match recover_at {
                    Some(when) => tokio::time::sleep_until(when).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = &mut quit => break,
                _ = verify.tick() => {
                    if self.connection.is_some() && self.source.verify().is_err() {
                        self.revoke().await;
                    }
                }
                () = wake => self.redial().await,
                action = actions.recv() => match action {
                    None => break,
                    Some(action) => self.on_action(action).await,
                },
                item = frame => match item {
                    Ok(Some(item)) => self.on_frame(item).await,
                    Ok(None) => self.lost(Duration::ZERO).await,
                    Err(error) => self.on_stream_error(error).await,
                },
            }
        }
        self.detach_selected().await;
    }

    fn current(&self, target: &AttachmentRef) -> Result<&Selection, PortError> {
        let selected = self
            .selected
            .as_ref()
            .filter(|selected| {
                selected.reference.session == target.session
                    && Arc::ptr_eq(&selected.reference.view, &target.view)
            })
            .ok_or_else(|| PortError::Denied("the selected session changed".into()))?;
        if selected.frames.is_none() {
            return Err(PortError::Denied(
                "the hosted session is disconnected".into(),
            ));
        }
        Ok(selected)
    }

    fn port(&self) -> Result<Arc<dyn SessionPort>, PortError> {
        if self.revoked {
            return Err(PortError::Revoked);
        }
        self.source.verify()?;
        self.connection
            .as_ref()
            .map(|connection| Arc::clone(&connection.port))
            .ok_or_else(|| PortError::Denied("the pinned host is disconnected".into()))
    }

    async fn detach_selected(&mut self) {
        if let (Some(connection), Some(mut session)) = (&self.connection, self.selected.take()) {
            session.frames = None;
            let _ = call(connection.port.detach(session.reference.session.id)).await;
        }
    }

    async fn revoke(&mut self) {
        self.revoked = true;
        self.connection = None;
        self.recover_at = None;
        if let Some(selected) = self.selected.as_mut() {
            selected.frames = None;
        }
        self.emit(DriverEvent::Connection("access revoked")).await;
        self.notice("The selected source is no longer authorized. Re-enroll it before opening a new attachment.").await;
    }

    async fn on_stream_error(&mut self, error: PortError) {
        match error {
            PortError::Transport(_) => self.lost(Duration::ZERO).await,
            PortError::Revoked | PortError::Denied(_) => self.revoke().await,
            other => {
                self.connection = None;
                self.recover_at = None;
                if let Some(selected) = self.selected.as_mut() {
                    selected.frames = None;
                }
                self.emit(DriverEvent::Connection("disconnected")).await;
                self.notice(other.to_string()).await;
            }
        }
    }

    async fn lost(&mut self, minimum_delay: Duration) {
        self.connection = None;
        if let Some(selected) = self.selected.as_mut() {
            selected.frames = None;
            selected.approvals.clear();
        }
        if self.attempts >= MAX_RECOVERY_ATTEMPTS {
            self.recover_at = None;
            self.emit(DriverEvent::Connection("disconnected; use /reconnect"))
                .await;
            return;
        }
        let retry = Duration::from_millis(250 << self.attempts);
        self.attempts += 1;
        self.recover_at = Some(tokio::time::Instant::now() + retry.max(minimum_delay));
        self.emit(DriverEvent::Connection("reconnecting to the pinned host"))
            .await;
    }

    async fn redial(&mut self) {
        self.recover_at = None;
        let result = async {
            self.source.verify()?;
            let port = self.source.connect().await?;
            self.source.verify()?;
            let hello = call(port.hello(HelloParams {
                client_label: "harw attach".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: Vec::new(),
                requested_caps: None,
            }))
            .await?;
            if !hello.granted.observe {
                return Err(PortError::Denied(
                    "the source did not grant observation".into(),
                ));
            }
            Ok(Connected { port, hello })
        }
        .await;
        match result {
            Ok(connection) => self.connection = Some(connection),
            Err(error) => {
                self.on_stream_error(error).await;
                return;
            }
        }
        let result =
            if let Some(reference) = self.selected.as_ref().map(|s| s.reference.session.clone()) {
                self.open(reference, true, None).await
            } else {
                self.discover(true).await
            };
        match result {
            Ok(()) => self.emit(DriverEvent::Connection("connected")).await,
            Err(PortError::Transport(_)) => self.lost(Duration::ZERO).await,
            Err(PortError::Revoked) => self.revoke().await,
            Err(error) => {
                self.emit(DriverEvent::Connection("connected")).await;
                self.notice(error.to_string()).await;
            }
        }
    }

    async fn discover(&mut self, initial: bool) -> Result<(), PortError> {
        let sessions = call(self.port()?.list()).await?;
        if initial && let Some(query) = self.initial.take() {
            let exact = sessions.iter().find(|row| row.session_id.as_str() == query);
            let mut matching = sessions
                .iter()
                .filter(|row| row.session_id.as_str().starts_with(&query));
            let unique = matching.next().filter(|_| matching.next().is_none());
            if let Some(row) = exact.or(unique) {
                return self
                    .open(self.reference(row.session_id.clone()), false, None)
                    .await;
            }
            self.notice(
                "No unique session matches the requested ID. Choose a session from this worker.",
            )
            .await;
        }
        self.emit(DriverEvent::Sources(
            sessions
                .into_iter()
                .map(|row| (self.reference(row.session_id.clone()), row))
                .collect(),
        ))
        .await;
        Ok(())
    }

    async fn open(
        &mut self,
        reference: SessionRef,
        resume: bool,
        from: Option<Cursor>,
    ) -> Result<(), PortError> {
        if !Arc::ptr_eq(&reference.source, &self.scope) {
            return Err(PortError::Denied(
                "session belongs to a different source".into(),
            ));
        }
        let port = self.port()?;
        let connection = self
            .connection
            .as_ref()
            .ok_or_else(|| PortError::Transport("missing connection".into()))?;
        let epoch = connection.hello.host_epoch;
        let same = self
            .selected
            .as_ref()
            .is_some_and(|s| s.reference.session == reference);
        let from = if resume && same {
            let recorded = self.selected.as_ref().and_then(|s| s.replay.resume(epoch));
            match (recorded, from) {
                (Some(cursor), Some(limit)) => Some(cursor.min(limit)),
                (cursor, _) => cursor,
            }
        } else {
            None
        };
        let (ack, frames) = call(port.attach(AttachParams {
            session_id: reference.id.clone(),
            from,
            profile: StreamProfile::Full,
            tail_items: DEFAULT_TAIL_ITEMS,
        }))
        .await?;
        if ack.session.session_id != reference.id
            || ack.host_epoch != epoch
            || !ack.granted.observe
            || !ack.granted.is_within(connection.hello.granted)
            || ack.replay_from.generation != ack.head.generation
            || ack.replay_from.is_durably_ahead_of(&ack.head)
        {
            return Err(PortError::Protocol(
                "attachment does not match the pinned connection".into(),
            ));
        }
        let AttachAck {
            session,
            head,
            replay_from,
            granted,
            ..
        } = ack;
        // A fresh tail replaces the displayed transcript. A resume keeps the
        // previous per-cursor identities so repeats at the boundary are safe.
        let mut reset = from.is_none();
        let attachment = AttachmentRef::new(reference);
        if same {
            let selected = self
                .selected
                .as_mut()
                .ok_or_else(|| PortError::Protocol("session selection disappeared".into()))?;
            if reset {
                selected.replay = Replay::new(epoch, head, replay_from);
            } else {
                reset = selected.replay.reattached(epoch, head, replay_from);
            }
            selected.frames = Some(frames);
            selected.reference = attachment.clone();
            selected.approvals.clear();
            selected.caps = granted;
            selected.state = session.state.clone();
            if reset
                || !matches!(
                    session.state,
                    HostedState::Running
                        | HostedState::WaitingForApproval
                        | HostedState::WaitingForChild
                )
            {
                selected.active = None;
            }
        } else {
            // Commit the new selection after its attach succeeds. Releasing the
            // old subscription never cancels the worker's turn.
            self.detach_selected().await;
            self.selected = Some(Selection {
                reference: attachment.clone(),
                replay: Replay::new(epoch, head, replay_from),
                caps: granted,
                state: session.state.clone(),
                active: None,
                approvals: BTreeMap::new(),
                frames: Some(frames),
            });
        }
        let ready_head = self
            .selected
            .as_ref()
            .and_then(|selected| selected.replay.expect_head());
        self.emit(DriverEvent::Attached(Attached {
            reference: attachment,
            summary: session,
            caps: granted,
            reset,
            ready_head,
        }))
        .await;
        Ok(())
    }

    async fn on_frame(&mut self, item: FrameEnvelope) {
        let Some(selected) = self.selected.as_mut() else {
            return;
        };
        if item.session_id != selected.reference.session.id {
            self.on_stream_error(PortError::Protocol("foreign session frame".into()))
                .await;
            return;
        }
        let reference = selected.reference.session.clone();
        match &item.frame {
            SessionFrame::Revoked => {
                self.revoke().await;
                return;
            }
            SessionFrame::HostDraining { retry_after_ms } => {
                self.lost(Duration::from_millis((*retry_after_ms).min(30_000)))
                    .await;
                return;
            }
            SessionFrame::Lagged { resume_from } => {
                if self.attempts >= MAX_RECOVERY_ATTEMPTS {
                    self.lost(Duration::ZERO).await;
                    return;
                }
                self.attempts += 1;
                if let Err(error) = self.open(reference, true, Some(*resume_from)).await {
                    self.on_stream_error(error).await;
                }
                return;
            }
            SessionFrame::Resync { .. }
                if item.cursor.generation == selected.replay.generation() =>
            {
                // The attach response already selected the new replay boundary.
                self.emit(DriverEvent::Frame(reference, item.frame, None))
                    .await;
                return;
            }
            _ => {}
        }
        if item.cursor.generation != selected.replay.generation() {
            if item.cursor.generation > selected.replay.generation()
                && let Err(error) = self.open(reference, false, None).await
            {
                self.on_stream_error(error).await;
            }
            return;
        }
        let ordered = matches!(
            &item.frame,
            SessionFrame::Turn(_) | SessionFrame::Child { .. }
        );
        if ordered {
            let Ok(bytes) = serde_json::to_vec(&item.frame) else {
                return;
            };
            let identity = ContentDigest::of(&bytes).to_string();
            if !selected.replay.accept(item.cursor, &identity) {
                return;
            }
            self.attempts = 0;
        }
        match &item.frame {
            SessionFrame::Turn(TurnEvent::TurnStarted { turn_id, .. })
            | SessionFrame::Snapshot { turn_id, .. } => {
                selected.active = Some(turn_id.clone());
                selected.state = HostedState::Running;
            }
            SessionFrame::Turn(
                TurnEvent::TurnCompleted { turn_id, .. }
                | TurnEvent::TurnAborted { turn_id }
                | TurnEvent::TurnFailed { turn_id, .. },
            ) if selected.active.as_ref() == Some(turn_id) => {
                selected.active = None;
                selected.state = HostedState::Idle;
            }
            SessionFrame::ApprovalRequested(request) => {
                selected
                    .approvals
                    .insert(request.id.as_str().to_owned(), request.clone());
            }
            SessionFrame::ApprovalResolved { request_id, .. } => {
                selected.approvals.remove(request_id.as_str());
            }
            SessionFrame::Session(SessionEvent::SessionClosed { .. }) => {
                selected.active = None;
                selected.approvals.clear();
                selected.caps = ClientCaps::OBSERVE;
                selected.state = HostedState::Closed;
                selected.frames = None;
            }
            _ => {}
        }
        // Control frames can report a live ring head before the corresponding
        // deltas are delivered. A durable checkpoint can advance only the
        // durable portion of the resume position.
        let position = if ordered || matches!(&item.frame, SessionFrame::Snapshot { .. }) {
            item.cursor
        } else {
            Cursor {
                live: 0,
                ..item.cursor
            }
        };
        selected.replay.delivered(position);
        let ready_head = selected.replay.expect_head();
        self.emit(DriverEvent::Frame(reference, item.frame, ready_head))
            .await;
    }

    async fn on_action(&mut self, action: Action) {
        if matches!(action, Action::Reconnect) {
            if self.revoked {
                self.notice("This source was revoked. Start a new attachment after re-enrollment.")
                    .await;
            } else if self.connection.is_some() {
                self.notice("Already connected to the selected source.")
                    .await;
            } else {
                self.attempts = 0;
                self.recover_at = Some(tokio::time::Instant::now());
            }
            return;
        }
        let result = self.perform(action).await;
        if let Err(error) = result {
            self.notice(error.to_string()).await;
            match error {
                PortError::Transport(_) => self.lost(Duration::ZERO).await,
                PortError::Revoked => self.revoke().await,
                _ => {}
            }
        }
    }

    async fn perform(&mut self, action: Action) -> Result<(), PortError> {
        let port = self.port()?;
        match action {
            Action::Discover => self.discover(false).await?,
            Action::Attach(reference) => self.open(reference, false, None).await?,
            Action::New(title) => {
                if !self
                    .connection
                    .as_ref()
                    .is_some_and(|connection| connection.hello.granted.steer)
                {
                    return Err(PortError::Denied(
                        "the host did not grant session creation".into(),
                    ));
                }
                let result = call(port.create(CreateParams {
                    title,
                    ..Default::default()
                }))
                .await;
                let row = self.mutation(result, "Create", None).await?;
                let reference = self.reference(row.session_id.clone());
                if let Err(error) = self.open(reference, false, None).await {
                    self.notice(format!(
                        "Created session {}. Use /sessions to open it after connection recovery.",
                        row.session_id.as_str()
                    ))
                    .await;
                    return Err(error);
                }
            }
            Action::Submit(reference, expect_head, text) => {
                let selected = self.current(&reference)?;
                let now = jiff::Timestamp::now();
                if !selected.caps.steer
                    || selected
                        .approvals
                        .values()
                        .any(|request| !request.is_expired(now))
                {
                    return Err(PortError::Denied("steering is unavailable while an approval is pending or the attachment is observe-only".into()));
                }
                if selected.replay.expect_head().is_none_or(|head| {
                    head.is_durably_ahead_of(&expect_head)
                        || head.generation != expect_head.generation
                }) {
                    return Err(PortError::Busy(
                        "the hosted transcript advanced; review it before submitting".into(),
                    ));
                }
                let client_msg_id = self.keys.next_key();
                let result = call(port.submit(SubmitParams {
                    session_id: reference.session.id,
                    text,
                    expect_head,
                    client_msg_id: client_msg_id.clone(),
                    force: false,
                    images: Vec::new(),
                    files: Vec::new(),
                    rewind_before: None,
                }))
                .await;
                match self
                    .mutation(result, "Submit", Some(&client_msg_id))
                    .await?
                {
                    SubmitResult::Accepted { position } if position > 0 => {
                        self.notice(format!("Queued at position {position}.")).await
                    }
                    SubmitResult::Accepted { .. } => {}
                    SubmitResult::Stale { .. } => {
                        self.notice("Session advanced. Review the new output before sending again.")
                            .await
                    }
                    SubmitResult::QueueFull => self.notice("The worker's queue is full.").await,
                    SubmitResult::Denied { reason } => self.notice(reason).await,
                }
            }
            Action::Interrupt(reference, turn_id) => {
                let selected = self.current(&reference)?;
                let exact = self.connection.as_ref().is_some_and(|connection| {
                    connection
                        .hello
                        .features
                        .iter()
                        .any(|feature| feature == features::EXACT_TURN_INTERRUPT_V1)
                });
                if !exact || !selected.caps.steer || selected.active.as_ref() != Some(&turn_id) {
                    return Err(PortError::Denied(
                        "exact interrupt is unavailable for that turn".into(),
                    ));
                }
                let result = call(port.interrupt(InterruptParams {
                    session_id: reference.session.id,
                    turn_id: Some(turn_id),
                }))
                .await;
                self.mutation(result, "Interrupt", None).await?;
            }
            Action::Approval(reference, params) => {
                let selected = self.current(&reference)?;
                let approval =
                    selected
                        .approvals
                        .get(params.request_id.as_str())
                        .filter(|request| {
                            !request.is_expired(jiff::Timestamp::now())
                                && request.decisions.contains(&params.decision)
                        });
                if !selected.caps.approve || approval.is_none() {
                    return Err(PortError::Denied(
                        "that approval is no longer available on this attachment".into(),
                    ));
                }
                let id = params.request_id.clone();
                let result = call(port.respond(params)).await;
                match self.mutation(result, "Approval", Some(id.as_str())).await? {
                    RespondResult::Resolved
                    | RespondResult::AlreadyResolved { .. }
                    | RespondResult::Expired => {
                        if let Some(selected) = self.selected.as_mut() {
                            selected.approvals.remove(id.as_str());
                        }
                        self.emit(DriverEvent::ApprovalDone(reference.session, id))
                            .await;
                    }
                    RespondResult::Denied { reason } => self.notice(reason).await,
                }
            }
            Action::Model(reference, model) => {
                let selected = self.current(&reference)?;
                if let Some(model) = model {
                    require_control(selected)?;
                    let result = call(port.set_model(SetModelParams {
                        session_id: reference.session.id.clone(),
                        model,
                    }))
                    .await;
                    self.mutation(result, "Model change", None).await?;
                }
                let catalog = call(port.catalog_get(CatalogGetParams {
                    session_id: Some(reference.session.id.clone()),
                }))
                .await?;
                self.notice(format!(
                    "Available models: {}",
                    catalog
                        .models
                        .iter()
                        .map(|model| model.key.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .await;
                self.emit(DriverEvent::Catalog(reference.session, catalog.live))
                    .await;
            }
            Action::Mode(reference, mode) => {
                require_control(self.current(&reference)?)?;
                let result = call(port.set_mode(SetModeParams {
                    session_id: reference.session.id,
                    mode,
                }))
                .await;
                self.mutation(result, "Mode change", None).await?;
            }
            Action::Effort(reference, effort) => {
                require_control(self.current(&reference)?)?;
                let result = call(port.set_effort(SetEffortParams {
                    session_id: reference.session.id,
                    effort,
                }))
                .await;
                self.mutation(result, "Effort change", None).await?;
            }
            Action::Resume(reference) => {
                if !self.current(&reference)?.caps.steer {
                    return Err(PortError::Denied("observe-only attachment".into()));
                }
                let result = call(port.resume(reference.session.id)).await;
                self.mutation(result, "Resume", None).await?;
            }
            Action::Commands(reference) => {
                let _ = self.current(&reference)?;
                let entries = call(port.commands_list(CommandsListParams {
                    session_id: Some(reference.session.id),
                }))
                .await?;
                for command in entries
                    .commands
                    .into_iter()
                    .filter(|entry| entry.remote && entry.available)
                {
                    self.notice(format!("/{} — {}", command.name, command.summary))
                        .await;
                }
            }
            Action::Command(reference, line) => {
                let _ = self.current(&reference)?;
                if line.len() > MAX_COMMAND_LINE_BYTES {
                    return Err(PortError::Denied(
                        "the command exceeds the hosted command limit".into(),
                    ));
                }
                let entries = call(port.commands_list(CommandsListParams {
                    session_id: Some(reference.session.id.clone()),
                }))
                .await?;
                if !entries
                    .commands
                    .iter()
                    .any(|entry| allowed_command(entry, &line))
                {
                    return Err(PortError::Denied(
                        "the worker has no available remote command for this action".into(),
                    ));
                }
                // Recheck local enrollment before the effect, after discovery.
                let _ = self.port()?;
                let client_msg_id = self.keys.next_key();
                let result = call(port.command_run(CommandRunParams {
                    session_id: Some(reference.session.id),
                    line,
                    client_msg_id: client_msg_id.clone(),
                }))
                .await;
                let result = self
                    .mutation(result, "Command", Some(&client_msg_id))
                    .await?;
                if result.effect == CommandEffect::StepupRequired {
                    self.notice("This action requires confirmation on a client that supports the host's step-up challenge.").await;
                } else {
                    self.notice(result.text).await;
                }
            }
            Action::Reconnect => {}
        }
        Ok(())
    }

    async fn mutation<T>(
        &mut self,
        result: Result<T, PortError>,
        effect: &str,
        request_id: Option<&str>,
    ) -> Result<T, PortError> {
        if matches!(&result, Err(PortError::Transport(_))) {
            let receipt = request_id
                .map(|id| format!(" (request {id})"))
                .unwrap_or_default();
            self.notice(format!("{effect} outcome unknown{receipt}. Review the selected worker before making another request.")).await;
        }
        result
    }
}

fn require_control(selected: &Selection) -> Result<(), PortError> {
    if selected.caps.control {
        Ok(())
    } else {
        Err(PortError::Denied("session control was not granted".into()))
    }
}

fn allowed_command(entry: &CommandEntry, raw: &str) -> bool {
    let Some(command) = raw
        .strip_prefix('/')
        .and_then(|line| line.split_whitespace().next())
    else {
        return false;
    };
    entry.remote
        && entry.available
        && (entry.name.eq_ignore_ascii_case(command)
            || entry
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(command)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_host_local_ids_from_different_drivers_are_different_targets() {
        let id = SessionId::new();
        let reference = SessionRef {
            source: Arc::new(()),
            id: id.clone(),
        };
        let other = SessionRef {
            source: Arc::new(()),
            id,
        };
        assert_eq!(reference, reference.clone());
        assert_ne!(reference, other);
    }

    #[test]
    fn local_escape_and_unavailable_commands_are_never_dispatched() {
        let mut allowed = CommandEntry {
            name: "status".into(),
            aliases: vec!["st".into()],
            summary: String::new(),
            usage: String::new(),
            domain: "session".into(),
            permission: harw_types::PermissionTier::Observer,
            busy: "immediate".into(),
            origin: harw_protocol::session_wire::CommandOrigin::Operation,
            remote: true,
            available: true,
            reason: None,
            reason_code: None,
            subcommands: Vec::new(),
        };
        assert!(allowed_command(&allowed, "/st"));
        assert!(!allowed_command(&allowed, "!status"));
        assert!(!allowed_command(&allowed, "/status-other"));
        allowed.available = false;
        assert!(!allowed_command(&allowed, "/status"));
        allowed.available = true;
        allowed.remote = false;
        assert!(!allowed_command(&allowed, "/status"));
    }
}

#[cfg(test)]
#[path = "driver/tests.rs"]
mod session_port_tests;

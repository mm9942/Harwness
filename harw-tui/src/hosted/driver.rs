//! Source-scoped SessionPort effects. The viewport consumes one ordered queue.

mod plan_status;
mod response;

pub(crate) use plan_status::PlanSnapshot;

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use harw_protocol::agent_tree::AgentGraphParams;
use harw_protocol::device_access;
use harw_protocol::items::{ContentPart, TurnItem};
use harw_protocol::session_wire::{
    AgentsListParams, ApprovalRespondParams, AttachAck, AttachParams, CatalogGetParams,
    CatalogLive, ClientCaps, CommandEffect, CommandEntry, CommandRunParams, CommandRunResult,
    CommandsListParams, ConfigEntry, ConfigGetParams, ConfigResetParams, ConfigSetParams,
    CreateInParams, CreateParams, DEFAULT_TAIL_ITEMS, DISPLAYED_FORK_MAX_ROWS, DisplayedForkRoleV1,
    DisplayedForkRowV1, DisplayedForkV1, ForkFrom, HelloAck, HelloParams, HistoryParams,
    HostedState, InterruptParams, MAX_COMMAND_LINE_BYTES, ProjectsParams, RenameParams,
    RespondResult, SESSION_WIRE_MINOR, SessionSummary, SetEffortParams, SetModeParams,
    SetModelParams, ShareMode, StepUpCancelParams, StepUpChallenge, StepUpConfirmParams,
    SubmitImage, SubmitParams, SubmitResult, displayed_fork_body_with_files_v1, features,
};
use harw_protocol::{
    ApprovalRequest, Cursor, FrameEnvelope, FrameSource, PortError, SessionEvent, SessionFrame,
    SessionPort, StreamProfile, TurnEvent,
};
use harw_session_client::{AttachmentGrants, IdempotencyKeys};
use harw_types::{ApprovalId, ContentDigest, ItemId, SessionId, TurnId};
use tokio::sync::{mpsc, oneshot};

use super::replay::Replay;
use super::{ConnectionRenewal, HostedConnection, HostedConnector};
use crate::app::access_prompt::AccessSource;
use crate::app::hosted::agents::AgentsAnswer;
use crate::app::hosted::attachments::{
    Outcome, SaveTarget, ShownAttachment, StepResult, Transfer, TransferNote,
};
use crate::app::hosted::projects::ProjectPort;
use crate::app::hosted::rights::{RightsNote, RightsRequest};
use crate::app::hosted::session_commands::SessionNote;
use crate::app::hosted::stepup::{ControlNote, SettingsRequest};
use crate::export::{PageStep, TranscriptFault, TranscriptPages};
use crate::mention::OpenedMention;

const ACTION_QUEUE: usize = 16;
const EVENT_QUEUE: usize = 96;
const RPC_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_RECOVERY_ATTEMPTS: u32 = 6;
/// Frames of one transcript page. A refused page is asked for again smaller.
const HISTORY_PAGE: u32 = 32;

#[derive(Clone, Debug)]
pub(crate) struct Visit(Arc<()>);

impl Visit {
    pub(crate) fn new() -> Self {
        Self(Arc::new(()))
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// A session selection issued by this driver. Two sources can have the same
/// host-local ID without either becoming a target of the other's actions.
#[derive(Clone, Debug)]
pub(crate) struct SessionRef {
    source: Visit,
    pub(crate) id: SessionId,
}

impl PartialEq for SessionRef {
    fn eq(&self, other: &Self) -> bool {
        self.source.same(&other.source) && self.id == other.id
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
    pub(crate) fn belongs_to(&self, visit: &Visit) -> bool {
        self.session.source.same(visit)
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.session == other.session && Arc::ptr_eq(&self.view, &other.view)
    }

    #[cfg(test)]
    pub(crate) fn for_test(source: Visit, id: SessionId) -> Self {
        Self::new(SessionRef { source, id })
    }

    fn new(session: SessionRef) -> Self {
        Self {
            session,
            view: Arc::new(()),
        }
    }
}

pub(crate) enum Action {
    Discover,
    Workers,
    Switch(Arc<dyn HostedConnector>),
    Receipts,
    Review(String),
    Attach(SessionRef),
    New(Option<String>),
    /// Open the first chat of a project, by the key the server returned.
    ProjectChat(String, Option<SessionId>),
    Submit(AttachmentRef, Cursor, String),
    /// Upload the files first, then submit the text with them once.
    SubmitFiles(AttachmentRef, Cursor, String, Vec<OpenedMention>),
    CancelTransfer,
    SaveAttachment(AttachmentRef, ShownAttachment, SaveTarget),
    Interrupt(AttachmentRef, TurnId),
    Approval(AttachmentRef, ApprovalRespondParams, ContentDigest),
    Model(AttachmentRef, Option<String>),
    Mode(AttachmentRef, String),
    Effort(AttachmentRef, String),
    Resume(AttachmentRef),
    PlanStatus(AttachmentRef, Cursor, std::sync::Weak<()>),
    /// Read the agents and jobs of the chat, unless this revision still holds.
    /// Replaces an unanswered read.
    AgentGraph(AttachmentRef, Option<String>, std::sync::Weak<()>),
    Commands(AttachmentRef),
    Command(AttachmentRef, String),
    /// Read or change settings; `None` is a line this client cannot read. The
    /// line as typed goes to a host that serves them only as a command.
    Settings(AttachmentRef, Option<SettingsRequest>, String),
    /// Confirm or cancel the parked change with this ID, at most once.
    StepUpConfirm(AttachmentRef, String),
    StepUpCancel(AttachmentRef, String),
    Rename(AttachmentRef, String),
    /// Copy the chat, or only what lies before this own message.
    Fork(AttachmentRef, Option<ItemId>),
    /// Read the complete transcript for an export.
    ReadTranscript(AttachmentRef),
    Reconnect,
}

pub(crate) struct Attached {
    pub(crate) reference: AttachmentRef,
    pub(crate) summary: SessionSummary,
    pub(crate) caps: ClientCaps,
    pub(crate) reset: bool,
    pub(crate) ready_head: Option<Cursor>,
    pub(crate) status_head: Cursor,
}

pub(crate) enum DriverEvent {
    Sources(Vec<(SessionRef, SessionSummary)>),
    Workers(Vec<Arc<dyn HostedConnector>>),
    Switched(Visit, Arc<dyn HostedConnector>),
    SwitchRefused(String),
    Attached(Attached),
    // Keep the accepted event's own cursor and attachment. The optional
    // submit head can lag behind a live event or be absent during catch-up.
    Frame(AttachmentRef, FrameEnvelope, Option<Cursor>),
    Notice(String),
    Connection(&'static str),
    Catalog(SessionRef, CatalogLive),
    PlanStatus(std::sync::Weak<()>, Option<Box<PlanSnapshot>>),
    /// The answer to [`Action::AgentGraph`]. None comes when the connection or
    /// the selection ends first.
    AgentGraph(std::sync::Weak<()>, AgentsAnswer),
    ApprovalDone(AttachmentRef, ApprovalId),
    ApprovalRefused(AttachmentRef, ApprovalId),
    /// The host definitely did not take this draft (the complete original
    /// text). Never sent for an accepted submission or an uncertain outcome.
    SubmitRefused(AttachmentRef, String),
    /// Progress and end of an upload or save, for the View to translate.
    Transfer(SessionRef, TransferNote),
    /// About a rename, a fork or reading the transcript.
    Session(SessionNote),
    /// The host confirmed this title.
    Renamed(SessionRef, String),
    /// The complete transcript for an export, or why there is none. Every
    /// [`Action::ReadTranscript`] ends with exactly one of these.
    Transcript(SessionRef, Result<Vec<TurnItem>, SessionNote>),
    /// The host parked a change and waits for its confirmation.
    StepUp(AttachmentRef, Box<StepUpChallenge>),
    Settings(SessionRef, Vec<ConfigEntry>),
    /// About the model, the settings or a confirmation.
    Control(ControlNote),
    /// About the temporary rights of this chat.
    Rights(SessionRef, RightsNote),
    /// This server began or stopped to offer the requests for device access.
    Access(Visit, Option<Arc<dyn AccessSource>>),
    /// This server began or stopped to offer project memory.
    Projects(Visit, Option<Arc<ProjectPort>>),
}

pub(crate) struct Driver {
    actions: mpsc::Sender<(Visit, Action)>,
    pub(crate) initial_visit: Visit,
    pub(crate) events: mpsc::Receiver<DriverEvent>,
    worker: tokio::task::JoinHandle<()>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Driver {
    pub(crate) fn start(source: Arc<dyn HostedConnector>, initial: Option<String>) -> Self {
        let (actions, inbox) = mpsc::channel(ACTION_QUEUE);
        let (updates, events) = mpsc::channel(EVENT_QUEUE);
        let (shutdown, quit) = oneshot::channel();
        let initial_visit = Visit::new();
        let worker = tokio::spawn(
            RemoteSessionOps::new(source, initial_visit.clone(), updates).run(initial, inbox, quit),
        );
        Self {
            actions,
            initial_visit,
            events,
            worker,
            shutdown: Some(shutdown),
        }
    }

    pub(crate) fn send(&self, visit: &Visit, action: Action) -> Result<(), Action> {
        self.actions
            .try_send((visit.clone(), action))
            .map_err(|error| error.into_inner().1)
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
    plan_status_offered: bool,
    renewal: Option<Arc<dyn ConnectionRenewal>>,
}

type Dial = harw_protocol::PortFuture<'static, Connected>;

struct Selection {
    reference: AttachmentRef,
    replay: Replay,
    // The full observed head includes live coordinates. It never advances
    // the durable submit checkpoint or the reconnect position.
    status_head: Cursor,
    caps: ClientCaps,
    state: HostedState,
    active: Option<TurnId>,
    approvals: BTreeMap<String, ApprovalRequest>,
    frames: Option<Box<dyn FrameSource>>,
}

impl Selection {
    fn is_idle(&self) -> bool {
        self.active.is_none() && matches!(self.state, HostedState::Idle | HostedState::Interrupted)
    }

    /// The durable part of the observed head.
    fn durable_head(&self) -> Cursor {
        Cursor {
            live: 0,
            ..self.status_head
        }
    }
}

/// A prompt with what it attaches.
struct Prompt {
    expect_head: Cursor,
    text: String,
    images: Vec<SubmitImage>,
    files: Vec<String>,
}

/// The one running upload or save. It is bound to the session: every `open`
/// issues a new [`AttachmentRef`], also for a renewal.
struct Running {
    session: SessionRef,
    transfer: Transfer,
    /// The message an upload belongs to, exactly as it left the composer.
    draft: Option<(AttachmentRef, Cursor, String)>,
}

type HistoryStep = harw_protocol::PortFuture<'static, Vec<FrameEnvelope>>;

/// What a complete transcript is read for.
enum Purpose {
    Export,
    Fork(Option<ItemId>),
}

/// The one running walk through a transcript, bound to the session like a
/// transfer. A read has no effect, so any page can be asked for again.
struct Reading {
    session: SessionRef,
    purpose: Purpose,
    /// Durable head at the start.
    head: Cursor,
    pages: TranscriptPages,
    /// The walk is complete; the newest frame is asked for once more.
    verifying: bool,
    limit: u32,
    /// The pending request. It stays here until it answers.
    step: HistoryStep,
}

impl Reading {
    /// Sends the current request on `port`, again if it was sent before.
    fn ask(&mut self, port: Arc<dyn SessionPort>) {
        let params = HistoryParams {
            session_id: self.session.id.clone(),
            before: Cursor {
                durable: if self.verifying {
                    u64::MAX
                } else {
                    self.pages.before()
                },
                ..self.head
            },
            limit: if self.verifying { 1 } else { self.limit },
        };
        self.step = Box::pin(async move { call(port.history(params)).await });
    }

    /// Takes the answer to the current request; `true` when nothing is missing.
    fn take(&mut self, frames: Vec<FrameEnvelope>) -> Result<bool, TranscriptFault> {
        if self.verifying {
            return self.pages.verify(&frames).map(|()| true);
        }
        self.verifying = self.pages.page(frames)? == PageStep::Verify;
        Ok(false)
    }

    /// Halves the page: it can exceed the largest message of the peer.
    fn shrink(&mut self) -> bool {
        let smaller = !self.verifying && self.limit > 1;
        if smaller {
            self.limit /= 2;
        }
        smaller
    }
}

type AgentsRead = std::pin::Pin<Box<dyn Future<Output = AgentsAnswer> + Send>>;

/// The one unanswered read of the agents of a chat. Bound to the session like
/// [`Reading`]; it has no effect, so it can be asked again.
struct Watch {
    session: SessionRef,
    after: Option<String>,
    /// Held by the open view. Without it nobody waits for the answer.
    ticket: std::sync::Weak<()>,
    step: AgentsRead,
}

/// Asks in the form the host granted at hello. A refusal or an error is an
/// answer, never a reason to ask in the other form.
fn ask_agents(connection: &Connected, session: &SessionId, after: Option<String>) -> AgentsRead {
    let granted = |name: &str| {
        connection
            .hello
            .features
            .iter()
            .any(|feature| feature == name)
    };
    let port = Arc::clone(&connection.port);
    let session_id = session.clone();
    if granted(features::AGENT_GRAPH_V1) {
        let params = AgentGraphParams { session_id, after };
        Box::pin(async move {
            match call(port.agent_graph(params.clone())).await {
                Ok(graph) if graph.validate(&params).is_ok() => {
                    AgentsAnswer::Graph(Box::new(graph))
                }
                Ok(_) => AgentsAnswer::Failed,
                Err(error) => unread_agents(&error),
            }
        })
    } else if granted(features::OVERVIEW) {
        Box::pin(async move {
            match call(port.agents_list(AgentsListParams {})).await {
                Ok(mut list) => {
                    list.running.retain(|agent| agent.session_id == session_id);
                    AgentsAnswer::Flat(list.running)
                }
                Err(error) => unread_agents(&error),
            }
        })
    } else {
        Box::pin(std::future::ready(AgentsAnswer::Unsupported))
    }
}

fn unread_agents(error: &PortError) -> AgentsAnswer {
    match error {
        PortError::Denied(_) | PortError::NotFound | PortError::Revoked => AgentsAnswer::Refused,
        _ => AgentsAnswer::Failed,
    }
}

impl Purpose {
    fn refused(&self, session: SessionRef, note: SessionNote) -> DriverEvent {
        match self {
            Self::Export => DriverEvent::Transcript(session, Err(note)),
            Self::Fork(_) => DriverEvent::Session(note),
        }
    }
}

/// A change the host holds until it is confirmed. It is bound to the
/// connection and the attachment it was asked on and is used at most once.
struct ParkedStepUp {
    reference: AttachmentRef,
    challenge: StepUpChallenge,
}

impl ParkedStepUp {
    fn is_expired(&self) -> bool {
        self.challenge.expires_at <= jiff::Timestamp::now()
    }
}

/// The requests for device access of one source. Every call goes through the
/// connection that is open at that moment, so a renewal between a review and
/// the decision changes nothing: the host compares the digest itself.
struct AccessPort {
    source: Arc<dyn HostedConnector>,
    /// Set only while a connection is open that offers the feature.
    port: Mutex<Option<Arc<dyn SessionPort>>>,
}

impl AccessPort {
    fn new(source: Arc<dyn HostedConnector>) -> Arc<Self> {
        Arc::new(Self {
            source,
            port: Mutex::new(None),
        })
    }

    fn port(&self) -> Option<Arc<dyn SessionPort>> {
        self.port
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, port: Option<Arc<dyn SessionPort>>) {
        *self.port.lock().unwrap_or_else(PoisonError::into_inner) = port;
    }
}

impl AccessSource for AccessPort {
    fn call(
        &self,
        command: device_access::Command,
    ) -> harw_protocol::PortFuture<'_, device_access::Reply> {
        Box::pin(async move {
            self.source.verify()?;
            if command.writes() {
                self.source.verify_caller().await?;
            }
            let port = self
                .port()
                .ok_or_else(|| PortError::Transport("no open connection".into()))?;
            port.device_access(command).await
        })
    }
}

struct RemoteSessionOps {
    source: Arc<dyn HostedConnector>,
    scope: Visit,
    updates: mpsc::Sender<DriverEvent>,
    connection: Option<Connected>,
    dialing: Option<Dial>,
    /// Replacement of the live connection, dialled while that one still works.
    successor: Option<Dial>,
    selected: Option<Selection>,
    transfer: Option<Running>,
    reading: Option<Reading>,
    watching: Option<Watch>,
    stepup: Option<ParkedStepUp>,
    access: Arc<AccessPort>,
    /// What the View was told last about [`Self::access`].
    access_offered: bool,
    projects: Arc<ProjectPort>,
    projects_offered: bool,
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
    fn new(
        source: Arc<dyn HostedConnector>,
        scope: Visit,
        updates: mpsc::Sender<DriverEvent>,
    ) -> Self {
        Self {
            access: AccessPort::new(source.clone()),
            access_offered: false,
            projects: ProjectPort::new(source.clone()),
            projects_offered: false,
            source,
            scope,
            updates,
            connection: None,
            dialing: None,
            successor: None,
            selected: None,
            transfer: None,
            reading: None,
            watching: None,
            stepup: None,
            keys: IdempotencyKeys::new("harw-tui"),
            initial: None,
            attempts: 0,
            recover_at: None,
            revoked: false,
        }
    }

    fn reference(&self, id: SessionId) -> SessionRef {
        SessionRef {
            source: self.scope.clone(),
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

    fn control(&self, note: ControlNote) -> impl Future<Output = ()> + Send + 'static {
        self.emit(DriverEvent::Control(note))
    }

    async fn run(
        mut self,
        initial: Option<String>,
        mut actions: mpsc::Receiver<(Visit, Action)>,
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
            let dial = async {
                match self.dialing.as_mut() {
                    Some(dial) => dial.await,
                    None => std::future::pending().await,
                }
            };
            let renew = async {
                if self.successor.is_none() {
                    match self
                        .connection
                        .as_ref()
                        .and_then(|connection| connection.renewal.as_ref())
                    {
                        Some(renewal) => renewal.due().await,
                        None => std::future::pending().await,
                    }
                    self.successor = Some(Box::pin(connect(self.source.clone())));
                }
                match self.successor.as_mut() {
                    Some(dial) => dial.await,
                    None => std::future::pending().await,
                }
            };
            let step = async {
                match self.transfer.as_mut() {
                    Some(running) => running.transfer.next().await,
                    None => std::future::pending().await,
                }
            };
            let read = async {
                match self.reading.as_mut() {
                    Some(reading) => (&mut reading.step).await,
                    None => std::future::pending().await,
                }
            };
            let watch = async {
                match self.watching.as_mut() {
                    Some(watch) => (&mut watch.step).await,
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
                action = actions.recv() => match action {
                    None => break,
                    Some((visit, action)) if self.scope.same(&visit) => self.on_action(action).await,
                    Some((_, action)) => {
                        if let Action::Submit(reference, _, text)
                        | Action::SubmitFiles(reference, _, text, _) = action
                        {
                            self.emit(DriverEvent::SubmitRefused(reference, text)).await;
                        }
                        self.notice("The worker changed before this request could run.").await;
                    }
                },
                () = wake => {
                    self.recover_at = None;
                    self.dialing = Some(Box::pin(connect(self.source.clone())));
                },
                result = dial => {
                    self.dialing = None;
                    self.redial(result).await;
                },
                result = renew => {
                    self.successor = None;
                    self.renewed(result).await;
                },
                result = step => self.on_step(result).await,
                item = frame => match item {
                    Ok(Some(item)) => self.on_frame(item).await,
                    Ok(None) => self.lost(Duration::ZERO).await,
                    Err(error) => self.on_stream_error(error).await,
                },
                page = read => self.on_page(page).await,
                answer = watch => self.on_agents(answer).await,
            }
        }
        self.transfer = None;
        self.reading = None;
        self.watching = None;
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
        self.stepup = None;
        self.watching = None;
        if let (Some(connection), Some(mut session)) = (&self.connection, self.selected.take()) {
            session.frames = None;
            let _ = call(connection.port.detach(session.reference.session.id)).await;
        }
    }

    /// Drop the connection together with a running dial of its successor. A
    /// parked change belongs to the connection and goes with it.
    fn disconnect(&mut self) {
        self.stepup = None;
        self.watching = None;
        self.connection = None;
        self.successor = None;
        self.access.set(None);
        self.projects.set(None);
    }

    /// Sends requests for device access through the current connection, if its
    /// host granted the feature.
    fn bind_access(&self) {
        let port = self.connection.as_ref().and_then(|connection| {
            connection
                .hello
                .features
                .iter()
                .any(|feature| feature == device_access::FEATURE)
                .then(|| Arc::clone(&connection.port))
        });
        self.access.set(port);
        let projects = self.connection.as_ref().and_then(|connection| {
            harw_protocol::project_memory::negotiated(&connection.hello)
                .then(|| Arc::clone(&connection.port))
        });
        self.projects.set(projects);
    }

    /// Tells the View only about a change. The source itself survives a lost
    /// connection.
    async fn announce_access(&mut self) {
        let offered = self.access.port().is_some();
        if offered != self.access_offered {
            self.access_offered = offered;
            let source = offered.then(|| Arc::clone(&self.access) as Arc<dyn AccessSource>);
            self.emit(DriverEvent::Access(self.scope.clone(), source))
                .await;
        }
        let offered = self.projects.offered();
        if offered != self.projects_offered {
            self.projects_offered = offered;
            let port = offered.then(|| Arc::clone(&self.projects));
            self.emit(DriverEvent::Projects(self.scope.clone(), port))
                .await;
        }
    }

    /// Stop a transfer and return the message it belonged to. What the host
    /// already holds stays there, so sending again continues the upload.
    async fn end_transfer(&mut self, note: TransferNote) {
        let running = self.transfer.take();
        self.release(running, note).await;
    }

    async fn release(&mut self, running: Option<Running>, note: TransferNote) {
        let Some(Running { session, draft, .. }) = running else {
            return;
        };
        let note = match (&draft, note) {
            (None, TransferNote::Interrupted) => TransferNote::Cancelled,
            (_, note) => note,
        };
        if let Some((reference, _, text)) = draft {
            self.emit(DriverEvent::SubmitRefused(reference, text)).await;
        }
        self.emit(DriverEvent::Transfer(session, note)).await;
    }

    /// Stop reading the transcript. What was read so far is dropped.
    async fn end_reading(&mut self) {
        if let Some(reading) = self.reading.take() {
            let event = reading
                .purpose
                .refused(reading.session, SessionNote::Stopped);
            self.emit(event).await;
        }
    }

    async fn revoke(&mut self) {
        self.end_transfer(TransferNote::Interrupted).await;
        self.end_reading().await;
        self.revoked = true;
        self.dialing = None;
        self.disconnect();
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
                self.end_transfer(TransferNote::Interrupted).await;
                self.end_reading().await;
                self.disconnect();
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
        self.end_transfer(TransferNote::Interrupted).await;
        self.end_reading().await;
        self.disconnect();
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

    async fn redial(&mut self, result: Result<Connected, PortError>) {
        match result {
            Ok(connection) => {
                self.connection = Some(connection);
                self.bind_access();
            }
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
            Ok(()) => {
                self.announce_access().await;
                self.emit(DriverEvent::Connection("connected")).await;
            }
            Err(PortError::Transport(_)) => self.lost(Duration::ZERO).await,
            Err(PortError::Revoked) => self.revoke().await,
            Err(error) => {
                self.announce_access().await;
                self.emit(DriverEvent::Connection("connected")).await;
                self.notice(error.to_string()).await;
            }
        }
    }

    /// Judge the dialled successor of a connection that still works. A failed
    /// candidate is no evidence against the live connection, so its error only
    /// postpones the next attempt.
    async fn renewed(&mut self, result: Result<Connected, PortError>) {
        let Some((epoch, renewal)) = self.connection.as_ref().and_then(|connection| {
            let renewal = connection.renewal.clone()?;
            Some((connection.hello.host_epoch, renewal))
        }) else {
            return;
        };
        // A shared channel answers with the old connection when its own
        // candidate failed. A second attach there would replace the live one.
        let candidate = result.ok().filter(|next| {
            next.hello.host_epoch == epoch
                && next
                    .renewal
                    .as_ref()
                    .is_some_and(|next| next.connection() != renewal.connection())
        });
        let adopted = match candidate {
            Some(next) => self.adopt(next).await,
            None => false,
        };
        if !adopted {
            renewal.failed();
        }
    }

    /// Swap to `next` and resume the live attachment there from the last
    /// delivered cursor. Mutations are awaited inline, so none is in flight and
    /// none is repeated. Only a step of a transfer can be: staging a file is
    /// idempotent and a read has no effect, so it continues on `next` at the
    /// position the host reports. Returns `false` with everything unchanged on
    /// failure.
    async fn adopt(&mut self, next: Connected) -> bool {
        let previous = self.connection.replace(next);
        let attached = self
            .selected
            .as_ref()
            .filter(|selected| selected.frames.is_some())
            .map(|selected| selected.reference.session.clone());
        if let Some(reference) = attached
            && self.open(reference, true, None).await.is_err()
        {
            self.connection = previous;
            return false;
        }
        // The host dropped what was parked on the previous connection.
        self.stepup = None;
        self.bind_access();
        self.announce_access().await;
        let port = self
            .connection
            .as_ref()
            .map(|connection| Arc::clone(&connection.port));
        if let Some((reading, port)) = self.reading.as_mut().zip(port.clone()) {
            reading.ask(port);
        }
        if let Some((watch, connection)) = self.watching.as_mut().zip(self.connection.as_ref()) {
            watch.step = ask_agents(connection, &watch.session.id, watch.after.clone());
        }
        let outcome = self
            .transfer
            .as_mut()
            .zip(port)
            .map(|(running, port)| running.transfer.rebind(port));
        if let Some(outcome) = outcome {
            self.on_outcome(outcome).await;
        }
        true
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
        if !reference.source.same(&self.scope) {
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
            selected.status_head = head;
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
                status_head: head,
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
            status_head: head,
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
        let reference = selected.reference.clone();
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
                if let Err(error) = self.open(reference.session, true, Some(*resume_from)).await {
                    self.on_stream_error(error).await;
                }
                return;
            }
            SessionFrame::Resync { .. }
                if item.cursor.generation == selected.replay.generation() =>
            {
                // The attach response already selected the new replay boundary.
                selected.status_head = selected.status_head.max(item.cursor);
                self.emit(DriverEvent::Frame(reference, item, None)).await;
                return;
            }
            _ => {}
        }
        if item.cursor.generation != selected.replay.generation() {
            if item.cursor.generation > selected.replay.generation()
                && let Err(error) = self.open(reference.session, false, None).await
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
        selected.status_head = selected.status_head.max(item.cursor);
        let ready_head = selected.replay.expect_head();
        self.emit(DriverEvent::Frame(reference, item, ready_head))
            .await;
    }

    async fn on_action(&mut self, action: Action) {
        let action = match action {
            Action::PlanStatus(reference, head, ticket) => {
                let result = self.read_plan_status(&reference, head, &ticket).await;
                // A failed board grant has no bearing on the chat grant.
                // Never send private error details into history or exports.
                if ticket.strong_count() > 0 {
                    self.emit(DriverEvent::PlanStatus(ticket, result.ok()))
                        .await;
                }
                return;
            }
            Action::AgentGraph(reference, after, ticket) => {
                self.watch_agents(&reference, after, ticket).await;
                return;
            }
            Action::Switch(source) => {
                self.switch_to(source).await;
                return;
            }
            Action::Workers => {
                match self.source.workers() {
                    Ok(workers) => self.emit(DriverEvent::Workers(workers)).await,
                    Err(error) => self.notice(error.to_string()).await,
                }
                return;
            }
            Action::Receipts => {
                match self
                    .source
                    .verify_caller()
                    .await
                    .and_then(|()| self.source.receipts())
                {
                    Ok(records) if records.is_empty() => {
                        self.notice("No pending hosted receipts.").await
                    }
                    Ok(records) => {
                        for record in records {
                            self.notice(record).await;
                        }
                    }
                    Err(error) => self.notice(error.to_string()).await,
                }
                return;
            }
            Action::Review(id) => {
                match self.source.verify_caller().await.and_then(|()| self.source.review(&id)) {
                    Ok(()) => self.notice("Receipt reviewed locally. Check the original worker for the operation outcome.").await,
                    Err(error) => self.notice(error.to_string()).await,
                }
                return;
            }
            Action::SubmitFiles(reference, head, text, files) => {
                self.begin_upload(reference, head, text, files).await;
                return;
            }
            Action::SaveAttachment(reference, shown, target) => {
                self.begin_save(reference, shown, target).await;
                return;
            }
            Action::CancelTransfer => {
                self.end_transfer(TransferNote::Cancelled).await;
                return;
            }
            Action::ReadTranscript(reference) => {
                self.begin_reading(&reference, Purpose::Export).await;
                return;
            }
            action => action,
        };
        if matches!(action, Action::Reconnect) {
            if self.revoked {
                self.notice("This source was revoked. Start a new attachment after re-enrollment.")
                    .await;
            } else if self.connection.is_some() {
                self.notice("Already connected to the selected source.")
                    .await;
            } else if self.dialing.is_some() {
                self.notice("Already connecting to the selected source.")
                    .await;
            } else {
                self.attempts = 0;
                self.recover_at = Some(tokio::time::Instant::now());
            }
            return;
        }
        let decision = match &action {
            Action::Approval(target, params, _) => {
                Some((target.clone(), params.request_id.clone()))
            }
            _ => None,
        };
        let draft = match &action {
            Action::Submit(reference, _, text) => Some((reference.clone(), text.clone())),
            _ => None,
        };
        let mut submit_taken = false;
        let result = self.perform(action, &mut submit_taken).await;
        self.settle(draft, submit_taken, decision, result).await;
    }

    /// Report the outcome of one effect: a draft the host did not take, a
    /// refused decision, and what the error means for the connection.
    async fn settle(
        &mut self,
        draft: Option<(AttachmentRef, String)>,
        submit_taken: bool,
        decision: Option<(AttachmentRef, ApprovalId)>,
        result: Result<(), PortError>,
    ) {
        if let Some((reference, text)) = draft
            && !submit_taken
        {
            self.emit(DriverEvent::SubmitRefused(reference, text)).await;
        }
        if let Err(error) = result {
            if let Some((target, id)) = decision
                && !matches!(error, PortError::Transport(_) | PortError::Revoked)
            {
                self.emit(DriverEvent::ApprovalRefused(target, id)).await;
            }
            self.notice(error.to_string()).await;
            match error {
                PortError::Transport(_) => self.lost(Duration::ZERO).await,
                PortError::Revoked => self.revoke().await,
                _ => {}
            }
        }
    }

    fn grants(&self) -> AttachmentGrants {
        self.connection
            .as_ref()
            .map(|connection| AttachmentGrants::from_features(&connection.hello.features))
            .unwrap_or_default()
    }

    async fn begin_upload(
        &mut self,
        reference: AttachmentRef,
        head: Cursor,
        text: String,
        files: Vec<OpenedMention>,
    ) {
        let port = match self.port().and_then(|port| {
            self.ready_to_submit(&reference, &head)?;
            Ok(port)
        }) {
            Ok(port) => self.source.verify_caller().await.map(|()| port),
            Err(error) => Err(error),
        };
        let port = match port {
            Ok(port) => port,
            Err(error) => {
                self.settle(Some((reference, text)), false, None, Err(error))
                    .await;
                return;
            }
        };
        let session = reference.session.clone();
        let transfer = if self.transfer.is_some() {
            Err(TransferNote::Busy)
        } else {
            Transfer::upload(port, session.id.clone(), self.grants(), files)
        };
        match transfer {
            Ok(transfer) => {
                self.begin(Running {
                    session,
                    transfer,
                    draft: Some((reference, head, text)),
                })
                .await;
            }
            Err(note) => {
                self.emit(DriverEvent::SubmitRefused(reference, text)).await;
                self.emit(DriverEvent::Transfer(session, note)).await;
            }
        }
    }

    async fn begin_save(
        &mut self,
        reference: AttachmentRef,
        shown: ShownAttachment,
        target: SaveTarget,
    ) {
        let port = match self.port().and_then(|port| {
            self.current(&reference)?;
            Ok(port)
        }) {
            Ok(port) => port,
            Err(error) => {
                self.settle(None, false, None, Err(error)).await;
                return;
            }
        };
        let session = reference.session;
        let transfer = if self.transfer.is_some() {
            Err(TransferNote::Busy)
        } else {
            Transfer::save(port, session.id.clone(), self.grants(), shown, target)
        };
        match transfer {
            Ok(transfer) => {
                self.begin(Running {
                    session,
                    transfer,
                    draft: None,
                })
                .await;
            }
            Err(note) => self.emit(DriverEvent::Transfer(session, note)).await,
        }
    }

    async fn begin(&mut self, mut running: Running) {
        let outcome = running.transfer.start();
        self.transfer = Some(running);
        self.on_outcome(outcome).await;
    }

    /// One step of the transfer answered. The enrollment is checked again
    /// before the next one, like before every other request.
    async fn on_step(&mut self, result: StepResult) {
        if self.source.verify().is_err() {
            self.revoke().await;
            return;
        }
        let Ok(port) = self.port() else {
            self.end_transfer(TransferNote::Interrupted).await;
            return;
        };
        let Some(running) = self.transfer.as_mut() else {
            return;
        };
        let outcome = if running.transfer.runs_on(&port) {
            running.transfer.advance(result)
        } else {
            running.transfer.rebind(port)
        };
        self.on_outcome(outcome).await;
    }

    async fn on_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Running(None) => {}
            Outcome::Running(Some(note)) => {
                if let Some(session) = self.transfer.as_ref().map(|one| one.session.clone()) {
                    self.emit(DriverEvent::Transfer(session, note)).await;
                }
            }
            Outcome::Uploaded { images, files } => self.submit_uploaded(images, files).await,
            // A finished or failed file request says nothing about the
            // attachment, so the connection stays.
            Outcome::Ended(note) => self.end_transfer(note).await,
            Outcome::Revoked => self.revoke().await,
        }
    }

    /// Every file is on the host: submit the message once, under the checks of
    /// an ordinary submit and against the head it was written for.
    async fn submit_uploaded(&mut self, images: Vec<SubmitImage>, files: Vec<String>) {
        let current = self
            .selected
            .as_ref()
            .map(|selected| selected.reference.clone());
        let Some(reference) = current.filter(|current| {
            self.transfer
                .as_ref()
                .is_some_and(|running| running.session == current.session)
        }) else {
            self.end_transfer(TransferNote::Cancelled).await;
            return;
        };
        let Some(Running {
            session,
            draft: Some((_, expect_head, text)),
            ..
        }) = self.transfer.take()
        else {
            return;
        };
        self.emit(DriverEvent::Transfer(session, TransferNote::Ended))
            .await;
        let draft = Some((reference.clone(), text.clone()));
        let prompt = Prompt {
            expect_head,
            text,
            images,
            files,
        };
        let mut submit_taken = false;
        let result = match self.port() {
            Ok(port) => {
                self.submit(port, reference, prompt, &mut submit_taken)
                    .await
            }
            Err(error) => Err(error),
        };
        self.settle(draft, submit_taken, None, result).await;
    }

    /// Whether the transcript of `reference` can be read now, and its head.
    fn readable(&self, reference: &AttachmentRef) -> Result<Cursor, SessionNote> {
        let selected = self.current(reference).map_err(|_| SessionNote::Stopped)?;
        if self.reading.is_some() {
            Err(SessionNote::Busy)
        } else if !selected.is_idle() {
            Err(SessionNote::Running)
        } else {
            Ok(selected.durable_head())
        }
    }

    async fn begin_reading(&mut self, reference: &AttachmentRef, purpose: Purpose) {
        let session = reference.session.clone();
        let port = self.port().map_err(|_| SessionNote::Stopped);
        let (port, head) = match port.and_then(|port| Ok((port, self.readable(reference)?))) {
            Ok(ready) => ready,
            Err(note) => {
                self.emit(purpose.refused(session, note)).await;
                return;
            }
        };
        let mut reading = Reading {
            pages: TranscriptPages::new(session.id.clone(), head.generation),
            session,
            purpose,
            head,
            verifying: false,
            limit: HISTORY_PAGE,
            step: Box::pin(std::future::pending()),
        };
        reading.ask(port);
        self.reading = Some(reading);
        self.emit(DriverEvent::Session(SessionNote::Reading)).await;
    }

    /// Starts a read of the agents of the chat. Like a plan status it has no
    /// bearing on the chat: it never ends the connection or leaves a notice.
    async fn watch_agents(
        &mut self,
        reference: &AttachmentRef,
        after: Option<String>,
        ticket: std::sync::Weak<()>,
    ) {
        if ticket.strong_count() == 0 {
            return;
        }
        self.watching = None;
        let open = self.current(reference).is_ok() && self.port().is_ok();
        let step = self
            .connection
            .as_ref()
            .filter(|_| open)
            .map(|connection| ask_agents(connection, &reference.session.id, after.clone()));
        match step {
            Some(step) => {
                self.watching = Some(Watch {
                    session: reference.session.clone(),
                    after,
                    ticket,
                    step,
                });
            }
            None => {
                self.emit(DriverEvent::AgentGraph(ticket, AgentsAnswer::Failed))
                    .await;
            }
        }
    }

    async fn on_agents(&mut self, answer: AgentsAnswer) {
        let watch = self.watching.take();
        if self.source.verify().is_err() {
            self.revoke().await;
            return;
        }
        let Some(watch) = watch.filter(|watch| watch.ticket.strong_count() > 0) else {
            return;
        };
        let shown = self.selected.as_ref().is_some_and(|selected| {
            selected.reference.session == watch.session && selected.frames.is_some()
        });
        let answer = if shown { answer } else { AgentsAnswer::Failed };
        self.emit(DriverEvent::AgentGraph(watch.ticket, answer))
            .await;
    }

    /// One page of the transcript arrived. The enrollment is checked again
    /// before the next one. No failed read but a revocation says anything
    /// about the attachment, so the connection stays.
    async fn on_page(&mut self, result: Result<Vec<FrameEnvelope>, PortError>) {
        if self.source.verify().is_err() || matches!(result, Err(PortError::Revoked)) {
            self.revoke().await;
            return;
        }
        let Ok(port) = self.port() else {
            self.end_reading().await;
            return;
        };
        let Some(reading) = self.reading.as_mut() else {
            return;
        };
        let outcome = match result {
            Ok(frames) => match reading.take(frames) {
                Ok(complete) => Ok(complete),
                Err(TranscriptFault::Gap) => Err(SessionNote::Gap),
                Err(TranscriptFault::TooLarge) => Err(SessionNote::TooLarge),
            },
            Err(_) if reading.shrink() => Ok(false),
            Err(error) => Err(SessionNote::ReadFailed(error.to_string())),
        };
        if matches!(outcome, Ok(false)) {
            reading.ask(port);
            return;
        }
        let Some(Reading {
            session,
            purpose,
            head,
            pages,
            ..
        }) = self.reading.take()
        else {
            return;
        };
        let items = match outcome {
            Ok(_) => pages.finish().map_err(|_| SessionNote::Gap),
            Err(note) => Err(note),
        };
        match (purpose, items) {
            (Purpose::Export, items) => {
                self.emit(DriverEvent::Transcript(session, items)).await;
            }
            (Purpose::Fork(_), Err(note)) => self.emit(DriverEvent::Session(note)).await,
            (Purpose::Fork(before), Ok(items)) => {
                let result = self.fork_read(session, head, before, &items).await;
                self.settle(None, false, None, result).await;
            }
        }
    }

    /// Fork the selected chat. An idle chat is read completely first, so that
    /// the host can compare every copied message; it takes this form after its
    /// restart too. While a turn runs only the part before an own message can
    /// be copied, which the host then checks alone.
    async fn fork(
        &mut self,
        reference: AttachmentRef,
        before: Option<ItemId>,
    ) -> Result<(), PortError> {
        let selected = self.current(&reference)?;
        let (steer, idle) = (selected.caps.steer, selected.is_idle());
        let refusal = if !steer {
            Some(SessionNote::ReadOnly)
        } else if before.as_ref().is_some_and(|item| !valid_item(item)) {
            Some(SessionNote::ForkUnverified)
        } else if idle && self.reading.is_some() {
            Some(SessionNote::Busy)
        } else if !idle && before.is_none() {
            Some(SessionNote::Running)
        } else {
            None
        };
        if let Some(note) = refusal {
            self.emit(DriverEvent::Session(note)).await;
            return Ok(());
        }
        let session = reference.session;
        if let Some(item) = before.as_ref().filter(|_| !idle) {
            let from = ForkFrom {
                session_id: session.id.clone(),
                before_item: item.as_str().to_owned(),
                displayed: None,
            };
            return self.create_fork(session, from).await;
        }
        // A finished turn can advance the durable head without a frame, and
        // the host compares it exactly. Resuming reports the current one.
        self.open(session, true, None).await?;
        let resumed = self
            .selected
            .as_ref()
            .map(|selected| selected.reference.clone());
        if let Some(resumed) = resumed {
            self.begin_reading(&resumed, Purpose::Fork(before)).await;
        }
        Ok(())
    }

    /// The transcript for a fork is complete. It is only sent when nothing
    /// changed since its head was observed.
    async fn fork_read(
        &mut self,
        session: SessionRef,
        head: Cursor,
        before: Option<ItemId>,
        items: &[TurnItem],
    ) -> Result<(), PortError> {
        let unchanged = self.selected.as_ref().is_some_and(|selected| {
            selected.reference.session == session
                && selected.frames.is_some()
                && selected.caps.steer
                && selected.is_idle()
                && selected.durable_head() == head
        });
        let rows = if unchanged {
            fork_rows(items, before.as_ref())
        } else {
            Err(SessionNote::Gap)
        };
        let rows = match rows {
            Ok(rows) => rows,
            Err(note) => {
                self.emit(DriverEvent::Session(note)).await;
                return Ok(());
            }
        };
        let Some(last) = rows.last().map(|row| row.item_id.clone()) else {
            self.emit(DriverEvent::Session(SessionNote::ForkNothing))
                .await;
            return Ok(());
        };
        let from = ForkFrom {
            session_id: session.id.clone(),
            before_item: last,
            displayed: Some(DisplayedForkV1 {
                head,
                rows,
                durable_receipt: true,
            }),
        };
        self.create_fork(session, from).await
    }

    /// Send one fork request and open the new chat. The source is only
    /// detached. For an unchanged displayed selection the host returns the
    /// same fork again instead of making a second one.
    async fn create_fork(&mut self, source: SessionRef, from: ForkFrom) -> Result<(), PortError> {
        let port = self.port()?;
        if let Some(note) = profile_refusal(port.as_ref()).await? {
            self.emit(DriverEvent::Session(note)).await;
            return Ok(());
        }
        let id = self.keys.next_key();
        let row = self
            .mutation(&id, "Fork", Some(&source.id), || {
                port.create(CreateParams {
                    fork_from: Some(from),
                    ..Default::default()
                })
            })
            .await?;
        if row.session_id == source.id {
            return Err(PortError::Protocol(
                "the host returned the source chat as its fork".into(),
            ));
        }
        let fork = self.reference(row.session_id.clone());
        let running = self.transfer.take();
        self.end_reading().await;
        let opened = self.open(fork, false, None).await;
        self.release(running, TransferNote::Cancelled).await;
        let note = if opened.is_ok() {
            SessionNote::Forked(row.session_id)
        } else {
            SessionNote::ForkNotOpen(row.session_id)
        };
        self.emit(DriverEvent::Session(note)).await;
        opened
    }

    async fn switch_to(&mut self, source: Arc<dyn HostedConnector>) {
        if let Err(error) = source.verify() {
            self.emit(DriverEvent::SwitchRefused(error.to_string()))
                .await;
            return;
        }
        self.end_transfer(TransferNote::Cancelled).await;
        self.end_reading().await;
        // There is no new visit until the previous attachment and its
        // connection are released. A queued effect still carries its old visit.
        self.dialing = None;
        self.detach_selected().await;
        self.disconnect();
        self.access = AccessPort::new(source.clone());
        self.access_offered = false;
        self.projects = ProjectPort::new(source.clone());
        self.projects_offered = false;
        self.source = source;
        self.scope = Visit::new();
        self.initial = None;
        self.attempts = 0;
        self.revoked = false;
        self.recover_at = Some(tokio::time::Instant::now());
        self.emit(DriverEvent::Switched(
            self.scope.clone(),
            self.source.clone(),
        ))
        .await;
    }

    /// `submit_taken` reports whether a submit RPC was started and the host did
    /// not definitely refuse it. A lost reply therefore leaves it set.
    async fn perform(&mut self, action: Action, submit_taken: &mut bool) -> Result<(), PortError> {
        // Out of the state before anything can fail, so a parked change is
        // never sent a second time.
        let parked = match &action {
            Action::StepUpConfirm(..) => self.stepup.take(),
            Action::StepUpCancel(reference, id) => self.stepup.take_if(|parked| {
                parked.reference.same(reference) && parked.challenge.stepup_id == *id
            }),
            _ => None,
        };
        let port = self.port()?;
        match action {
            Action::Discover => self.discover(false).await?,
            Action::Attach(reference) => {
                let running = self.transfer.take();
                self.end_reading().await;
                let opened = self.open(reference, false, None).await;
                // The draft follows the new transcript, which replaces the
                // composer of another session.
                self.release(running, TransferNote::Cancelled).await;
                opened?;
            }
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
                let id = self.keys.next_key();
                let row = self
                    .mutation(&id, "Create", None, || {
                        port.create(CreateParams {
                            title,
                            ..Default::default()
                        })
                    })
                    .await?;
                let reference = self.reference(row.session_id.clone());
                let running = self.transfer.take();
                self.end_reading().await;
                let opened = self.open(reference, false, None).await;
                self.release(running, TransferNote::Cancelled).await;
                if let Err(error) = opened {
                    self.notice(format!(
                        "Created session {}. Use /sessions to open it after connection recovery.",
                        row.session_id.as_str()
                    ))
                    .await;
                    return Err(error);
                }
            }
            Action::ProjectChat(project_key, session) => {
                let session = match session {
                    Some(session) => session,
                    None => {
                        if !self
                            .connection
                            .as_ref()
                            .is_some_and(|connection| connection.hello.granted.steer)
                        {
                            return Err(PortError::Denied(
                                "the host did not grant session creation".into(),
                            ));
                        }
                        let id = self.keys.next_key();
                        self.mutation(&id, "Create", None, || {
                            port.create_in(CreateInParams {
                                project_key,
                                title: None,
                            })
                        })
                        .await?
                        .session_id
                    }
                };
                let reference = self.reference(session.clone());
                let running = self.transfer.take();
                self.end_reading().await;
                let opened = self.open(reference, false, None).await;
                self.release(running, TransferNote::Cancelled).await;
                if let Err(error) = opened {
                    self.notice(format!(
                        "Created session {}. Use /sessions to open it after connection recovery.",
                        session.as_str()
                    ))
                    .await;
                    return Err(error);
                }
            }
            Action::Submit(reference, expect_head, text) => {
                let prompt = Prompt {
                    expect_head,
                    text,
                    images: Vec::new(),
                    files: Vec::new(),
                };
                self.submit(port, reference, prompt, submit_taken).await?;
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
                let id = self.keys.next_key();
                self.mutation(&id, "Interrupt", Some(&reference.session.id), || {
                    port.interrupt(InterruptParams {
                        session_id: reference.session.id.clone(),
                        turn_id: Some(turn_id),
                    })
                })
                .await?;
            }
            Action::Approval(reference, params, observed) => {
                let selected = self.current(&reference)?;
                let approval = selected
                    .approvals
                    .get(params.request_id.as_str())
                    .filter(|request| response::allowed(request, &params, observed));
                if !selected.caps.approve || approval.is_none() {
                    return Err(PortError::Denied(
                        "that approval is no longer available on this attachment".into(),
                    ));
                }
                let id = params.request_id.clone();
                let request = self.keys.next_key();
                match self
                    .mutation(&request, "Approval", Some(&reference.session.id), || {
                        port.respond(params)
                    })
                    .await?
                {
                    RespondResult::Resolved
                    | RespondResult::AlreadyResolved { .. }
                    | RespondResult::Expired => {
                        if let Some(selected) = self.selected.as_mut() {
                            selected.approvals.remove(id.as_str());
                        }
                        self.emit(DriverEvent::ApprovalDone(reference, id)).await;
                    }
                    RespondResult::Denied { reason } => {
                        self.emit(DriverEvent::ApprovalRefused(reference, id)).await;
                        self.notice(reason).await;
                    }
                }
            }
            Action::Model(reference, model) => {
                let control = self.current(&reference)?.caps.control;
                if model.is_some() && !control {
                    self.control(ControlNote::ModelDenied).await;
                }
                if let Some(model) = model.filter(|_| control) {
                    let id = self.keys.next_key();
                    self.mutation(&id, "Model change", Some(&reference.session.id), || {
                        port.set_model(SetModelParams {
                            session_id: reference.session.id.clone(),
                            model,
                        })
                    })
                    .await?;
                }
                let catalog = match call(port.catalog_get(CatalogGetParams {
                    session_id: Some(reference.session.id.clone()),
                }))
                .await
                {
                    Ok(catalog) => catalog,
                    Err(PortError::Denied(_) | PortError::Protocol(_) | PortError::NotFound) => {
                        self.control(ControlNote::CatalogUnavailable).await;
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                let models = catalog.models.into_iter().map(|model| model.key).collect();
                self.control(ControlNote::Models(models)).await;
                self.emit(DriverEvent::Catalog(reference.session, catalog.live))
                    .await;
            }
            Action::Mode(reference, mode) => {
                require_control(self.current(&reference)?)?;
                let id = self.keys.next_key();
                self.mutation(&id, "Mode change", Some(&reference.session.id), || {
                    port.set_mode(SetModeParams {
                        session_id: reference.session.id.clone(),
                        mode,
                    })
                })
                .await?;
            }
            Action::Effort(reference, effort) => {
                require_control(self.current(&reference)?)?;
                let id = self.keys.next_key();
                self.mutation(&id, "Effort change", Some(&reference.session.id), || {
                    port.set_effort(SetEffortParams {
                        session_id: reference.session.id.clone(),
                        effort,
                    })
                })
                .await?;
            }
            Action::Resume(reference) => {
                if !self.current(&reference)?.caps.steer {
                    return Err(PortError::Denied("observe-only attachment".into()));
                }
                let id = self.keys.next_key();
                self.mutation(&id, "Resume", Some(&reference.session.id), || {
                    port.resume(reference.session.id.clone())
                })
                .await?;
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
            Action::Command(reference, line) => self.run_command(port, reference, line).await?,
            Action::Settings(reference, _, line) if !self.serves_stepup() => {
                self.run_command(port, reference, line).await?;
            }
            Action::Settings(reference, request, _) => {
                self.settings(port, reference, request).await?;
            }
            Action::StepUpConfirm(reference, id) => {
                self.confirm(port, parked, reference, &id).await?;
            }
            Action::StepUpCancel(..) => {
                let note = match parked {
                    None => ControlNote::Gone,
                    Some(ParkedStepUp { challenge, .. }) => {
                        let stepup_id = challenge.stepup_id;
                        match call(port.stepup_cancel(StepUpCancelParams { stepup_id })).await {
                            // The host may have dropped it already.
                            Ok(())
                            | Err(
                                PortError::Denied(_) | PortError::NotFound | PortError::Protocol(_),
                            ) => ControlNote::Cancelled,
                            Err(error) => return Err(error),
                        }
                    }
                };
                self.control(note).await;
            }
            Action::Rename(reference, title) => {
                if !self.current(&reference)?.caps.steer {
                    self.emit(DriverEvent::Session(SessionNote::ReadOnly)).await;
                    return Ok(());
                }
                if let Some(note) = profile_refusal(port.as_ref()).await? {
                    self.emit(DriverEvent::Session(note)).await;
                    return Ok(());
                }
                let session = reference.session;
                let id = self.keys.next_key();
                let row = self
                    .mutation(&id, "Rename", Some(&session.id), || {
                        port.rename(RenameParams {
                            session_id: session.id.clone(),
                            title: title.clone(),
                        })
                    })
                    .await?;
                if row.session_id != session.id {
                    return Err(PortError::Protocol(
                        "the host renamed a different chat".into(),
                    ));
                }
                let title = row.title.unwrap_or(title);
                self.emit(DriverEvent::Renamed(session, title)).await;
            }
            Action::Fork(reference, before) => self.fork(reference, before).await?,
            Action::Reconnect
            | Action::ReadTranscript(_)
            | Action::PlanStatus(..)
            | Action::AgentGraph(..)
            | Action::Workers
            | Action::Switch(_)
            | Action::Receipts
            | Action::Review(_)
            | Action::SubmitFiles(..)
            | Action::CancelTransfer
            | Action::SaveAttachment(..) => {}
        }
        Ok(())
    }

    async fn run_command(
        &mut self,
        port: Arc<dyn SessionPort>,
        reference: AttachmentRef,
        line: String,
    ) -> Result<(), PortError> {
        let _ = self.current(&reference)?;
        if line.len() > MAX_COMMAND_LINE_BYTES {
            return Err(PortError::Denied(
                "the command exceeds the hosted command limit".into(),
            ));
        }
        let rights = RightsRequest::of(&line);
        let entries = call(port.commands_list(CommandsListParams {
            session_id: Some(reference.session.id.clone()),
        }))
        .await?;
        if !entries
            .commands
            .iter()
            .any(|entry| allowed_command(entry, &line))
        {
            if rights.is_some() {
                self.emit(DriverEvent::Rights(
                    reference.session,
                    RightsNote::Unsupported,
                ))
                .await;
                return Ok(());
            }
            return Err(PortError::Denied(
                "the worker has no available remote command for this action".into(),
            ));
        }
        // Recheck local enrollment before the effect, after discovery.
        let _ = self.port()?;
        let client_msg_id = self.keys.next_key();
        let result = self
            .mutation(
                &client_msg_id,
                "Command",
                Some(&reference.session.id),
                || {
                    port.command_run(CommandRunParams {
                        session_id: Some(reference.session.id.clone()),
                        line,
                        client_msg_id: client_msg_id.clone(),
                    })
                },
            )
            .await?;
        if result.effect == CommandEffect::StepupRequired {
            self.park(reference, result.stepup, None).await;
        } else if let Some(request) = rights {
            let note = RightsNote::answer(request, result);
            self.emit(DriverEvent::Rights(reference.session, note))
                .await;
        } else {
            self.notice(result.text).await;
        }
        Ok(())
    }

    /// Whether the host confirms changes on this connection.
    fn serves_stepup(&self) -> bool {
        self.connection.as_ref().is_some_and(|connection| {
            connection
                .hello
                .features
                .iter()
                .any(|feature| feature == features::STEPUP)
        })
    }

    fn may_confirm(&self, reference: &AttachmentRef) -> bool {
        self.serves_stepup()
            && self
                .current(reference)
                .is_ok_and(|selected| selected.caps.control && selected.caps.approve)
    }

    /// Keep one challenge and show it. `expected` is the action and target
    /// that was asked for; a challenge for anything else is not shown.
    async fn park(
        &mut self,
        reference: AttachmentRef,
        challenge: Option<StepUpChallenge>,
        expected: Option<(&str, &str)>,
    ) {
        if !self.may_confirm(&reference) {
            self.control(ControlNote::Unsupported).await;
            return;
        }
        let Some(challenge) = challenge.filter(|challenge| usable(challenge, expected)) else {
            self.control(ControlNote::Invalid).await;
            return;
        };
        self.stepup = Some(ParkedStepUp {
            reference: reference.clone(),
            challenge: challenge.clone(),
        });
        self.emit(DriverEvent::StepUp(reference, Box::new(challenge)))
            .await;
    }

    /// Read the settings, or ask for one change. The host only parks a change,
    /// so it leaves no receipt.
    async fn settings(
        &mut self,
        port: Arc<dyn SessionPort>,
        reference: AttachmentRef,
        request: Option<SettingsRequest>,
    ) -> Result<(), PortError> {
        let caps = self.current(&reference)?.caps;
        let Some(request) = request else {
            self.control(ControlNote::SettingsUsage).await;
            return Ok(());
        };
        let (action, key, value) = match request {
            SettingsRequest::Show(key) => {
                let keys = key.map(|key| vec![key]);
                match call(port.config_get(ConfigGetParams { keys })).await {
                    Ok(settings) => {
                        self.emit(DriverEvent::Settings(reference.session, settings.entries))
                            .await;
                    }
                    Err(PortError::Denied(_) | PortError::Protocol(_) | PortError::NotFound) => {
                        self.control(ControlNote::SettingsUnavailable).await;
                    }
                    Err(error) => return Err(error),
                }
                return Ok(());
            }
            SettingsRequest::Set { key, value } => ("config.set", key, Some(value)),
            SettingsRequest::Reset(key) => ("config.reset", key, None),
        };
        if !(caps.control && caps.approve) {
            self.control(ControlNote::SettingsDenied).await;
            return Ok(());
        }
        if self
            .stepup
            .as_ref()
            .is_some_and(|parked| parked.reference.same(&reference) && !parked.is_expired())
        {
            self.control(ControlNote::Pending).await;
            return Ok(());
        }
        self.source.verify_caller().await?;
        self.source.verify()?;
        let client_msg_id = self.keys.next_key();
        let request = match value {
            Some(value) => port.config_set(ConfigSetParams {
                key: key.clone(),
                value,
                client_msg_id,
            }),
            None => port.config_reset(ConfigResetParams {
                key: key.clone(),
                client_msg_id,
            }),
        };
        let result = call(request).await?;
        if let Some(note) = refusal(&result) {
            self.control(note).await;
        } else if result.effect == CommandEffect::StepupRequired {
            self.park(reference, result.stepup, Some((action, key.as_str())))
                .await;
        } else {
            self.control(ControlNote::Invalid).await;
        }
        Ok(())
    }

    /// Send the confirmation of `parked` exactly once. It is already out of
    /// the state, so nothing repeats it after a lost reply.
    async fn confirm(
        &mut self,
        port: Arc<dyn SessionPort>,
        parked: Option<ParkedStepUp>,
        reference: AttachmentRef,
        id: &str,
    ) -> Result<(), PortError> {
        let Some(parked) = parked.filter(|parked| {
            parked.reference.same(&reference)
                && parked.challenge.stepup_id == id
                && self.current(&reference).is_ok()
        }) else {
            self.control(ControlNote::Gone).await;
            return Ok(());
        };
        if parked.is_expired() {
            self.control(ControlNote::Expired).await;
            return Ok(());
        }
        if !self.may_confirm(&reference) {
            self.control(ControlNote::Unsupported).await;
            return Ok(());
        }
        let params = StepUpConfirmParams {
            stepup_id: parked.challenge.stepup_id,
            hash: parked.challenge.hash,
        };
        let request = self.keys.next_key();
        let result = self
            .mutation(
                &request,
                "Confirmation",
                Some(&reference.session.id),
                || port.stepup_confirm(params),
            )
            .await?;
        let note = if let Some(note) = refusal(&result) {
            note
        } else if result.effect == CommandEffect::StepupRequired {
            // One confirmation never leads to another one.
            ControlNote::Invalid
        } else {
            ControlNote::Confirmed {
                next_session: result.effect == CommandEffect::NextSession,
            }
        };
        self.control(note).await;
        Ok(())
    }

    /// Whether a prompt written at `expect_head` may be sent now.
    fn ready_to_submit(
        &self,
        reference: &AttachmentRef,
        expect_head: &Cursor,
    ) -> Result<(), PortError> {
        let selected = self.current(reference)?;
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
            head.is_durably_ahead_of(expect_head) || head.generation != expect_head.generation
        }) {
            return Err(PortError::Busy(
                "the hosted transcript advanced; review it before submitting".into(),
            ));
        }
        Ok(())
    }

    async fn submit(
        &mut self,
        port: Arc<dyn SessionPort>,
        reference: AttachmentRef,
        prompt: Prompt,
        submit_taken: &mut bool,
    ) -> Result<(), PortError> {
        self.ready_to_submit(&reference, &prompt.expect_head)?;
        let client_msg_id = self.keys.next_key();
        let reply = self
            .mutation(
                &client_msg_id,
                "Submit",
                Some(&reference.session.id),
                || {
                    *submit_taken = true;
                    port.submit(SubmitParams {
                        session_id: reference.session.id.clone(),
                        text: prompt.text,
                        expect_head: prompt.expect_head,
                        client_msg_id: client_msg_id.clone(),
                        force: false,
                        images: prompt.images,
                        files: prompt.files,
                        rewind_before: None,
                    })
                },
            )
            .await?;
        *submit_taken = matches!(&reply, SubmitResult::Accepted { .. });
        match reply {
            SubmitResult::Accepted { position } if position > 0 => {
                self.notice(format!("Queued at position {position}.")).await
            }
            SubmitResult::Accepted { .. } => {}
            SubmitResult::Stale { .. } => {
                self.notice("Session advanced. Review the new output before sending again.")
                    .await;
                // A finished turn can advance the durable head without
                // a frame. Replay from the delivered position: adopting
                // the reported head would steer past unseen output.
                self.open(reference.session, true, None).await?;
            }
            SubmitResult::QueueFull => self.notice("The worker's queue is full.").await,
            SubmitResult::Denied { reason } => self.notice(reason).await,
        }
        Ok(())
    }

    async fn mutation<'a, T>(
        &mut self,
        id: &str,
        operation: &str,
        session: Option<&SessionId>,
        request: impl FnOnce() -> harw_protocol::PortFuture<'a, T>,
    ) -> Result<T, PortError> {
        self.source.verify_caller().await?;
        self.source.verify()?;
        let guard = self
            .source
            .begin_mutation(id, operation, session.map(SessionId::as_str))?;
        let result = call(request()).await;
        // A generic RPC error (including revocation) may replace an ACK
        // after the host performed the operation. Only a typed reply settles it.
        if result.is_err() {
            drop(guard);
            self.notice(format!(
                "{operation} outcome unknown (request {id}) on {}. Check /receipts and review the worker.",
                self.source.alias()
            )).await;
        } else if let Err(error) = guard.settled() {
            self.notice(format!(
                "Could not clear receipt {id}: {error}. Check /receipts."
            ))
            .await;
        }
        result
    }
}

async fn connect(source: Arc<dyn HostedConnector>) -> Result<Connected, PortError> {
    source.verify()?;
    let HostedConnection { port, renewal } = source.connect_renewable().await?;
    source.verify()?;
    let mut features = super::chat_features();
    let plan_status_offered = source.supports_plan_status();
    if plan_status_offered {
        features.push(features::PLAN_STATUS_V1.to_owned());
    }
    // For the view of the agents and jobs of the chat.
    for name in [features::OVERVIEW, features::AGENT_GRAPH_V1] {
        if !features.iter().any(|feature| feature == name) {
            features.push(name.to_owned());
        }
    }
    // Only this client can show a challenge and confirm it.
    features.push(features::STEPUP.to_owned());
    let hello = call(port.hello(HelloParams {
        client_label: "harw attach".into(),
        wire_minor: SESSION_WIRE_MINOR,
        features,
        requested_caps: None,
    }))
    .await?;
    if !hello.granted.observe {
        return Err(PortError::Denied(
            "the source did not grant observation".into(),
        ));
    }
    Ok(Connected {
        port,
        hello,
        plan_status_offered,
        renewal,
    })
}

/// Whether the host can rename and fork at all, `None` when it may. Asked
/// before the change, because every error of the change itself counts as an
/// unknown outcome. This is a read, possibly on a side channel, so its failure
/// does not prove that the chat connection is lost.
async fn profile_refusal(port: &dyn SessionPort) -> Result<Option<SessionNote>, PortError> {
    let query = ProjectsParams {
        limit: Some(1),
        ..Default::default()
    };
    match call(port.projects(query)).await {
        Ok(page) if page.share.mode == ShareMode::Continue => Ok(None),
        Ok(_) | Err(PortError::Protocol(_)) => Ok(Some(SessionNote::Unsupported)),
        // An isolated channel refuses this query locally. Only the host
        // decides about the change.
        Err(PortError::Denied(_)) => Ok(None),
        Err(PortError::Revoked) => Err(PortError::Revoked),
        Err(_) => Ok(Some(SessionNote::Unasked)),
    }
}

/// The item IDs a host accepts in a fork.
fn valid_item(id: &ItemId) -> bool {
    let id = id.as_str();
    (1..=128).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The messages to copy, or those before `before`, each with the proof the
/// host computes from its own transcript. No message text is sent.
fn fork_rows(
    items: &[TurnItem],
    before: Option<&ItemId>,
) -> Result<Vec<DisplayedForkRowV1>, SessionNote> {
    let end = match before {
        None => items.len(),
        Some(before) => items
            .iter()
            .position(|item| matches!(item, TurnItem::UserMessage(user) if user.id == *before))
            .ok_or(SessionNote::Gap)?,
    };
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for item in &items[..end] {
        let (role, id, content, files) = match item {
            TurnItem::UserMessage(user) => (
                DisplayedForkRoleV1::User,
                &user.id,
                &user.content,
                user.files.as_slice(),
            ),
            TurnItem::AssistantMessage(answer) => (
                DisplayedForkRoleV1::Assistant,
                &answer.id,
                &answer.content,
                Default::default(),
            ),
            _ => continue,
        };
        if rows.len() == DISPLAYED_FORK_MAX_ROWS {
            return Err(SessionNote::ForkTooLong);
        }
        if !valid_item(id) || !seen.insert(id) {
            return Err(SessionNote::ForkUnverified);
        }
        let mut text = Vec::with_capacity(content.len());
        let mut media = Vec::new();
        for part in content {
            match part {
                ContentPart::Text { text: part } => text.push(part.as_str()),
                ContentPart::Media { media: image, .. } if role == DisplayedForkRoleV1::User => {
                    media.push(image.clone());
                    text.push("[image]");
                }
                _ => return Err(SessionNote::ForkUnverified),
            }
        }
        let body = displayed_fork_body_with_files_v1(&text.join("\n"), &media, files)
            .map_err(|_| SessionNote::ForkUnverified)?;
        rows.push(DisplayedForkRowV1 {
            item_id: id.as_str().to_owned(),
            role,
            body_digest: *ContentDigest::of(&body).as_bytes(),
        });
    }
    Ok(rows)
}

fn require_control(selected: &Selection) -> Result<(), PortError> {
    if selected.caps.control {
        Ok(())
    } else {
        Err(PortError::Denied("session control was not granted".into()))
    }
}

/// A definite refusal of the host.
fn refusal(result: &CommandRunResult) -> Option<ControlNote> {
    (!result.ok || result.effect == CommandEffect::Refused).then(|| ControlNote::Refused {
        code: result.reason_code.clone(),
        text: result.text.clone(),
    })
}

/// Whether a challenge can be shown and answered. The hash is the host's and
/// goes back unchanged.
fn usable(challenge: &StepUpChallenge, expected: Option<(&str, &str)>) -> bool {
    let hex = |text: &str, length: usize| {
        text.len() == length
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    hex(&challenge.stepup_id, 32)
        && hex(&challenge.nonce, 64)
        && hex(&challenge.hash, 64)
        && !challenge.text.trim().is_empty()
        && challenge.expires_at > jiff::Timestamp::now()
        && expected
            .is_none_or(|(action, target)| challenge.action == action && challenge.target == target)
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
            source: Visit::new(),
            id: id.clone(),
        };
        let other = SessionRef {
            source: Visit::new(),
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
mod renewal_tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_protocol::PortFuture;
    use harw_protocol::agent_tree::AgentGraph;
    use harw_protocol::items::{AssistantMessageItem, UserMessageItem};
    use harw_protocol::session_wire::{
        AgentsListResult, FileBeginParams, FileChunkParams, FileFinishParams, FileUploadState,
        ProjectsResult, RowOrigin, RunningAgent, SESSION_FILE_CHUNK_BYTES, SessionFileRef,
        SessionRow, SessionRowPurpose, ShareInfo,
    };
    use tokio::sync::Notify;

    use super::*;
    use crate::hosted::{HostedMutation, RenewalWait};
    use crate::test_support::{TestError, TestResult, ctx};

    const SESSION: &str = "s-renewal";
    const FORK: &str = "s-fork";
    const EPOCH: u64 = 7;

    struct OpenStream;
    impl FrameSource for OpenStream {
        fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
            Box::pin(std::future::pending())
        }
    }

    /// Delivers what the test sends and stays open.
    struct Frames(mpsc::UnboundedReceiver<FrameEnvelope>);
    impl FrameSource for Frames {
        fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
            Box::pin(async {
                match self.0.recv().await {
                    Some(frame) => Ok(Some(frame)),
                    None => std::future::pending().await,
                }
            })
        }
    }

    /// The uploads of one host. They outlive a connection.
    type Staged = Arc<Mutex<BTreeMap<String, StagedFile>>>;

    struct StagedFile {
        begin: FileBeginParams,
        /// Offset and length of every chunk that arrived.
        chunks: Vec<(u64, u64)>,
        finished: bool,
    }

    impl StagedFile {
        fn stored(&self) -> u64 {
            self.chunks.iter().map(|(_, length)| length).sum()
        }
    }

    struct Port {
        epoch: u64,
        refuses_attach: bool,
        attaches: Mutex<Vec<AttachParams>>,
        submits: Mutex<Vec<SubmitParams>>,
        responds: AtomicUsize,
        features: Vec<String>,
        staged: Staged,
        /// Chunks answered before the connection falls silent.
        answers: usize,
        loses_submit: bool,
        frames: Mutex<Option<mpsc::UnboundedReceiver<FrameEnvelope>>>,
        /// Answer to `session.projects`; without one it is not served.
        share: Option<Result<ShareMode, PortError>>,
        renames: Mutex<Vec<RenameParams>>,
        creates: Mutex<Vec<CreateParams>>,
        /// New chats in a named project.
        created_in: Mutex<Vec<CreateInParams>>,
        loses_create: bool,
        /// The durable transcript, oldest first.
        transcript: Mutex<Vec<FrameEnvelope>>,
        /// A larger history page does not fit into one message.
        largest_page: u32,
        granted: ClientCaps,
        /// Every call about models, settings, commands and confirmations.
        control: Mutex<Vec<String>>,
        /// What a change of the settings is answered with.
        challenge: Option<StepUpChallenge>,
        loses_confirm: bool,
        /// Calls about device access.
        access: AtomicUsize,
        /// Refuses a graph of the agents; without it one is never answered.
        graph_refusal: Option<PortError>,
    }

    fn bare(epoch: u64, refuses_attach: bool) -> Port {
        Port {
            epoch,
            refuses_attach,
            attaches: Mutex::default(),
            submits: Mutex::default(),
            responds: AtomicUsize::new(0),
            features: Vec::new(),
            staged: Staged::default(),
            answers: usize::MAX,
            loses_submit: false,
            frames: Mutex::default(),
            share: Some(Ok(ShareMode::Continue)),
            renames: Mutex::default(),
            creates: Mutex::default(),
            created_in: Mutex::default(),
            loses_create: false,
            transcript: Mutex::default(),
            largest_page: u32::MAX,
            granted: ClientCaps::OPERATE,
            control: Mutex::default(),
            challenge: None,
            loses_confirm: false,
            access: AtomicUsize::new(0),
            graph_refusal: None,
        }
    }

    fn port(epoch: u64, refuses_attach: bool) -> Arc<Port> {
        Arc::new(bare(epoch, refuses_attach))
    }

    /// A connection to a host that takes files and images.
    fn offering(staged: &Staged) -> Port {
        Port {
            features: harw_session_client::attachment_features()
                .map(str::to_owned)
                .to_vec(),
            staged: staged.clone(),
            ..bare(EPOCH, false)
        }
    }

    impl Port {
        fn ack(&self) -> HelloAck {
            HelloAck {
                features: self.features.clone(),
                granted: self.granted,
                ..hello(self.epoch)
            }
        }

        /// Records one call and answers with `result`.
        fn controlled<T: Send + 'static>(
            &self,
            call: String,
            result: Result<T, PortError>,
        ) -> PortFuture<'_, T> {
            Box::pin(async move {
                self.control
                    .lock()
                    .map_err(|_| PortError::Protocol("test recorder poisoned".into()))?
                    .push(call);
                result
            })
        }

        fn on_file<T>(
            &self,
            id: &str,
            action: impl FnOnce(&mut StagedFile) -> Result<T, PortError>,
        ) -> Result<T, PortError> {
            let mut staged = self
                .staged
                .lock()
                .map_err(|_| PortError::Protocol("test files poisoned".into()))?;
            action(staged.get_mut(id).ok_or(PortError::NotFound)?)
        }
    }

    fn row() -> SessionSummary {
        SessionSummary {
            session_id: SessionId::from_str(SESSION),
            title: None,
            tenant: None,
            state: HostedState::Idle,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        }
    }

    fn hello(epoch: u64) -> HelloAck {
        HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: Vec::new(),
            host_epoch: epoch,
            granted: ClientCaps::OPERATE,
        }
    }

    fn answered_with(effect: CommandEffect, stepup: Option<StepUpChallenge>) -> CommandRunResult {
        CommandRunResult {
            ok: true,
            text: String::new(),
            data: None,
            effect,
            reason_code: None,
            stepup,
        }
    }

    macro_rules! refused {
        ($($name:ident: $params:ty => $reply:ty,)+) => {
            $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
                Box::pin(async { Err(PortError::NotFound) })
            })+
        };
    }

    impl SessionPort for Port {
        fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
            Box::pin(async { Ok(self.ack()) })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(async { Ok(vec![row()]) })
        }
        fn attach(
            &self,
            params: AttachParams,
        ) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
            Box::pin(async move {
                let from = params.from.unwrap_or(Cursor::start(0));
                let session_id = params.session_id.clone();
                self.attaches
                    .lock()
                    .map_err(|_| PortError::Protocol("test recorder poisoned".into()))?
                    .push(params);
                if self.refuses_attach {
                    return Err(PortError::Revoked);
                }
                let ack = AttachAck {
                    session: SessionSummary {
                        session_id,
                        ..row()
                    },
                    granted: self.granted,
                    head: from,
                    replay_from: from,
                    host_epoch: self.epoch,
                };
                let frames = self
                    .frames
                    .lock()
                    .map_err(|_| PortError::Protocol("test frames poisoned".into()))?
                    .take();
                let frames: Box<dyn FrameSource> = match frames {
                    Some(frames) => Box::new(Frames(frames)),
                    None => Box::new(OpenStream),
                };
                Ok((ack, frames))
            })
        }
        fn submit(&self, params: SubmitParams) -> PortFuture<'_, SubmitResult> {
            Box::pin(async move {
                self.submits
                    .lock()
                    .map_err(|_| PortError::Protocol("test recorder poisoned".into()))?
                    .push(params);
                if self.loses_submit {
                    return Err(PortError::Transport("reply lost".into()));
                }
                Ok(SubmitResult::Accepted { position: 1 })
            })
        }
        fn file_begin(&self, params: FileBeginParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move {
                let file_id = params.name.clone();
                self.staged
                    .lock()
                    .map_err(|_| PortError::Protocol("test files poisoned".into()))?
                    .entry(file_id.clone())
                    .or_insert(StagedFile {
                        begin: params,
                        chunks: Vec::new(),
                        finished: false,
                    });
                let offset = self.on_file(&file_id, |file| Ok(file.stored()))?;
                Ok(FileUploadState { file_id, offset })
            })
        }
        fn file_chunk(&self, params: FileChunkParams) -> PortFuture<'_, FileUploadState> {
            Box::pin(async move {
                let encoded = params.data_b64.trim_end_matches('=').len() as u64;
                let (count, offset) = self.on_file(&params.file_id, |file| {
                    file.chunks.push((params.offset, encoded * 3 / 4));
                    Ok((file.chunks.len(), file.stored()))
                })?;
                if count > self.answers {
                    return std::future::pending().await;
                }
                Ok(FileUploadState {
                    file_id: params.file_id,
                    offset,
                })
            })
        }
        fn file_finish(&self, params: FileFinishParams) -> PortFuture<'_, SessionFileRef> {
            Box::pin(async move {
                self.on_file(&params.file_id, |file| {
                    file.finished = true;
                    Ok(SessionFileRef {
                        file_id: params.file_id.clone(),
                        name: file.begin.name.clone(),
                        mime: file.begin.mime.clone(),
                        size_bytes: file.begin.size_bytes,
                        sha256: file.begin.sha256.clone(),
                    })
                })
            })
        }
        fn respond(&self, _: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
            self.responds.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(RespondResult::Resolved) })
        }
        fn projects(&self, _: ProjectsParams) -> PortFuture<'_, ProjectsResult> {
            let answer = match &self.share {
                Some(Ok(mode)) => Ok(ProjectsResult {
                    projects: Vec::new(),
                    next_cursor: None,
                    share: ShareInfo {
                        mode: *mode,
                        tier: harw_types::PermissionTier::Owner,
                    },
                }),
                Some(Err(error)) => Err(error.clone()),
                None => Err(PortError::Protocol("not served by this port".into())),
            };
            Box::pin(std::future::ready(answer))
        }
        fn rename(&self, params: RenameParams) -> PortFuture<'_, SessionRow> {
            Box::pin(async move {
                let row = SessionRow {
                    session_id: params.session_id.clone(),
                    title: Some(params.title.trim().to_owned()),
                    project_key: None,
                    updated_at: jiff::Timestamp::UNIX_EPOCH,
                    turns: None,
                    state: HostedState::Idle,
                    attached: 1,
                    model: None,
                    origin: RowOrigin::Hosted,
                    purpose: SessionRowPurpose::Unknown,
                    continuable: true,
                    reason: None,
                    holder: None,
                    last_origin: None,
                    first_message: None,
                    memory: None,
                };
                self.renames
                    .lock()
                    .map_err(|_| PortError::Protocol("test recorder poisoned".into()))?
                    .push(params);
                Ok(row)
            })
        }
        fn create(&self, params: CreateParams) -> PortFuture<'_, SessionSummary> {
            Box::pin(async move {
                self.creates
                    .lock()
                    .map_err(|_| PortError::Protocol("test recorder poisoned".into()))?
                    .push(params);
                if self.loses_create {
                    return Err(PortError::Transport("reply lost".into()));
                }
                Ok(SessionSummary {
                    session_id: SessionId::from_str(FORK),
                    ..row()
                })
            })
        }
        fn create_in(&self, params: CreateInParams) -> PortFuture<'_, SessionSummary> {
            Box::pin(async move {
                self.created_in
                    .lock()
                    .map_err(|_| PortError::Protocol("test recorder poisoned".into()))?
                    .push(params);
                Ok(SessionSummary {
                    session_id: SessionId::from_str(FORK),
                    ..row()
                })
            })
        }
        fn history(&self, params: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
            Box::pin(async move {
                if params.limit > self.largest_page {
                    return Err(PortError::Protocol("message too large".into()));
                }
                let transcript = self
                    .transcript
                    .lock()
                    .map_err(|_| PortError::Protocol("test transcript poisoned".into()))?;
                let end = transcript
                    .iter()
                    .take_while(|frame| frame.cursor.durable <= params.before.durable)
                    .count();
                let start = end.saturating_sub(params.limit as usize);
                Ok(transcript[start..end].to_vec())
            })
        }
        fn set_model(&self, params: SetModelParams) -> PortFuture<'_, ()> {
            self.controlled(format!("set_model {}", params.model), Ok(()))
        }
        fn catalog_get(
            &self,
            _: CatalogGetParams,
        ) -> PortFuture<'_, harw_protocol::session_wire::CatalogResult> {
            let catalog = harw_protocol::session_wire::CatalogResult {
                providers: Vec::new(),
                models: Vec::new(),
                roles: Vec::new(),
                live: CatalogLive {
                    provider: None,
                    model: None,
                },
                note: String::new(),
            };
            self.controlled("catalog_get".into(), Ok(catalog))
        }
        fn commands_list(
            &self,
            _: CommandsListParams,
        ) -> PortFuture<'_, harw_protocol::session_wire::CommandsListResult> {
            let settings = CommandEntry {
                name: "settings".into(),
                aliases: Vec::new(),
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
            Box::pin(std::future::ready(Ok(
                harw_protocol::session_wire::CommandsListResult {
                    commands: vec![settings],
                    rev: String::new(),
                },
            )))
        }
        fn command_run(&self, params: CommandRunParams) -> PortFuture<'_, CommandRunResult> {
            self.controlled(
                format!("command_run {}", params.line),
                Ok(answered_with(CommandEffect::Applied, None)),
            )
        }
        fn config_set(&self, params: ConfigSetParams) -> PortFuture<'_, CommandRunResult> {
            self.controlled(
                format!("config_set {} {}", params.key, params.value),
                Ok(answered_with(
                    CommandEffect::StepupRequired,
                    self.challenge.clone(),
                )),
            )
        }
        fn config_reset(&self, params: ConfigResetParams) -> PortFuture<'_, CommandRunResult> {
            self.controlled(
                format!("config_reset {}", params.key),
                Ok(answered_with(
                    CommandEffect::StepupRequired,
                    self.challenge.clone(),
                )),
            )
        }
        fn stepup_confirm(&self, params: StepUpConfirmParams) -> PortFuture<'_, CommandRunResult> {
            let result = if self.loses_confirm {
                Err(PortError::Transport("reply lost".into()))
            } else {
                Ok(answered_with(CommandEffect::NextSession, None))
            };
            self.controlled(
                format!("stepup_confirm {} {}", params.stepup_id, params.hash),
                result,
            )
        }
        fn stepup_cancel(&self, params: StepUpCancelParams) -> PortFuture<'_, ()> {
            self.controlled(format!("stepup_cancel {}", params.stepup_id), Ok(()))
        }
        fn device_access(&self, _: device_access::Command) -> PortFuture<'_, device_access::Reply> {
            self.access.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(PortError::NotFound) })
        }
        fn agents_list(&self, _: AgentsListParams) -> PortFuture<'_, AgentsListResult> {
            let running = [SESSION, FORK].map(|session| RunningAgent {
                agent_id: format!("agent-of-{session}"),
                session_id: SessionId::from_str(session),
                parent: None,
                role: "worker".into(),
                model: None,
                state: "running".into(),
                current_tool: None,
                started_ms: 0,
                tool_calls: 0,
                can_stop: true,
            });
            Box::pin(std::future::ready(Ok(AgentsListResult {
                running: running.into(),
                library: Vec::new(),
                startable: Vec::new(),
                selected: Vec::new(),
            })))
        }
        fn agent_graph(&self, _: AgentGraphParams) -> PortFuture<'_, AgentGraph> {
            let refusal = self.graph_refusal.clone();
            Box::pin(async move {
                match refusal {
                    Some(error) => Err(error),
                    None => std::future::pending().await,
                }
            })
        }
        refused! {
            detach: SessionId => (),
            interrupt: InterruptParams => (),
            resume: SessionId => (),
            close: SessionId => (),
            set_mode: SetModeParams => (),
            set_effort: SetEffortParams => (),
        }
    }

    struct Schedule {
        id: usize,
        due: Notify,
        failed: AtomicUsize,
    }

    fn schedule(id: usize) -> Arc<Schedule> {
        Arc::new(Schedule {
            id,
            due: Notify::new(),
            failed: AtomicUsize::new(0),
        })
    }

    impl ConnectionRenewal for Schedule {
        fn connection(&self) -> usize {
            self.id
        }
        fn due(&self) -> RenewalWait<'_> {
            Box::pin(self.due.notified())
        }
        fn failed(&self) {
            self.failed.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Receipt;
    impl HostedMutation for Receipt {
        fn settled(self: Box<Self>) -> Result<(), PortError> {
            Ok(())
        }
    }

    /// Hands out its connections in order; without one left the dial fails.
    /// Counts the receipts it wrote.
    #[derive(Default)]
    struct Source(
        Mutex<std::collections::VecDeque<HostedConnection>>,
        Arc<AtomicUsize>,
    );

    impl HostedConnector for Source {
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
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Receipt))
        }
        fn receipts(&self) -> Result<Vec<String>, PortError> {
            Ok(Vec::new())
        }
        fn review(&self, _: &str) -> Result<(), PortError> {
            Ok(())
        }
        fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>> {
            Box::pin(async { Err(PortError::NotFound) })
        }
        fn connect_renewable(&self) -> PortFuture<'_, HostedConnection> {
            Box::pin(async {
                self.0
                    .lock()
                    .map_err(|_| PortError::Protocol("test source poisoned".into()))?
                    .pop_front()
                    .ok_or_else(|| PortError::Transport("no connection left".into()))
            })
        }
    }

    fn connected(port: &Arc<Port>, renewal: &Arc<Schedule>) -> Connected {
        Connected {
            port: port.clone(),
            hello: port.ack(),
            plan_status_offered: false,
            renewal: Some(renewal.clone()),
        }
    }

    struct Rig {
        ops: RemoteSessionOps,
        events: mpsc::Receiver<DriverEvent>,
        renewal: Arc<Schedule>,
        reference: AttachmentRef,
        shown: Cursor,
        receipts: Arc<AtomicUsize>,
    }

    impl Rig {
        fn connection(&self) -> Option<usize> {
            let renewal = self.ops.connection.as_ref()?.renewal.as_ref()?;
            Some(renewal.connection())
        }
    }

    /// Attached on connection 1 with one durable frame delivered.
    async fn rig(first: &Arc<Port>) -> TestResult<Rig> {
        let (updates, mut events) = mpsc::channel(8);
        let source = Source::default();
        let receipts = source.1.clone();
        let mut ops = RemoteSessionOps::new(Arc::new(source), Visit::new(), updates);
        let renewal = schedule(1);
        ops.connection = Some(connected(first, &renewal));
        let session = ops.reference(SessionId::from_str(SESSION));
        ops.open(session, false, None)
            .await
            .map_err(ctx("attach"))?;
        let Ok(DriverEvent::Attached(attached)) = events.try_recv() else {
            return Err(TestError::Missing("first attachment"));
        };
        let shown = Cursor {
            durable: 1,
            live: 2,
            ..Cursor::start(0)
        };
        ops.on_frame(FrameEnvelope {
            session_id: SessionId::from_str(SESSION),
            cursor: shown,
            frame: SessionFrame::Turn(TurnEvent::PlanUpdated {
                plan_id: "release".into(),
                revision: 6,
                summary: "prepare".into(),
            }),
        })
        .await;
        let Ok(DriverEvent::Frame(..)) = events.try_recv() else {
            return Err(TestError::Missing("delivered frame"));
        };
        Ok(Rig {
            ops,
            events,
            renewal,
            reference: attached.reference,
            shown,
            receipts,
        })
    }

    #[tokio::test]
    async fn the_successor_resumes_at_the_delivered_cursor_and_releases_the_old_port() -> TestResult
    {
        let first = port(EPOCH, false);
        let mut rig = rig(&first).await?;
        let released = Arc::downgrade(&first);
        drop(first);
        let second = port(EPOCH, false);
        rig.ops.renewed(Ok(connected(&second, &schedule(2)))).await;

        let Ok(DriverEvent::Attached(next)) = rig.events.try_recv() else {
            return Err(TestError::Missing("renewed attachment"));
        };
        assert!(!next.reset);
        assert_eq!(next.reference.session, rig.reference.session);
        assert!(!next.reference.same(&rig.reference));
        assert!(rig.events.try_recv().is_err());
        assert_eq!(rig.connection(), Some(2));
        assert_eq!(rig.renewal.failed.load(Ordering::SeqCst), 0);
        assert_eq!(released.strong_count(), 0);
        let attaches = second.attaches.lock().map_err(ctx("attaches"))?;
        let [attach] = attaches.as_slice() else {
            return Err(TestError::Missing("exactly one attach"));
        };
        assert_eq!(attach.from, Some(rig.shown));
        assert!(second.submits.lock().map_err(ctx("submits"))?.is_empty());
        assert_eq!(second.responds.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_successor_leaves_the_live_connection_untouched() -> TestResult {
        for case in [
            "dial denied",
            "dial revoked",
            "no schedule",
            "same connection",
            "other epoch",
            "attach refused",
        ] {
            let first = port(EPOCH, false);
            let mut rig = rig(&first).await?;
            let second = port(
                EPOCH + u64::from(case == "other epoch"),
                case == "attach refused",
            );
            let candidate = match case {
                "dial denied" => Err(PortError::Denied("refused".into())),
                "dial revoked" => Err(PortError::Revoked),
                "no schedule" => Ok(Connected {
                    renewal: None,
                    ..connected(&second, &schedule(2))
                }),
                "same connection" => Ok(connected(&second, &schedule(1))),
                _ => Ok(connected(&second, &schedule(2))),
            };
            rig.ops.renewed(candidate).await;

            assert_eq!(rig.connection(), Some(1), "{case}");
            let selected = rig
                .ops
                .selected
                .as_ref()
                .ok_or(TestError::Missing("selected session"))?;
            assert!(selected.frames.is_some(), "{case}");
            assert!(selected.reference.same(&rig.reference), "{case}");
            assert_eq!(rig.renewal.failed.load(Ordering::SeqCst), 1, "{case}");
            assert!(rig.events.try_recv().is_err(), "{case}");
            assert!(!rig.ops.revoked, "{case}");
            assert!(rig.ops.recover_at.is_none(), "{case}");
            assert_eq!(
                second.attaches.lock().map_err(ctx("attaches"))?.len(),
                usize::from(case == "attach refused"),
                "{case}"
            );
            assert_eq!(
                first.attaches.lock().map_err(ctx("attaches"))?.len(),
                1,
                "{case}"
            );
        }
        Ok(())
    }

    fn deciding() -> Arc<Port> {
        Arc::new(Port {
            features: vec![device_access::FEATURE.to_owned()],
            ..bare(EPOCH, false)
        })
    }

    /// Every announcement about device access that is waiting.
    fn announced(rig: &mut Rig) -> Vec<Option<Arc<dyn AccessSource>>> {
        let mut found = Vec::new();
        while let Ok(event) = rig.events.try_recv() {
            if let DriverEvent::Access(visit, source) = event {
                assert!(visit.same(&rig.ops.scope));
                found.push(source);
            }
        }
        found
    }

    #[tokio::test]
    async fn device_requests_always_use_the_live_connection() -> TestResult {
        let (first, second) = (deciding(), deciding());
        let mut rig = rig(&first).await?;
        let renewal = rig.renewal.clone();
        rig.ops.redial(Ok(connected(&first, &renewal))).await;
        let Some(Some(source)) = announced(&mut rig).pop() else {
            return Err(TestError::Missing("offered source"));
        };
        let command = || -> TestResult<device_access::Command> {
            Ok(device_access::Command::Get {
                id: device_access::RequestId::parse(&"a".repeat(32)).map_err(ctx("request"))?,
            })
        };
        assert!(source.call(command()?).await.is_err());
        assert_eq!(first.access.load(Ordering::SeqCst), 1);

        // The renewal replaces the connection below the same source.
        rig.ops.renewed(Ok(connected(&second, &schedule(2)))).await;
        assert!(announced(&mut rig).is_empty());
        assert!(source.call(command()?).await.is_err());
        assert_eq!(first.access.load(Ordering::SeqCst), 1);
        assert_eq!(second.access.load(Ordering::SeqCst), 1);

        // Nothing is sent without a connection.
        rig.ops.disconnect();
        assert!(matches!(
            source.call(command()?).await,
            Err(PortError::Transport(_))
        ));
        assert_eq!(second.access.load(Ordering::SeqCst), 1);

        // The host no longer grants the feature.
        let plain = port(EPOCH, false);
        rig.ops.redial(Ok(connected(&plain, &schedule(3)))).await;
        assert!(matches!(announced(&mut rig).as_slice(), [None]));
        assert!(source.call(command()?).await.is_err());
        assert_eq!(plain.access.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_host_without_device_requests_is_never_announced() -> TestResult {
        let first = port(EPOCH, false);
        let mut rig = rig(&first).await?;
        rig.ops.redial(Ok(connected(&first, &schedule(1)))).await;
        assert!(announced(&mut rig).is_empty());
        Ok(())
    }

    fn graph_port(features: &[&str], graph_refusal: Option<PortError>) -> Arc<Port> {
        Arc::new(Port {
            features: features.iter().map(|name| (*name).to_owned()).collect(),
            graph_refusal,
            ..bare(EPOCH, false)
        })
    }

    #[tokio::test]
    async fn agents_are_read_in_the_granted_form_only() -> TestResult {
        const NONE: &[&str] = &[];
        const LIST: &[&str] = &[features::OVERVIEW];
        const GRAPH: &[&str] = &[features::OVERVIEW, features::AGENT_GRAPH_V1];
        let denied = || Some(PortError::Denied("refused".into()));
        let lost = || Some(PortError::Transport("lost".into()));
        for (features, refusal, expected) in [
            (NONE, None, "unsupported"),
            (LIST, denied(), "agent-of-s-renewal"),
            (GRAPH, denied(), "refused"),
            (GRAPH, lost(), "failed"),
        ] {
            let port = graph_port(features, refusal);
            let mut rig = rig(&port).await?;
            let view = Arc::new(());
            let ticket = Arc::downgrade(&view);
            rig.ops
                .on_action(Action::AgentGraph(
                    rig.reference.clone(),
                    None,
                    ticket.clone(),
                ))
                .await;
            let watch = rig
                .ops
                .watching
                .as_mut()
                .ok_or(TestError::Missing("agents read"))?;
            let answer = (&mut watch.step).await;
            rig.ops.on_agents(answer).await;
            let Ok(DriverEvent::AgentGraph(answered, answer)) = rig.events.try_recv() else {
                return Err(TestError::Missing("agents answer"));
            };
            assert!(answered.ptr_eq(&ticket));
            let shown = match answer {
                AgentsAnswer::Flat(agents) => agents
                    .iter()
                    .map(|agent| agent.agent_id.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                AgentsAnswer::Unsupported => "unsupported".into(),
                AgentsAnswer::Refused => "refused".into(),
                AgentsAnswer::Failed => "failed".into(),
                AgentsAnswer::Graph(_) => "graph".into(),
            };
            assert_eq!(shown, expected);
            // Nothing of it touches the chat.
            assert_eq!(rig.connection(), Some(1));
            assert!(!rig.ops.revoked && rig.ops.recover_at.is_none());
            assert!(rig.events.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_read_of_the_agents_ends_with_its_view_or_connection() -> TestResult {
        let first = graph_port(&[features::OVERVIEW, features::AGENT_GRAPH_V1], None);
        let mut rig = rig(&first).await?;
        let view = Arc::new(());
        let ask = |rig: &Rig, view: &Arc<()>| {
            Action::AgentGraph(rig.reference.clone(), None, Arc::downgrade(view))
        };
        let closed = ask(&rig, &Arc::new(()));
        rig.ops.on_action(closed).await;
        assert!(rig.ops.watching.is_none());

        // A renewal asks the new connection, which grants less here.
        let action = ask(&rig, &view);
        rig.ops.on_action(action).await;
        let second = graph_port(&[], None);
        rig.ops.renewed(Ok(connected(&second, &schedule(2)))).await;
        let watch = rig
            .ops
            .watching
            .as_mut()
            .ok_or(TestError::Missing("agents read"))?;
        assert!(matches!((&mut watch.step).await, AgentsAnswer::Unsupported));
        rig.ops.disconnect();
        assert!(rig.ops.watching.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_frame_arrives_while_the_agents_are_read() -> TestResult {
        let (frames, incoming) = mpsc::unbounded_channel();
        let port = Arc::new(Port {
            features: vec![
                features::OVERVIEW.to_owned(),
                features::AGENT_GRAPH_V1.to_owned(),
            ],
            frames: Mutex::new(Some(incoming)),
            ..bare(EPOCH, false)
        });
        let connection = HostedConnection {
            port,
            renewal: None,
        };
        let source = Source(Mutex::new([connection].into()), Arc::default());
        let mut driver = Driver::start(Arc::new(source), Some(SESSION.into()));
        let attachment = attached(&mut driver).await?;
        let view = Arc::new(());
        driver
            .send(
                &driver.initial_visit,
                Action::AgentGraph(attachment.reference, None, Arc::downgrade(&view)),
            )
            .map_err(|_| TestError::Missing("hosted request queue"))?;
        frames
            .send(FrameEnvelope {
                session_id: SessionId::from_str(SESSION),
                cursor: Cursor {
                    durable: 1,
                    ..Cursor::start(0)
                },
                frame: SessionFrame::Turn(TurnEvent::PlanUpdated {
                    plan_id: "release".into(),
                    revision: 6,
                    summary: "prepare".into(),
                }),
            })
            .map_err(ctx("frame"))?;
        loop {
            match event(&mut driver).await? {
                DriverEvent::Frame(..) => break,
                DriverEvent::AgentGraph(..) => return Err(TestError::Missing("pending read")),
                _ => {}
            }
        }
        driver.finish().await;
        Ok(())
    }

    async fn event(driver: &mut Driver) -> TestResult<DriverEvent> {
        tokio::time::timeout(Duration::from_secs(3), driver.events.recv())
            .await
            .map_err(ctx("hosted fixture deadline"))?
            .ok_or(TestError::Missing("hosted driver event"))
    }

    async fn attached(driver: &mut Driver) -> TestResult<Attached> {
        loop {
            if let DriverEvent::Attached(attachment) = event(driver).await? {
                return Ok(attachment);
            }
        }
    }

    #[tokio::test]
    async fn a_due_renewal_moves_new_input_only() -> TestResult {
        let (first, second) = (port(EPOCH, false), port(EPOCH, false));
        let renewal = schedule(1);
        let source = Source(
            Mutex::new(
                [
                    HostedConnection {
                        port: first.clone(),
                        renewal: Some(renewal.clone()),
                    },
                    HostedConnection {
                        port: second.clone(),
                        renewal: Some(schedule(2)),
                    },
                ]
                .into(),
            ),
            Arc::default(),
        );
        let mut driver = Driver::start(Arc::new(source), Some(SESSION.into()));
        let prior = attached(&mut driver).await?;
        let head = prior
            .ready_head
            .ok_or(TestError::Missing("observed durable head"))?;
        renewal.due.notify_one();
        let current = attached(&mut driver).await?;
        for (reference, text) in [
            (prior.reference, "old attachment"),
            (current.reference, "new attachment"),
        ] {
            driver
                .send(
                    &driver.initial_visit,
                    Action::Submit(reference, head, text.into()),
                )
                .map_err(|_| TestError::Missing("hosted request queue"))?;
        }
        let mut refused = Vec::new();
        loop {
            match event(&mut driver).await? {
                DriverEvent::SubmitRefused(_, text) => refused.push(text),
                DriverEvent::Notice(message) if message.contains("Queued at position") => break,
                _ => {}
            }
        }
        driver.finish().await;
        assert_eq!(refused, ["old attachment"]);
        assert!(first.submits.lock().map_err(ctx("submits"))?.is_empty());
        let submits = second.submits.lock().map_err(ctx("submits"))?;
        let [submit] = submits.as_slice() else {
            return Err(TestError::Missing("exactly one submit"));
        };
        assert_eq!(submit.text, "new attachment");
        assert_eq!(renewal.failed.load(Ordering::SeqCst), 0);
        Ok(())
    }

    const DRAFT: &str = "read @long.txt";
    const LONG: usize = SESSION_FILE_CHUNK_BYTES * 2 + 10;

    fn opened(folder: &tempfile::TempDir, name: &str, content: &[u8]) -> TestResult<OpenedMention> {
        std::fs::write(folder.path().join(name), content).map_err(ctx("fixture file"))?;
        crate::mention::open_mention(name, folder.path())
            .map_err(|_| TestError::Missing("opened fixture file"))
    }

    fn folder() -> TestResult<tempfile::TempDir> {
        tempfile::tempdir().map_err(ctx("temporary folder"))
    }

    impl Rig {
        async fn send_files(&mut self, files: Vec<OpenedMention>) {
            let action =
                Action::SubmitFiles(self.reference.clone(), self.shown, DRAFT.into(), files);
            self.ops.on_action(action).await;
        }

        /// Runs one step of the transfer; `false` when it ended.
        async fn step(&mut self) -> TestResult<bool> {
            let Some(running) = self.ops.transfer.as_mut() else {
                return Ok(false);
            };
            let result = tokio::time::timeout(Duration::from_secs(3), running.transfer.next())
                .await
                .map_err(ctx("transfer step"))?;
            self.ops.on_step(result).await;
            Ok(true)
        }

        fn drain(&mut self) -> Vec<DriverEvent> {
            std::iter::from_fn(|| self.events.try_recv().ok()).collect()
        }

        async fn finish(&mut self) -> TestResult<Vec<DriverEvent>> {
            let mut events = self.drain();
            while self.step().await? {
                events.extend(self.drain());
            }
            Ok(events)
        }
    }

    /// The drafts that returned to the composer.
    fn returned(events: &[DriverEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::SubmitRefused(_, text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn last_note(events: &[DriverEvent]) -> Option<&TransferNote> {
        events.iter().rev().find_map(|event| match event {
            DriverEvent::Transfer(_, note) => Some(note),
            _ => None,
        })
    }

    #[tokio::test]
    async fn a_renewal_during_an_upload_sends_every_byte_and_the_message_once() -> TestResult {
        let (folder, staged) = (folder()?, Staged::default());
        let first = Arc::new(Port {
            answers: 1,
            ..offering(&staged)
        });
        let second = Arc::new(offering(&staged));
        let mut rig = rig(&first).await?;
        rig.send_files(vec![opened(&folder, "long.txt", &vec![7; LONG])?])
            .await;
        // Hash, begin and the first chunk. The second chunk arrives, but its
        // answer is lost with the old connection.
        for _ in 0..3 {
            assert!(rig.step().await?);
        }
        let running = rig
            .ops
            .transfer
            .as_mut()
            .ok_or(TestError::Missing("running upload"))?;
        let silent = tokio::time::timeout(Duration::from_millis(20), running.transfer.next()).await;
        assert!(silent.is_err());
        let mut events = rig.drain();
        rig.ops.renewed(Ok(connected(&second, &schedule(2)))).await;
        assert_eq!(rig.connection(), Some(2));
        events.extend(rig.finish().await?);

        assert!(returned(&events).is_empty());
        assert_eq!(last_note(&events), Some(&TransferNote::Ended));
        let staged = staged.lock().map_err(ctx("staged files"))?;
        let file = staged
            .get("long.txt")
            .ok_or(TestError::Missing("staged file"))?;
        let chunk = SESSION_FILE_CHUNK_BYTES as u64;
        assert_eq!(file.chunks, [(0, chunk), (chunk, chunk), (2 * chunk, 10)]);
        assert!(file.finished);
        assert!(first.submits.lock().map_err(ctx("submits"))?.is_empty());
        let submits = second.submits.lock().map_err(ctx("submits"))?;
        let [submit] = submits.as_slice() else {
            return Err(TestError::Missing("exactly one submit"));
        };
        assert_eq!(submit.text, DRAFT);
        assert_eq!(submit.files, ["long.txt"]);
        assert!(submit.images.is_empty());
        assert_eq!(second.responds.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_renewal_leaves_the_upload_on_its_connection() -> TestResult {
        let (folder, staged) = (folder()?, Staged::default());
        let first = Arc::new(offering(&staged));
        let mut rig = rig(&first).await?;
        rig.send_files(vec![opened(&folder, "long.txt", &vec![7; LONG])?])
            .await;
        for _ in 0..3 {
            assert!(rig.step().await?);
        }
        let refusing = Arc::new(Port {
            refuses_attach: true,
            ..offering(&staged)
        });
        rig.ops
            .renewed(Ok(connected(&refusing, &schedule(2))))
            .await;
        assert_eq!(rig.connection(), Some(1));
        rig.finish().await?;
        assert_eq!(first.submits.lock().map_err(ctx("submits"))?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_host_without_the_feature_gets_nothing_and_the_draft_returns() -> TestResult {
        let folder = folder()?;
        let first = port(EPOCH, false);
        let mut rig = rig(&first).await?;
        rig.send_files(vec![opened(&folder, "long.txt", b"abc")?])
            .await;
        let events = rig.finish().await?;
        assert_eq!(returned(&events), [DRAFT]);
        assert_eq!(last_note(&events), Some(&TransferNote::FilesUnsupported));
        assert!(first.staged.lock().map_err(ctx("staged files"))?.is_empty());
        assert!(first.submits.lock().map_err(ctx("submits"))?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn images_have_no_client_limit_and_files_keep_the_wire_limit() -> TestResult {
        let (folder, staged) = (folder()?, Staged::default());
        let first = Arc::new(offering(&staged));
        let mut mixed = rig(&first).await?;
        let mut files = Vec::new();
        for number in 0..6 {
            files.push(opened(
                &folder,
                &format!("{number}.png"),
                b"\x89PNG\r\n\x1a\n",
            )?);
        }
        files.insert(3, opened(&folder, "empty.txt", b"")?);
        mixed.send_files(files).await;
        let events = mixed.finish().await?;
        assert!(returned(&events).is_empty());
        {
            let submits = first.submits.lock().map_err(ctx("submits"))?;
            let [submit] = submits.as_slice() else {
                return Err(TestError::Missing("exactly one submit"));
            };
            let images: Vec<_> = submit
                .images
                .iter()
                .filter_map(|image| image.file_id.as_deref())
                .collect();
            assert_eq!(
                images,
                ["0.png", "1.png", "2.png", "3.png", "4.png", "5.png"]
            );
            assert_eq!(submit.files, ["empty.txt"]);
        }

        let second = Arc::new(offering(&Staged::default()));
        let mut many = rig(&second).await?;
        let mut files = Vec::new();
        for number in 0..17 {
            files.push(opened(&folder, &format!("{number}.txt"), b"abc")?);
        }
        many.send_files(files).await;
        let events = many.finish().await?;
        assert_eq!(returned(&events), [DRAFT]);
        assert_eq!(
            last_note(&events),
            Some(&TransferNote::TooMany { limit: 16 })
        );
        assert!(
            second
                .staged
                .lock()
                .map_err(ctx("staged files"))?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_file_changed_before_the_upload_is_not_sent() -> TestResult {
        let (folder, staged) = (folder()?, Staged::default());
        let first = Arc::new(offering(&staged));
        let mut rig = rig(&first).await?;
        let file = opened(&folder, "long.txt", b"abc")?;
        std::fs::write(folder.path().join("long.txt"), b"abcdef").map_err(ctx("later change"))?;
        rig.send_files(vec![file]).await;
        let events = rig.finish().await?;
        assert_eq!(returned(&events), [DRAFT]);
        assert!(matches!(
            last_note(&events),
            Some(TransferNote::Unreadable { name }) if name == "long.txt"
        ));
        assert!(staged.lock().map_err(ctx("staged files"))?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_approval_during_the_upload_keeps_the_draft() -> TestResult {
        let (folder, staged) = (folder()?, Staged::default());
        let first = Arc::new(offering(&staged));
        let mut rig = rig(&first).await?;
        rig.send_files(vec![opened(&folder, "long.txt", b"abc")?])
            .await;
        assert!(rig.step().await?);
        let now = jiff::Timestamp::now();
        let request = ApprovalRequest {
            id: ApprovalId::new(),
            work_id: harw_types::WorkId::new(),
            kind: harw_protocol::ApprovalKind::DynamicTool {
                turn_id: TurnId::new(),
                tool_name: "fs.write".into(),
                arguments: serde_json::json!({ "path": "notes" }),
            },
            summary: "Write the notes".into(),
            risk: harw_types::RiskLevel::Medium,
            requested_at: now,
            timeout_at: ApprovalRequest::default_timeout_at(now),
            decisions: Vec::new(),
        };
        let cursor = rig.shown;
        rig.ops
            .on_frame(FrameEnvelope {
                session_id: SessionId::from_str(SESSION),
                cursor,
                frame: SessionFrame::ApprovalRequested(request),
            })
            .await;
        let events = rig.finish().await?;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, DriverEvent::Frame(..)))
        );
        assert_eq!(returned(&events), [DRAFT]);
        assert!(first.submits.lock().map_err(ctx("submits"))?.is_empty());
        assert_eq!(first.responds.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_submit_reply_after_an_upload_is_neither_repeated_nor_returned() -> TestResult {
        let (folder, staged) = (folder()?, Staged::default());
        let first = Arc::new(Port {
            loses_submit: true,
            ..offering(&staged)
        });
        let mut rig = rig(&first).await?;
        rig.send_files(vec![opened(&folder, "long.txt", b"abc")?])
            .await;
        let events = rig.finish().await?;
        assert!(returned(&events).is_empty());
        assert!(events.iter().any(|event| matches!(
            event,
            DriverEvent::Notice(text) if text.contains("Submit outcome unknown")
        )));
        assert_eq!(first.submits.lock().map_err(ctx("submits"))?.len(), 1);
        assert!(rig.ops.transfer.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn frames_arrive_during_an_upload_and_cancel_returns_the_draft() -> TestResult {
        let (folder, staged) = (folder()?, Staged::default());
        let (frames, stream) = mpsc::unbounded_channel();
        let first = Arc::new(Port {
            answers: 0,
            frames: Mutex::new(Some(stream)),
            ..offering(&staged)
        });
        let source = Source(
            Mutex::new(
                [HostedConnection {
                    port: first.clone(),
                    renewal: Some(schedule(1)),
                }]
                .into(),
            ),
            Arc::default(),
        );
        let mut driver = Driver::start(Arc::new(source), Some(SESSION.into()));
        let shown = attached(&mut driver).await?;
        let head = shown
            .ready_head
            .ok_or(TestError::Missing("observed durable head"))?;
        let files = vec![opened(&folder, "long.txt", b"abc")?];
        driver
            .send(
                &driver.initial_visit,
                Action::SubmitFiles(shown.reference, head, DRAFT.into(), files),
            )
            .map_err(|_| TestError::Missing("hosted request queue"))?;
        loop {
            if let DriverEvent::Transfer(_, TransferNote::Progress { .. }) =
                event(&mut driver).await?
            {
                break;
            }
        }
        frames
            .send(FrameEnvelope {
                session_id: SessionId::from_str(SESSION),
                cursor: Cursor {
                    durable: 1,
                    ..Cursor::start(0)
                },
                frame: SessionFrame::Turn(TurnEvent::PlanUpdated {
                    plan_id: "release".into(),
                    revision: 6,
                    summary: "prepare".into(),
                }),
            })
            .map_err(|_| TestError::Missing("open frame stream"))?;
        loop {
            if let DriverEvent::Frame(..) = event(&mut driver).await? {
                break;
            }
        }
        driver
            .send(&driver.initial_visit, Action::CancelTransfer)
            .map_err(|_| TestError::Missing("hosted request queue"))?;
        let mut drafts = Vec::new();
        loop {
            match event(&mut driver).await? {
                DriverEvent::SubmitRefused(_, text) => drafts.push(text),
                DriverEvent::Transfer(_, TransferNote::Cancelled) => break,
                _ => {}
            }
        }
        driver.finish().await;
        assert_eq!(drafts, [DRAFT]);
        assert!(first.submits.lock().map_err(ctx("submits"))?.is_empty());
        Ok(())
    }

    // --- Rename, fork and reading the transcript ---------------------------

    fn recorded(durable: u64, item: TurnItem) -> FrameEnvelope {
        FrameEnvelope {
            session_id: SessionId::from_str(SESSION),
            cursor: Cursor {
                durable,
                ..Cursor::start(0)
            },
            frame: SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id: TurnId::from_str("t"),
                item,
            }),
        }
    }

    fn text(text: &str) -> Vec<ContentPart> {
        vec![ContentPart::Text { text: text.into() }]
    }

    fn asked(durable: u64, words: &str) -> FrameEnvelope {
        recorded(
            durable,
            TurnItem::UserMessage(UserMessageItem {
                files: Vec::new(),
                file_context: String::new(),
                id: ItemId::from_str(format!("m{durable}")),
                content: text(words),
            }),
        )
    }

    fn answered(durable: u64, words: &str) -> FrameEnvelope {
        recorded(
            durable,
            TurnItem::AssistantMessage(AssistantMessageItem {
                id: ItemId::from_str(format!("m{durable}")),
                content: text(words),
                phase: None,
            }),
        )
    }

    /// Two turns: `m1` asks and `m2` answers, then `m3` and `m4`.
    fn conversation() -> Vec<FrameEnvelope> {
        vec![
            asked(1, "one"),
            answered(2, "two"),
            asked(3, "three"),
            answered(4, "four"),
        ]
    }

    fn talking(share: Option<Result<ShareMode, PortError>>) -> Port {
        Port {
            share,
            transcript: Mutex::new(conversation()),
            ..bare(EPOCH, false)
        }
    }

    fn proof(id: &str, role: DisplayedForkRoleV1, words: &str) -> TestResult<DisplayedForkRowV1> {
        let body = displayed_fork_body_with_files_v1(words, &[], &[]).map_err(ctx("body"))?;
        Ok(DisplayedForkRowV1 {
            item_id: id.into(),
            role,
            body_digest: *ContentDigest::of(&body).as_bytes(),
        })
    }

    impl Rig {
        /// Answers every page until the walk ends, and returns all events.
        async fn read(&mut self) -> TestResult<Vec<DriverEvent>> {
            let mut events = self.drain();
            while let Some(reading) = self.ops.reading.as_mut() {
                let page = tokio::time::timeout(Duration::from_secs(3), &mut reading.step)
                    .await
                    .map_err(ctx("transcript page"))?;
                self.ops.on_page(page).await;
                events.extend(self.drain());
            }
            Ok(events)
        }

        async fn fork(&mut self, before: Option<&str>) -> TestResult<Vec<DriverEvent>> {
            let action = Action::Fork(self.reference.clone(), before.map(ItemId::from_str));
            self.ops.on_action(action).await;
            self.read().await
        }

        async fn export(&mut self) {
            let action = Action::ReadTranscript(self.reference.clone());
            self.ops.on_action(action).await;
        }

        fn running(&mut self) -> TestResult {
            self.ops
                .selected
                .as_mut()
                .ok_or(TestError::Missing("selected session"))?
                .active = Some(TurnId::new());
            Ok(())
        }
    }

    fn notes(events: &[DriverEvent]) -> Vec<&SessionNote> {
        events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::Session(note) => Some(note),
                _ => None,
            })
            .collect()
    }

    /// The answers to an export: the number of items, or the reason.
    fn transcripts(events: &[DriverEvent]) -> Vec<Result<usize, &SessionNote>> {
        events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::Transcript(_, result) => Some(result.as_ref().map(Vec::len)),
                _ => None,
            })
            .collect()
    }

    fn creates(port: &Port) -> TestResult<Vec<CreateParams>> {
        Ok(port.creates.lock().map_err(ctx("creates"))?.clone())
    }

    /// The number of attachments to the new chat.
    fn opened_new_chat(events: &[DriverEvent]) -> usize {
        let new = SessionId::from_str(FORK);
        let opened = events.iter().filter(|event| {
            matches!(event, DriverEvent::Attached(attached) if attached.reference.session.id == new)
        });
        opened.count()
    }

    #[tokio::test]
    async fn a_chat_of_a_project_is_created_once_and_only_with_the_right() -> TestResult {
        let created = |port: &Port| -> TestResult<Vec<CreateInParams>> {
            Ok(port.created_in.lock().map_err(ctx("created_in"))?.clone())
        };
        let port = port(EPOCH, false);
        let mut rig = rig(&port).await?;
        rig.ops
            .on_action(Action::ProjectChat("garden-key".into(), None))
            .await;
        assert_eq!(
            created(&port)?,
            [CreateInParams {
                project_key: "garden-key".into(),
                title: None,
            }]
        );
        assert!(creates(&port)?.is_empty());
        assert_eq!(opened_new_chat(&rig.drain()), 1);

        // An existing chat of the project is only opened.
        let port = self::port(EPOCH, false);
        let mut rig = self::rig(&port).await?;
        let known = SessionId::from_str(FORK);
        rig.ops
            .on_action(Action::ProjectChat("garden-key".into(), Some(known)))
            .await;
        assert!(created(&port)?.is_empty());
        assert_eq!(opened_new_chat(&rig.drain()), 1);

        let port = Arc::new(Port {
            granted: ClientCaps::OBSERVE,
            ..bare(EPOCH, false)
        });
        let mut rig = self::rig(&port).await?;
        rig.ops
            .on_action(Action::ProjectChat("garden-key".into(), None))
            .await;
        assert_eq!(opened_new_chat(&rig.drain()), 0);
        assert_eq!(rig.receipts.load(Ordering::SeqCst), 0);
        assert!(created(&port)?.is_empty() && creates(&port)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_host_without_a_shared_profile_gets_no_change_and_leaves_no_receipt() -> TestResult {
        for (share, expected) in [
            (None, SessionNote::Unsupported),
            (Some(Ok(ShareMode::Off)), SessionNote::Unsupported),
            (Some(Ok(ShareMode::Read)), SessionNote::Unsupported),
            (
                Some(Err(PortError::Transport("slow".into()))),
                SessionNote::Unasked,
            ),
        ] {
            let port = Arc::new(talking(share));
            let mut rig = rig(&port).await?;
            let rename = Action::Rename(rig.reference.clone(), "New".into());
            rig.ops.on_action(rename).await;
            assert_eq!(notes(&rig.drain()), [&expected]);
            let events = rig.fork(None).await?;
            assert_eq!(notes(&events), [&SessionNote::Reading, &expected]);
            assert!(port.renames.lock().map_err(ctx("renames"))?.is_empty());
            assert!(creates(&port)?.is_empty());
            assert_eq!(rig.receipts.load(Ordering::SeqCst), 0);
            assert_eq!(rig.connection(), Some(1), "the chat stays connected");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_rename_is_sent_once_also_when_only_the_query_is_refused() -> TestResult {
        for share in [
            Ok(ShareMode::Continue),
            Err(PortError::Denied("not negotiated on this channel".into())),
        ] {
            let port = Arc::new(talking(Some(share)));
            let mut rig = rig(&port).await?;
            rig.running()?;
            let rename = Action::Rename(rig.reference.clone(), "New title".into());
            rig.ops.on_action(rename).await;
            let events = rig.drain();
            assert!(matches!(
                events.as_slice(),
                [DriverEvent::Renamed(session, title)]
                    if *session == rig.reference.session && title == "New title"
            ));
            assert_eq!(port.renames.lock().map_err(ctx("renames"))?.len(), 1);
            assert_eq!(rig.receipts.load(Ordering::SeqCst), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_idle_fork_proves_every_copied_message_and_opens_the_new_chat() -> TestResult {
        use DisplayedForkRoleV1::{Assistant, User};
        let all = [
            proof("m1", User, "one")?,
            proof("m2", Assistant, "two")?,
            proof("m3", User, "three")?,
            proof("m4", Assistant, "four")?,
        ];
        for (before, count) in [(None, 4), (Some("m3"), 2)] {
            let port = Arc::new(talking(Some(Ok(ShareMode::Continue))));
            let mut rig = rig(&port).await?;
            let events = rig.fork(before).await?;
            let rows = all[..count].to_vec();
            assert_eq!(
                creates(&port)?,
                [CreateParams {
                    workspace: None,
                    title: None,
                    fork_from: Some(ForkFrom {
                        session_id: SessionId::from_str(SESSION),
                        before_item: format!("m{count}"),
                        displayed: Some(DisplayedForkV1 {
                            head: Cursor {
                                live: 0,
                                ..rig.shown
                            },
                            rows,
                            durable_receipt: true,
                        }),
                    }),
                }]
            );
            let fork = SessionId::from_str(FORK);
            assert_eq!(
                notes(&events),
                [&SessionNote::Reading, &SessionNote::Forked(fork.clone())]
            );
            let opened = events.iter().rev().find_map(|event| match event {
                DriverEvent::Attached(attached) => Some(&attached.reference.session.id),
                _ => None,
            });
            assert_eq!(opened, Some(&fork));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_fork_needs_a_message_and_a_known_boundary() -> TestResult {
        for (before, expected) in [
            ("m1", SessionNote::ForkNothing),
            ("m2", SessionNote::Gap),
            ("gone", SessionNote::Gap),
            ("not an id", SessionNote::ForkUnverified),
        ] {
            let port = Arc::new(talking(Some(Ok(ShareMode::Continue))));
            let mut rig = rig(&port).await?;
            let events = rig.fork(Some(before)).await?;
            assert_eq!(notes(&events).last(), Some(&&expected), "{before}");
            assert!(creates(&port)?.is_empty(), "{before}");
        }
        Ok(())
    }

    #[test]
    fn rows_that_cannot_be_proven_are_never_forked() {
        let items = |frames: Vec<FrameEnvelope>| {
            frames
                .into_iter()
                .filter_map(|frame| match frame.frame {
                    SessionFrame::Turn(TurnEvent::ItemAdded { item, .. }) => Some(item),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let long = items((1..=513).map(|durable| asked(durable, "x")).collect());
        assert_eq!(fork_rows(&long, None), Err(SessionNote::ForkTooLong));
        assert_eq!(
            fork_rows(&long[..512], None).map(|rows| rows.len()),
            Ok(512)
        );
        let twice = items(vec![asked(1, "x"), answered(1, "y")]);
        assert_eq!(fork_rows(&twice, None), Err(SessionNote::ForkUnverified));
        let mut linked = items(vec![asked(1, "x")]);
        if let Some(TurnItem::UserMessage(user)) = linked.first_mut() {
            user.content.push(ContentPart::ImageUrl {
                url: "https://example.org/x.png".into(),
                detail: None,
            });
        }
        assert_eq!(fork_rows(&linked, None), Err(SessionNote::ForkUnverified));
    }

    #[tokio::test]
    async fn a_running_chat_forks_only_before_an_own_message() -> TestResult {
        let port = Arc::new(talking(Some(Ok(ShareMode::Continue))));
        let mut rig = rig(&port).await?;
        rig.running()?;
        let events = rig.fork(None).await?;
        assert_eq!(notes(&events), [&SessionNote::Running]);
        assert!(creates(&port)?.is_empty());
        rig.fork(Some("m3")).await?;
        assert_eq!(
            creates(&port)?,
            [CreateParams {
                workspace: None,
                title: None,
                fork_from: Some(ForkFrom {
                    session_id: SessionId::from_str(SESSION),
                    before_item: "m3".into(),
                    displayed: None,
                }),
            }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_fork_reply_is_reported_and_never_repeated() -> TestResult {
        let port = Arc::new(Port {
            loses_create: true,
            ..talking(Some(Ok(ShareMode::Continue)))
        });
        let mut rig = rig(&port).await?;
        let events = rig.fork(None).await?;
        assert!(events.iter().any(|event| matches!(
            event,
            DriverEvent::Notice(text) if text.contains("Fork outcome unknown")
        )));
        assert_eq!(notes(&events), [&SessionNote::Reading]);
        assert_eq!(creates(&port)?.len(), 1);
        assert!(rig.ops.reading.is_none());
        Ok(())
    }

    /// Forty messages, more than one page.
    fn long_transcript() -> Vec<FrameEnvelope> {
        (1..=40).map(|durable| asked(durable, "x")).collect()
    }

    #[tokio::test]
    async fn an_export_reads_every_page_even_in_small_steps() -> TestResult {
        for largest_page in [u32::MAX, 3] {
            let port = Arc::new(Port {
                transcript: Mutex::new(long_transcript()),
                largest_page,
                ..bare(EPOCH, false)
            });
            let mut rig = rig(&port).await?;
            rig.export().await;
            let events = rig.read().await?;
            assert_eq!(transcripts(&events), [Ok(40)]);
            assert_eq!(rig.connection(), Some(1));
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unreadable_or_changed_transcript_yields_no_items() -> TestResult {
        let refusing = Arc::new(Port {
            largest_page: 0,
            ..bare(EPOCH, false)
        });
        let mut unreadable = rig(&refusing).await?;
        unreadable.export().await;
        let events = unreadable.read().await?;
        assert!(matches!(
            transcripts(&events).as_slice(),
            [Err(SessionNote::ReadFailed(_))]
        ));
        assert_eq!(unreadable.connection(), Some(1));

        let port = Arc::new(Port {
            transcript: Mutex::new(long_transcript()),
            ..bare(EPOCH, false)
        });
        let mut changed = rig(&port).await?;
        changed.export().await;
        let reading = changed
            .ops
            .reading
            .as_mut()
            .ok_or(TestError::Missing("running walk"))?;
        let page = (&mut reading.step).await;
        changed.ops.on_page(page).await;
        port.transcript
            .lock()
            .map_err(ctx("transcript"))?
            .push(asked(41, "later"));
        let events = changed.read().await?;
        assert_eq!(transcripts(&events), [Err(&SessionNote::Gap)]);
        Ok(())
    }

    #[tokio::test]
    async fn only_one_walk_runs_and_only_on_an_idle_chat() -> TestResult {
        let port = Arc::new(talking(Some(Ok(ShareMode::Continue))));
        let mut rig = rig(&port).await?;
        rig.export().await;
        rig.export().await;
        assert_eq!(transcripts(&rig.drain()), [Err(&SessionNote::Busy)]);
        assert_eq!(transcripts(&rig.read().await?), [Ok(4)]);
        rig.running()?;
        rig.export().await;
        assert_eq!(transcripts(&rig.drain()), [Err(&SessionNote::Running)]);
        assert!(rig.ops.reading.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_walk_ends_with_its_chat() -> TestResult {
        for case in ["lost", "switch", "attach", "revoked"] {
            let port = Arc::new(talking(Some(Ok(ShareMode::Continue))));
            let mut rig = rig(&port).await?;
            rig.export().await;
            match case {
                "lost" => rig.ops.lost(Duration::ZERO).await,
                "switch" => {
                    let next = Action::Switch(Arc::new(Source::default()));
                    rig.ops.on_action(next).await;
                }
                "attach" => {
                    let other = rig.ops.reference(SessionId::from_str("s-other"));
                    rig.ops.on_action(Action::Attach(other)).await;
                }
                _ => rig.ops.on_page(Err(PortError::Revoked)).await,
            }
            assert!(rig.ops.reading.is_none(), "{case}");
            let events = rig.drain();
            assert_eq!(transcripts(&events), [Err(&SessionNote::Stopped)], "{case}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_renewal_asks_for_the_pending_page_on_the_new_connection() -> TestResult {
        let first = port(EPOCH, false);
        let second = Arc::new(talking(Some(Ok(ShareMode::Continue))));
        let mut rig = rig(&first).await?;
        rig.export().await;
        rig.ops.renewed(Ok(connected(&second, &schedule(2)))).await;
        assert_eq!(rig.connection(), Some(2));
        assert_eq!(transcripts(&rig.read().await?), [Ok(4)]);
        Ok(())
    }

    /// A challenge for `/settings set tui.theme dark`.
    fn challenge(id: char, seconds: i64) -> TestResult<StepUpChallenge> {
        Ok(StepUpChallenge {
            stepup_id: id.to_string().repeat(32),
            action: "config.set".into(),
            target: "tui.theme".into(),
            text: "config.set tui.theme: auto -> dark".into(),
            nonce: "1".repeat(64),
            hash: "2".repeat(64),
            expires_at: jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_secs(seconds))
                .map_err(ctx("expiry"))?,
        })
    }

    /// A host that lets this connection change its settings.
    fn confirming() -> TestResult<Port> {
        Ok(Port {
            features: vec![features::STEPUP.to_owned()],
            granted: ClientCaps::ALL,
            challenge: Some(challenge('a', 60)?),
            ..bare(EPOCH, false)
        })
    }

    fn calls(port: &Port) -> TestResult<Vec<String>> {
        Ok(port.control.lock().map_err(ctx("calls"))?.clone())
    }

    fn controls(events: &[DriverEvent]) -> Vec<&ControlNote> {
        events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::Control(note) => Some(note),
                _ => None,
            })
            .collect()
    }

    fn challenged(events: &[DriverEvent]) -> bool {
        events
            .iter()
            .any(|event| matches!(event, DriverEvent::StepUp(..)))
    }

    impl Rig {
        async fn set_theme(&mut self) -> Vec<DriverEvent> {
            let request = SettingsRequest::Set {
                key: "tui.theme".into(),
                value: "dark".into(),
            };
            let line = "/settings set tui.theme dark".to_owned();
            let action = Action::Settings(self.reference.clone(), Some(request), line);
            self.ops.on_action(action).await;
            self.drain()
        }

        async fn confirm(&mut self, id: char) -> Vec<DriverEvent> {
            let id = id.to_string().repeat(32);
            let action = Action::StepUpConfirm(self.reference.clone(), id);
            self.ops.on_action(action).await;
            self.drain()
        }
    }

    #[tokio::test]
    async fn a_change_is_confirmed_once_with_the_hash_of_the_host() -> TestResult {
        let port = Arc::new(confirming()?);
        let mut rig = rig(&port).await?;
        assert!(challenged(&rig.set_theme().await));
        assert_eq!(rig.receipts.load(Ordering::SeqCst), 0);
        // A second change waits for the first one.
        assert_eq!(controls(&rig.set_theme().await), [&ControlNote::Pending]);

        let events = rig.confirm('a').await;
        let done = ControlNote::Confirmed { next_session: true };
        assert_eq!(controls(&events), [&done]);
        assert_eq!(controls(&rig.confirm('a').await), [&ControlNote::Gone]);
        assert_eq!(
            calls(&port)?,
            [
                "config_set tui.theme dark".to_owned(),
                format!("stepup_confirm {} {}", "a".repeat(32), "2".repeat(64)),
            ]
        );
        assert_eq!(rig.receipts.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_confirmation_is_reported_and_never_repeated() -> TestResult {
        let port = Arc::new(Port {
            loses_confirm: true,
            ..confirming()?
        });
        let mut rig = rig(&port).await?;
        rig.set_theme().await;
        let events = rig.confirm('a').await;
        assert!(events.iter().any(|event| matches!(event,
            DriverEvent::Notice(text) if text.contains("Confirmation outcome unknown"))));
        assert!(controls(&events).is_empty());
        rig.confirm('a').await;
        assert_eq!(calls(&port)?.len(), 2);
        assert_eq!(rig.receipts.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_expired_or_foreign_confirmation_sends_nothing() -> TestResult {
        for (case, expected) in [
            ("expired", ControlNote::Expired),
            ("other id", ControlNote::Gone),
            ("other attachment", ControlNote::Gone),
        ] {
            let port = Arc::new(confirming()?);
            let mut rig = rig(&port).await?;
            rig.set_theme().await;
            let id = if case == "other id" { 'b' } else { 'a' };
            match case {
                "expired" => {
                    let parked = rig.ops.stepup.as_mut().ok_or(TestError::Missing(case))?;
                    parked.challenge = challenge('a', -1)?;
                }
                "other attachment" => {
                    rig.reference = AttachmentRef::new(rig.reference.session.clone());
                }
                _ => {}
            }
            assert_eq!(controls(&rig.confirm(id).await), [&expected], "{case}");
            assert!(rig.ops.stepup.is_none(), "{case}");
            assert_eq!(calls(&port)?, ["config_set tui.theme dark"], "{case}");
            assert_eq!(rig.receipts.load(Ordering::SeqCst), 0, "{case}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_parked_change_ends_with_its_connection() -> TestResult {
        for case in ["lost", "renewed", "cancelled"] {
            let port = Arc::new(confirming()?);
            let next = Arc::new(confirming()?);
            let mut rig = rig(&port).await?;
            rig.set_theme().await;
            match case {
                "lost" => rig.ops.lost(Duration::ZERO).await,
                "renewed" => rig.ops.renewed(Ok(connected(&next, &schedule(2)))).await,
                _ => {
                    let cancel = Action::StepUpCancel(rig.reference.clone(), "a".repeat(32));
                    rig.ops.on_action(cancel).await;
                    assert_eq!(controls(&rig.drain()), [&ControlNote::Cancelled]);
                }
            }
            rig.drain();
            assert!(rig.ops.stepup.is_none(), "{case}");
            rig.confirm('a').await;
            for port in [&port, &next] {
                assert!(
                    !calls(port)?
                        .iter()
                        .any(|call| call.starts_with("stepup_confirm")),
                    "{case}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_challenge_for_something_else_is_not_shown() -> TestResult {
        let asked = || challenge('a', 60);
        for wrong in [
            StepUpChallenge {
                action: "config.reset".into(),
                ..asked()?
            },
            StepUpChallenge {
                target: "mode.default".into(),
                ..asked()?
            },
            StepUpChallenge {
                text: " ".into(),
                ..asked()?
            },
            StepUpChallenge {
                hash: "2".repeat(63),
                ..asked()?
            },
            challenge('A', 60)?,
            challenge('a', -1)?,
        ] {
            let port = Arc::new(Port {
                challenge: Some(wrong),
                ..confirming()?
            });
            let mut rig = rig(&port).await?;
            let events = rig.set_theme().await;
            assert!(!challenged(&events));
            assert_eq!(controls(&events), [&ControlNote::Invalid]);
            assert!(rig.ops.stepup.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn without_control_no_change_is_sent() -> TestResult {
        let port = Arc::new(Port {
            granted: ClientCaps::OPERATE,
            ..confirming()?
        });
        let mut rig = rig(&port).await?;
        assert_eq!(
            controls(&rig.set_theme().await),
            [&ControlNote::SettingsDenied]
        );
        assert!(calls(&port)?.is_empty());

        let model = Action::Model(rig.reference.clone(), Some("other".into()));
        rig.ops.on_action(model).await;
        let events = rig.drain();
        assert_eq!(
            controls(&events),
            [&ControlNote::ModelDenied, &ControlNote::Models(Vec::new())]
        );
        // The list is still shown.
        assert_eq!(calls(&port)?, ["catalog_get"]);
        assert_eq!(rig.receipts.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_host_without_the_feature_still_gets_the_command_line() -> TestResult {
        let port = Arc::new(Port {
            features: Vec::new(),
            ..confirming()?
        });
        let mut rig = rig(&port).await?;
        assert!(controls(&rig.set_theme().await).is_empty());
        assert_eq!(calls(&port)?, ["command_run /settings set tui.theme dark"]);
        assert_eq!(rig.receipts.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_a_host_without_the_feature_gets_an_unreadable_settings_line() -> TestResult {
        let line = "/settings tui.theme";
        for (features, sent, notes) in [
            (
                Vec::new(),
                vec!["command_run /settings tui.theme"],
                Vec::new(),
            ),
            (
                vec![features::STEPUP.to_owned()],
                Vec::new(),
                vec![&ControlNote::SettingsUsage],
            ),
        ] {
            let port = Arc::new(Port {
                features,
                ..confirming()?
            });
            let mut rig = rig(&port).await?;
            let action = Action::Settings(rig.reference.clone(), None, line.to_owned());
            rig.ops.on_action(action).await;
            assert_eq!(controls(&rig.drain()), notes);
            assert_eq!(calls(&port)?, sent);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "driver/tests.rs"]
mod session_port_tests;

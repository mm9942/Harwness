//! Short-lived browser control of an enrolled SDK client. A single device
//! has one active login. The HTTP server supplies the Unix principal and
//! browser proof. Only authenticated SDK calls decide visibility and grants.

mod context;
mod conversation;
mod endpoint;
mod evidence;
mod manage;
mod notebook;
mod pairing;
mod slots;
mod summary;
mod work;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_operations::{OpOutput, operation::OpFuture};
use harw_tui::hosted::HostedConnector as _;
use harw_web::assistant::{
    AssistantCommand as Command, AssistantRequest, BrowserAccess, BrowserAssistant, SESSION_SECONDS,
};
use harwness_sdk::{
    AssistantAvailability, AssistantCapability as Capability, AssistantPermissionsReply,
    AssistantPresentationClient as Client, AssistantPresentationSnapshot as Snapshot,
    AssistantTurnOptions, AssistantTurnPurpose, PersonalUiaSelection, PersonalUiaUpdate,
    RemoteCallErrorKind as Call, RemoteConnectErrorKind as Connect, RolloverFailure, SdkError,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::attach_cmd::hosted::{PinnedSource, discovery};
pub(crate) use pairing::issue;
use pairing::recovery::Delivery;

type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Copy, Debug)]
enum Failure {
    Login,
    Expired,
    Denied,
    Changed,
    Restart,
    Unsupported,
    Offline,
    Invalid,
    Busy,
    Refresh,
    Review,
    Unknown,
    Recovery,
    Page,
}

impl Failure {
    fn state(self) -> &'static str {
        match self {
            Self::Login => "login_required",
            Self::Expired => "expired",
            Self::Denied => "withdrawn",
            Self::Changed => "changed",
            Self::Restart => "restart",
            Self::Unsupported => "unsupported",
            Self::Offline => "offline",
            Self::Invalid => "invalid",
            Self::Busy => "busy",
            Self::Refresh => "refresh",
            Self::Review => "review",
            Self::Unknown => "unknown",
            Self::Recovery => "recovery",
            Self::Page => "page_expired",
        }
    }

    fn connect(kind: Connect) -> Self {
        match kind {
            Connect::Unavailable | Connect::Timeout | Connect::Cancelled => Self::Offline,
            Connect::UnsupportedRoute | Connect::Protocol => Self::Unsupported,
            _ => Self::Denied,
        }
    }
}

impl From<SdkError> for Failure {
    fn from(error: SdkError) -> Self {
        match error {
            SdkError::RemoteConnect(e) | SdkError::Rollover(RolloverFailure::Connect(e)) => {
                Self::connect(e.kind())
            }
            SdkError::Rollover(RolloverFailure::Unsupported) => Self::Unsupported,
            SdkError::Rollover(RolloverFailure::Probe) => Self::Offline,
            SdkError::RemoteCall(Call::Transport) => Self::Offline,
            SdkError::RemoteCall(Call::AssistantCoordinatorChanged) => Self::Restart,
            SdkError::RemoteCall(Call::AssistantNameChanged) => Self::Changed,
            SdkError::RemoteCall(Call::Busy) => Self::Busy,
            SdkError::RemoteCall(Call::Protocol) => Self::Unsupported,
            SdkError::InvalidInput { .. } => Self::Invalid,
            _ => Self::Denied,
        }
    }
}

fn token() -> Result<String> {
    pairing::token().map_err(|_| Failure::Offline)
}

pub(crate) struct Bridge {
    home: PathBuf,
    session: Arc<Mutex<Option<Session>>>,
    /// Answers the live view beside a running command.
    live: conversation::LiveDoor,
}

struct Session {
    binding: pairing::Binding,
    cookie: String,
    csrf: String,
    uid: u32,
    gid: u32,
    principal: String,
    tenant: Option<harw_types::TenantId>,
    expires: Instant,
    source: Arc<PinnedSource>,
    client: Arc<Client>,
    // Dropping the session ends an outstanding summary read.
    alive: tokio::sync::watch::Sender<()>,
    directory: Vec<(String, Snapshot)>,
    selection: PersonalUiaSelection,
    selected: Option<String>,
    permissions: Option<AssistantPermissionsReply>,
    grant_until: Option<Instant>,
    inbox: Option<harwness_sdk::AssistantInboxReply>,
    chat: conversation::Chat,
    work: work::Work,
    questions: evidence::Questions,
    notebook: notebook::Notebook,
    management: manage::Management,
    recall: manage::Recall,
    unread_watch: manage::InboxWatch,
    defense: slots::DefenseState,
    teams: slots::TeamsState,
    provisioning: slots::ProvisioningState,
    result_decision: slots::ResultDecisionState,
    work_control: slots::WorkControlState,
    proposals: slots::ProposalsState,
    sessions: slots::SessionsState,
    remember: slots::RememberState,
    attachments: slots::AttachmentsState,
    capabilities: slots::CapabilitiesState,
    monitor: Option<endpoint::Monitor>,
}

impl Bridge {
    pub(crate) fn new(home: PathBuf) -> Self {
        Self {
            home,
            session: Arc::default(),
            live: conversation::LiveDoor::default(),
        }
    }

    async fn login(&self, access: &BrowserAccess) -> Result<Session> {
        if access.csrf != "bootstrap" {
            return Err(Failure::Login);
        }
        let code = access.code.as_deref().ok_or(Failure::Login)?;
        let binding =
            pairing::login(&self.home, &access.origin, code).map_err(|_| Failure::Login)?;
        let lifetime = binding
            .context
            .as_ref()
            .map_or(Ok(SESSION_SECONDS), |bound| bound.lifetime())?;
        let expires = Instant::now() + Duration::from_secs(lifetime);
        let (source, enrollment) = discovery::web_source(&self.home, &binding.alias)
            .await
            .map_err(|_| Failure::Denied)?;
        if binding.enrollment != enrollment {
            let _ = binding.logout(&self.home);
            return Err(Failure::Denied);
        }
        let client = discovery::client(&source)
            .await
            .map_err(|_| Failure::Offline)?;
        let session = Session {
            binding,
            cookie: token()?,
            csrf: token()?,
            uid: access.peer.uid,
            gid: access.peer.gid,
            principal: access.principal.clone(),
            tenant: access.tenant.clone(),
            expires,
            source,
            client: Arc::new(client),
            alive: tokio::sync::watch::channel(()).0,
            directory: Vec::new(),
            selection: PersonalUiaSelection::default(),
            selected: None,
            permissions: None,
            grant_until: None,
            inbox: None,
            chat: Default::default(),
            work: Default::default(),
            questions: Default::default(),
            notebook: Default::default(),
            management: Default::default(),
            recall: Default::default(),
            unread_watch: Default::default(),
            defense: Default::default(),
            teams: Default::default(),
            provisioning: Default::default(),
            result_decision: Default::default(),
            work_control: Default::default(),
            proposals: Default::default(),
            sessions: Default::default(),
            remember: Default::default(),
            attachments: Default::default(),
            capabilities: Default::default(),
            monitor: None,
        };
        session.verify(&self.home).await?;
        access.issue(&session.cookie).map_err(|_| Failure::Login)?;
        let weak = Arc::downgrade(&self.session);
        // Drop the SDK and any outstanding visit even if the browser closed.
        tokio::spawn(async move {
            tokio::time::sleep_until(expires.into()).await;
            if let Some(state) = weak.upgrade() {
                let mut guard = state.lock().await;
                if guard.as_ref().is_some_and(|s| s.expires <= Instant::now()) {
                    *guard = None;
                }
            }
        });
        Ok(session)
    }

    async fn handle(&self, access: &BrowserAccess, request: AssistantRequest) -> Result<Value> {
        // The navigation only reads. It must neither occupy this device
        // during its round trips nor reset a review in another window.
        if matches!(request.command, Command::Summary {}) {
            return Box::pin(self.summary(access, request.selection.is_some())).await;
        }
        // The live view is read, stopped and withdrawn beside a running send.
        if let Some(reply) = Box::pin(
            self.live
                .answer(&self.session, &self.home, access, &request),
        )
        .await
        {
            return reply;
        }
        // Serialize effects on this one device. Never queue another send or
        // replay a confirmation when its predecessor is still in flight.
        let mut guard = if matches!(
            request.command,
            Command::Logout {} | Command::CloseEndpoints {}
        ) {
            self.session.lock().await
        } else {
            self.session.try_lock().map_err(|_| Failure::Busy)?
        };
        if matches!(request.command, Command::Login {}) {
            if request.selection.is_some() {
                return Err(Failure::Login);
            }
            let session = self.login(access).await?;
            let reply = session.envelope(Value::Null);
            *guard = Some(session);
            return Ok(reply);
        }
        let session = guard.as_mut().ok_or(Failure::Login)?;
        let resume = matches!(request.command, Command::Resume {});
        if !session.matches(access, resume) {
            return Err(Failure::Login);
        }
        if matches!(request.command, Command::Logout {}) {
            let erased = session.erase_offline_copies(&self.home).is_ok();
            let cleared = session.binding.logout(&self.home).is_ok() && erased;
            *guard = None;
            let _ = access.clear();
            return Ok(json!({"state":if cleared { "signed_out" } else { "cleanup_failed" }}));
        }
        if session.verify(&self.home).await.is_err() {
            *guard = None;
            let _ = access.clear();
            return Err(Failure::Expired);
        }
        if !resume && request.selection != session.selected {
            return Err(Failure::Changed);
        }
        let requires_code = matches!(
            request.command,
            Command::ApplySettings { .. }
                | Command::StartCycle { .. }
                | Command::ApplyLifecycle { .. }
                | Command::Notebook {
                    operation: harw_web::assistant::NotebookCommand::Delete { .. }
                        | harw_web::assistant::NotebookCommand::Remember { .. }
                }
                | Command::Endpoint {
                    operation: harw_web::assistant::EndpointCommand::StartCapture { .. }
                        | harw_web::assistant::EndpointCommand::StartCompare { .. },
                    ..
                }
        ) || matches!(&request.command, Command::Manage { operation } if operation.needs_device());
        let requires_code = match &request.command {
            Command::Domain { domain, operation } => slots::needs_device(*domain, operation),
            _ => requires_code,
        };
        if access.code.is_some() != requires_code {
            if matches!(
                request.command,
                Command::Manage { .. } | Command::Notebook { .. }
            ) {
                session.management = Default::default();
                session.notebook = Default::default();
            }
            return Err(Failure::Review);
        }
        // A part of a file needs no visit. The checks above already hold.
        if let Command::Domain {
            domain: harw_web::assistant::AssistantDomain::Attachments,
            operation,
        } = &request.command
            && let Some(staged) = session.stage_file(operation)
        {
            return Ok(match staged {
                Ok(data) => session.envelope(data),
                Err(error) => {
                    json!({"state":error.state(), "csrf":session.csrf, "selection":session.selected,
                    "pending":session.chat.pending()})
                }
            });
        }
        // Keep the outer web operation small even for commands which open
        // multiple authenticated visits or stream a conversation.
        // A device has two connections. The live view gives way to a command.
        let _room = self.live.make_room().await;
        // Only a read may be answered from the saved copy, never a send.
        let reads = matches!(
            request.command,
            Command::History { .. }
                | Command::HistoryPart { .. }
                | Command::Refresh {}
                | Command::Resume {}
                | Command::Reconnect {}
                | Command::Domain { .. }
        );
        let operation: std::pin::Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> =
            Box::pin(session.run(&self.home, access, request.command));
        let result = operation.await;
        self.live.publish(&session.chat);
        if session.verify(&self.home).await.is_err() {
            *guard = None;
            let _ = access.clear();
            return Err(Failure::Expired);
        }
        let result = if session
            .grant_until
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            Err(Failure::Denied)
        } else {
            result
        };
        match result {
            Ok(data) => Ok(session.envelope(data)),
            Err(Failure::Denied) => {
                let _ = session.erase_offline_copies(&self.home);
                let _ = session.binding.logout(&self.home);
                *guard = None;
                let _ = access.clear();
                Err(Failure::Denied)
            }
            Err(err) => {
                let copy = (reads && matches!(err, Failure::Offline))
                    .then(|| session.offline_copy(&self.home))
                    .flatten();
                if matches!(err, Failure::Changed) {
                    session.withdraw_offline_copy(&self.home);
                    session.clear();
                }
                // Omit all presentation, history and receipt contents on
                // errors. Only the opt-in offline copy is added, marked as
                // such. A live cookie can explicitly retry a read.
                let mut reply = json!({"state":err.state(), "csrf":session.csrf,
                    "selection":session.selected, "pending":session.chat.pending()});
                if let Some(copy) = copy {
                    reply["offline_copy"] = copy;
                }
                Ok(reply)
            }
        }
    }
}

impl BrowserAssistant for Bridge {
    fn execute<'a>(&'a self, access: &'a BrowserAccess, request: AssistantRequest) -> OpFuture<'a> {
        Box::pin(async move {
            let data = self
                .handle(access, request)
                .await
                .unwrap_or_else(|e| json!({"state":e.state()}));
            Ok(OpOutput {
                text: String::new(),
                data: Some(data),
            })
        })
    }
}

impl Session {
    fn matches(&self, access: &BrowserAccess, resume: bool) -> bool {
        access.session.as_ref() == Some(&self.cookie)
            && access.origin == self.binding.origin
            && access.peer.uid == self.uid
            && access.peer.gid == self.gid
            && access.principal == self.principal
            && access.tenant == self.tenant
            && if resume {
                access.csrf == "bootstrap"
            } else {
                access.csrf == self.csrf
            }
    }

    async fn verify(&self, home: &Path) -> Result<()> {
        if discovery::verify(&self.source).await.is_err() {
            let _ = self.erase_offline_copies(home);
            let _ = self.binding.logout(home);
            return Err(Failure::Expired);
        }
        if self.expires <= Instant::now() || !self.binding.current(home) {
            return Err(Failure::Expired);
        }
        Ok(())
    }

    fn clear(&mut self) {
        self.monitor = None;
        self.directory.clear();
        self.selection.clear();
        self.selected = None;
        self.permissions = None;
        self.grant_until = None;
        self.inbox = None;
        self.chat = Default::default();
        self.work = Default::default();
        self.notebook = Default::default();
        self.management = Default::default();
        self.recall = Default::default();
        self.unread_watch = Default::default();
        self.defense = Default::default();
        self.teams = Default::default();
        self.provisioning = Default::default();
        self.result_decision = Default::default();
        self.work_control.retire();
        self.proposals.retire();
        self.sessions = Default::default();
        // An unconfirmed request has to survive.
        self.remember.retire();
        self.attachments = Default::default();
        self.capabilities = Default::default();
        self.questions = Default::default();
    }

    async fn activate(&mut self, home: &Path) -> Result<()> {
        self.refresh_permissions().await?;
        if let Some(delivery) = Delivery::selected(home, self).map_err(|_| Failure::Recovery)? {
            self.chat.restore(delivery)?;
        }
        self.settle_offline_copy(home)?;
        Ok(())
    }

    async fn refresh_permissions(&mut self) -> Result<()> {
        let Some(grant) = read_grant(
            &self.client,
            &self.selection,
            self.permissions.as_ref(),
            self.inbox.is_some(),
        )
        .await?
        else {
            return Ok(());
        };
        self.inbox = grant.inbox;
        self.grant_until = Some(grant.until);
        self.permissions = Some(grant.permissions);
        Ok(())
    }

    fn envelope(&self, data: Value) -> Value {
        let mut value = json!({
            "state":"ok", "csrf":self.csrf,
            "expires_in":self.expires.saturating_duration_since(Instant::now()).as_secs(),
            "host":self.binding.alias, "selection":self.selected,
            "context_only":self.binding.context.is_some(),
            "view":self.selection.presentation().map(|view| {
                let mut value = presentation(view);
                if let Some(permissions) = &self.permissions {
                    value["capabilities"] = json!(permissions.capabilities);
                    value["grant_expires_at"]=json!(permissions.expires_at.to_string());
                    value["grant_ms"]=json!(self.grant_until.map_or(0, |deadline|
                        deadline.saturating_duration_since(Instant::now()).as_millis()));
                    if permissions.expires_at == jiff::Timestamp::MAX {
                        value["grant_until_revoked"] = json!(true);
                    }
                }
                if let Some(inbox) = &self.inbox {
                    value["unread"] = json!(inbox.unread_count);
                    value["initials"] = json!(inbox.initials);
                    value["avatar_png"] = json!(inbox.avatar_png);
                    value["inbox_supported"] = json!(true);
                }
                value
            }),
            "permissions_supported": self.permissions.is_some(),
            // `waiting` also counts conversations that are not on display.
            "pending":self.chat.pending_here(), "waiting":self.chat.pending(),
            "restored":self.chat.restored(), "exportable":self.chat.exportable(),
            "watching":self.work.watching(), "data":data,
            "inbox_alert_ms":self.unread_watch.remaining_ms(),
        });
        let domains = self.domains();
        if !domains.is_empty() {
            value["domains"] = json!(domains);
        }
        value
    }

    async fn run(
        &mut self,
        home: &Path,
        access: &BrowserAccess,
        command: Command,
    ) -> Result<Value> {
        if let Some(binding) = &self.binding.context {
            return match command {
                Command::Resume {} => Ok(Value::Null),
                Command::SessionContext {} => self.read_context(binding).await,
                _ => Err(Failure::Denied),
            };
        }
        if !matches!(command, Command::Manage { .. }) {
            self.management = Default::default();
        }
        // The page sends these two in the background. An open form survives them.
        if !matches!(
            command,
            Command::Domain {
                domain: harw_web::assistant::AssistantDomain::Defense,
                ..
            } | Command::History { before: None }
                | Command::Refresh {}
        ) {
            self.defense.withdraw();
        }
        if !matches!(
            command,
            Command::Domain {
                domain: harw_web::assistant::AssistantDomain::Teams,
                ..
            } | Command::History { before: None }
                | Command::Refresh {}
        ) {
            self.teams.withdraw();
        }
        if !matches!(
            command,
            Command::Domain {
                domain: harw_web::assistant::AssistantDomain::Provisioning,
                ..
            } | Command::History { before: None }
                | Command::Refresh {}
        ) {
            self.provisioning.withdraw();
        }
        self.unread_watch.clear_alert();
        if matches!(command, Command::Reconnect {} | Command::Resume {}) {
            self.unread_watch = Default::default();
        }
        if !matches!(
            &command,
            Command::Notebook { .. }
                | Command::Manage {
                    operation: harw_web::assistant::ManagementCommand::Scheduling { note: Some(_) }
                }
        ) {
            self.notebook = Default::default();
        }
        if !matches!(command, Command::OriginalQuestion { .. }) {
            self.questions = Default::default();
        }
        match command {
            Command::Login {}
            | Command::Logout {}
            | Command::Summary {}
            | Command::SessionContext {} => Err(Failure::Invalid),
            Command::Resume {} if self.selected.is_none() => Ok(Value::Null),
            Command::CloseEndpoints {} => {
                self.monitor = None;
                Ok(Value::Null)
            }
            Command::Endpoints {} | Command::InviteEndpoint {} | Command::Endpoint { .. } => {
                if self.chat.pending() {
                    return Err(Failure::Unknown);
                }
                self.diagnostics(home, access, command).await
            }
            Command::Discover {} => {
                if self.chat.pending() {
                    return Err(Failure::Unknown);
                }
                self.clear();
                self.discover(home).await
            }
            Command::Select { choice } => {
                let (_, expected) = self
                    .directory
                    .iter()
                    .find(|r| r.0 == choice)
                    .ok_or(Failure::Changed)?;
                let view = self.client.presentation(&expected.instance).await?;
                // Directory entries deliberately omit private detail and
                // capabilities. Select only after an exact fresh lookup.
                if expected.instance != view.instance
                    || expected.definition != view.definition
                    || expected.display_name != view.display_name
                    || expected.config_revision != view.config_revision
                {
                    return Err(Failure::Changed);
                }
                let handle = token()?;
                self.clear();
                self.selection.select(view).map_err(|_| Failure::Denied)?;
                self.selected = Some(handle);
                if let Err(error) = self.activate(home).await {
                    self.clear();
                    return Err(error);
                }
                Ok(Value::Null)
            }
            Command::Reconnect {} | Command::Receipt { restart: true } => {
                if self.selected.is_none() {
                    return Err(Failure::Changed);
                }
                self.chat.reset_history();
                self.work.withdraw_reviews();
                if self.chat.pending() {
                    if !matches!(command, Command::Receipt { restart: true }) {
                        return Err(Failure::Unknown);
                    }
                    if self.chat.restored() {
                        if self
                            .client
                            .reauthorize_same_coordinator(&mut self.selection)
                            .await?
                            != PersonalUiaUpdate::Applied
                        {
                            return Err(Failure::Changed);
                        }
                        self.refresh_permissions().await?;
                    }
                    let result = self
                        .chat
                        .receipt(&self.client, &mut self.selection, true)
                        .await?;
                    self.refresh_permissions().await?;
                    Ok(result)
                } else {
                    if self
                        .client
                        .reauthorize_same_coordinator(&mut self.selection)
                        .await?
                        != PersonalUiaUpdate::Applied
                    {
                        return Err(Failure::Changed);
                    }
                    self.chat = Default::default();
                    self.work.reconnect();
                    if let Err(error) = self.activate(home).await {
                        self.clear();
                        return Err(error);
                    }
                    Ok(Value::Null)
                }
            }
            // A hidden function never causes a network call.
            Command::Domain { domain, .. } if !self.offers(domain) => Err(Failure::Unsupported),
            _ => {
                let expected = self
                    .selection
                    .presentation()
                    .ok_or(Failure::Changed)?
                    .clone();
                if self.client.refresh_selection(&mut self.selection).await?
                    != PersonalUiaUpdate::Applied
                {
                    return Err(Failure::Changed);
                }
                let view = self.selection.presentation().ok_or(Failure::Changed)?;
                if !same_presentation(&expected, view) {
                    return Err(Failure::Changed);
                }
                self.refresh_permissions().await?;
                if matches!(
                    command,
                    Command::History { before: None } | Command::Refresh {}
                ) {
                    self.refresh_inbox_watch(home).await;
                }
                let view = self.selection.presentation().ok_or(Failure::Changed)?;
                if matches!(command, Command::Refresh {} | Command::Resume {}) {
                    return Ok(Value::Null);
                }
                if view.availability != AssistantAvailability::Available
                    && matches!(
                        command,
                        Command::Send { .. }
                            | Command::StartCycle { .. }
                            | Command::PreviewCycle {}
                            | Command::ApplySettings { .. }
                    )
                {
                    return Err(Failure::Offline);
                }
                let required = match &command {
                    Command::History { .. }
                    | Command::HistoryPart { .. }
                    | Command::MarkRead { .. }
                    | Command::Receipt { .. }
                    | Command::ExportSource {} => Capability::ReadConversation,
                    Command::Send { .. } => Capability::SendMessage,
                    Command::Persona {} => Capability::ReadPersonaRevision,
                    Command::Notebook { .. }
                    | Command::Manage { .. }
                    | Command::Setup { .. }
                    | Command::AssignedIncidents {}
                    | Command::OriginalQuestion { .. }
                    | Command::Domain { .. } => Capability::Discover,
                    Command::Lifecycle {} | Command::ApplyLifecycle { .. } => {
                        Capability::ManageLifecycle
                    }
                    Command::Settings {} | Command::ApplySettings { .. } => Capability::Configure,
                    Command::Watch { .. } | Command::Activity {} => Capability::ObserveActivity,
                    Command::PreviewCycle {} | Command::StartCycle { .. } => {
                        Capability::DelegateTasks
                    }
                    _ => return Err(Failure::Invalid),
                };
                if !self
                    .permissions
                    .as_ref()
                    .map_or(&view.capabilities, |p| &p.capabilities)
                    .contains(&required)
                {
                    return Err(Failure::Denied);
                }
                self.verify(home).await?;
                match command {
                    Command::History { before } => {
                        let newest = before.is_none();
                        let page = self
                            .chat
                            .history(&self.client, &self.selection, before)
                            .await?;
                        // The copy finds deleted conversations through the list
                        // of threads, which has no projects.
                        if newest && self.chat.project().is_none() {
                            self.keep_offline_copy(home, &page);
                        }
                        Ok(page)
                    }
                    Command::MarkRead { head } => {
                        let latest = self.chat.latest(&head)?;
                        let prior = self.inbox.as_ref().ok_or(Failure::Unsupported)?;
                        self.inbox = Some(
                            self.client
                                .mark_conversation_read(&self.selection, prior, latest)
                                .await?,
                        );
                        Ok(json!({"read":true}))
                    }
                    Command::HistoryPart { cursor } => {
                        self.chat.part(&self.client, &self.selection, cursor).await
                    }
                    Command::Send {
                        text,
                        head,
                        recover,
                        facts,
                        purpose,
                        restriction,
                        files,
                    } => {
                        // Before the previews and fact handles are given up.
                        let mut options = turn_options(purpose, restriction)?;
                        // A missing file is named. It is never left out.
                        let Some(references) = self.attachments.file_references(&files) else {
                            return Ok(json!({"delivery":"attachments_changed"}));
                        };
                        options.attachments = references;
                        self.work.withdraw_reviews();
                        let composed = if facts.is_empty() {
                            None
                        } else if self.chat.pending() {
                            return Err(Failure::Unknown);
                        } else if let Some(text) = self.recall_text(&text, &facts, home).await? {
                            Some(text)
                        } else {
                            return Ok(json!({"delivery":"facts_changed"}));
                        };
                        let text = composed
                            .as_ref()
                            .map_or(text.as_str(), |text| text.as_str());
                        let delivery = if recover {
                            Some(
                                Delivery::selected(home, self)
                                    .map_err(|_| Failure::Recovery)?
                                    .ok_or(Failure::Unsupported)?,
                            )
                        } else {
                            None
                        };
                        let message = conversation::Outgoing { text, options };
                        let mut reply = self
                            .chat
                            .send(
                                &self.client,
                                &self.selection,
                                message,
                                &head,
                                delivery,
                                || {
                                    self.source.verify().is_ok()
                                        && self.expires > Instant::now()
                                        && self.grant_until.is_none_or(|t| t > Instant::now())
                                        && self.binding.current(home)
                                },
                            )
                            .await;
                        self.attachments.settle_files(&files, &mut reply);
                        reply
                    }
                    Command::Receipt { .. } => {
                        self.chat
                            .receipt(&self.client, &mut self.selection, false)
                            .await
                    }
                    Command::Persona {} => {
                        let reply = self.client.persona_revision(&self.selection).await?;
                        Ok(
                            json!({"name":reply.display_name, "revision":reply.persona_revision.to_string()}),
                        )
                    }
                    Command::Notebook { operation } => self.notebook(operation, home, access).await,
                    Command::Manage { operation } => self.manage(operation, home, access).await,
                    Command::Setup { recheck } => self.setup_evidence(recheck).await,
                    Command::AssignedIncidents {} => self.incidents(None).await,
                    Command::OriginalQuestion { review } => self.incidents(Some(review)).await,
                    Command::ExportSource {} => self.chat.export_source(),
                    Command::Watch { kind, document } => {
                        self.work.watch(&self.selection, kind, &document)?;
                        self.work.read(&self.client, &self.selection).await
                    }
                    Command::Activity {} => self.work.read(&self.client, &self.selection).await,
                    Command::Domain { domain, operation } => {
                        self.domain(home, access, domain, operation).await
                    }
                    command => self.review(home, access, command).await,
                }
            }
        }
    }

    async fn discover(&mut self, home: &Path) -> Result<Value> {
        let mut roster = discovery::Roster::start().ok_or(Failure::Denied)?;
        let snapshots = loop {
            self.verify(home).await?;
            let page = self.client.discover(roster.request()).await?;
            self.verify(home).await?;
            if let Some(rows) = roster.accept(page).map_err(|_| Failure::Denied)? {
                break rows;
            }
        };
        let mut rows = Vec::with_capacity(snapshots.len());
        for view in snapshots {
            if self
                .tenant
                .as_ref()
                .is_some_and(|tenant| tenant != &view.instance.key.scope.tenant)
            {
                return Err(Failure::Denied);
            }
            rows.push((token()?, view));
        }
        let items: Vec<_> = rows
            .iter()
            .map(|(choice, view)| json!({"choice":choice, "view":presentation(view)}))
            .collect();
        self.sweep_offline_copies(home, &rows);
        self.directory = rows;
        Ok(json!({"items":items}))
    }
}

/// One authenticated read of the current grant and its inbox.
struct Grant {
    permissions: AssistantPermissionsReply,
    until: Instant,
    inbox: Option<harwness_sdk::AssistantInboxReply>,
}

/// Compare a fresh grant with the one last accepted for this selection.
/// `None` means an older coordinator without a separate permissions read.
async fn read_grant(
    client: &Client,
    selection: &PersonalUiaSelection,
    previous: Option<&AssistantPermissionsReply>,
    had_inbox: bool,
) -> Result<Option<Grant>> {
    let start = Instant::now();
    let reply = match client.permissions(selection).await {
        Ok(reply) => reply,
        Err(error) => {
            let reason = Failure::from(error);
            // Old coordinators only provided the presentation's reduced
            // read permissions. Never infer additional rights.
            if matches!(reason, Failure::Unsupported) && previous.is_none() {
                return Ok(None);
            }
            return Err(reason);
        }
    };
    let view = selection.presentation().ok_or(Failure::Changed)?;
    reply.operator_routes(view).map_err(|_| Failure::Changed)?;
    let mut until = grant_deadline(start, reply.checked_at, reply.expires_at)?;
    if previous.is_some_and(|previous| {
        previous.grant_revision != reply.grant_revision
            || previous.capabilities != reply.capabilities
            || previous.expires_at != reply.expires_at
    }) {
        return Err(Failure::Changed);
    }
    let mut current = None;
    if reply.capabilities.contains(&Capability::ReadConversation) {
        let start = Instant::now();
        match client.inbox(selection).await {
            Ok(inbox)
                if inbox.grant_revision == reply.grant_revision
                    && inbox.expires_at == reply.expires_at =>
            {
                until = until.min(grant_deadline(start, inbox.checked_at, inbox.expires_at)?);
                current = Some(inbox);
            }
            Ok(_) => return Err(Failure::Changed),
            Err(error) => {
                let reason = Failure::from(error);
                if !matches!(reason, Failure::Unsupported) || had_inbox {
                    return Err(reason);
                }
            }
        }
    }
    if until <= Instant::now() {
        return Err(Failure::Denied);
    }
    Ok(Some(Grant {
        permissions: reply,
        until,
        inbox: current,
    }))
}

/// Use the coordinator's duration and a monotonic local clock. Starting
/// before the round trip conservatively charges all transit to the grant.
/// A grant until revoked ends at `Timestamp::MAX`, which stays far in the
/// future here. The live check with the host decides about a revocation.
fn grant_deadline(
    start: Instant,
    checked: jiff::Timestamp,
    expires: jiff::Timestamp,
) -> Result<Instant> {
    let elapsed =
        Duration::try_from(expires.duration_since(checked)).map_err(|_| Failure::Denied)?;
    start
        .checked_add(elapsed)
        .filter(|until| *until > Instant::now())
        .ok_or(Failure::Denied)
}

/// The choice of one message from the words of the page. An unknown word is
/// refused, because the message would lose its limit without it.
fn turn_options(
    purpose: Option<String>,
    restriction: Option<String>,
) -> Result<AssistantTurnOptions> {
    fn word<T: serde::de::DeserializeOwned>(word: Option<String>) -> Result<Option<T>> {
        word.map(|word| serde_json::from_value(Value::String(word)))
            .transpose()
            .map_err(|_| Failure::Invalid)
    }
    let purpose: Option<AssistantTurnPurpose> = word(purpose)?;
    // The host would drop such a purpose without a word.
    if purpose.is_some_and(|purpose| !purpose.selectable()) {
        return Err(Failure::Invalid);
    }
    Ok(AssistantTurnOptions {
        purposes: purpose.into_iter().collect(),
        restriction: word(restriction)?,
        ..AssistantTurnOptions::default()
    })
}

fn same_presentation(a: &Snapshot, b: &Snapshot) -> bool {
    a.instance == b.instance
        && a.config_revision == b.config_revision
        && a.definition == b.definition
        && a.display_name == b.display_name
        && a.capabilities == b.capabilities
        && a.description == b.description
        && a.avatar == b.avatar
}

fn presentation(view: &Snapshot) -> Value {
    json!({
        "name":view.display_name, "instance":view.instance.key.instance_id.as_str(),
        "revision":view.config_revision.to_string(), "description":view.description,
        "availability":view.availability, "capabilities":view.capabilities,
        "unread":view.unread_count,
        "initials":harw_protocol::uia::presentation_initials(&view.display_name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn second(value: i64) -> std::result::Result<jiff::Timestamp, &'static str> {
        jiff::Timestamp::from_second(value).map_err(|_| "valid timestamp")
    }

    #[test]
    fn a_grant_ends_at_its_real_time_or_stays_until_revoked()
    -> std::result::Result<(), &'static str> {
        let day = Duration::from_secs(24 * 3_600);
        let checked = second(1_900_000_000)?;
        let start = Instant::now();
        let deadline =
            |expires| grant_deadline(start, checked, expires).map_err(|_| "current grant");
        assert!(deadline(jiff::Timestamp::MAX)? > start + 30 * day);
        assert_eq!(
            deadline(second(1_900_000_000 + 48 * 3_600)?)?,
            start + 2 * day
        );
        for ended in [1_900_000_000, 1_899_999_999] {
            assert!(matches!(
                grant_deadline(start, checked, second(ended)?),
                Err(Failure::Denied)
            ));
        }
        Ok(())
    }

    #[test]
    fn a_chosen_word_is_applied_or_refused() -> std::result::Result<(), &'static str> {
        use harwness_sdk::{AssistantQueueChoice, AssistantTurnRestriction};

        let none = turn_options(None, None).map_err(|_| "no choice")?;
        assert!(none.purposes.is_empty());
        assert_eq!(none.restriction, None);
        assert_eq!(none.queue, AssistantQueueChoice::CurrentHead);

        let both = turn_options(Some("research".into()), Some("discuss_only".into()))
            .map_err(|_| "known words")?;
        assert_eq!(both.purposes, [AssistantTurnPurpose::Research]);
        assert_eq!(
            both.restriction,
            Some(AssistantTurnRestriction::DiscussOnly)
        );

        for (purpose, restriction) in [
            (Some("reflect"), None),
            (Some("report"), None),
            (Some(""), None),
            (Some("research"), Some("discuss")),
            (None, Some("")),
        ] {
            let options = turn_options(purpose.map(Into::into), restriction.map(Into::into));
            assert!(matches!(options, Err(Failure::Invalid)));
        }
        Ok(())
    }
}

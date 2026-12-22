//! Hosted session composition of the ordinary ChatApp viewport and editor.

mod plan;
mod plan_status;
mod question;

use std::collections::{HashMap, HashSet, VecDeque};

use harw_protocol::items::BackgroundResultItem;
use harw_protocol::session_wire::{
    ApprovalRespondParams, CatalogLive, ClientCaps, HostedState, SessionSummary,
};
use harw_protocol::{ApprovalKind, ApprovalRequest, Cursor, SessionFrame};
use harw_session_client::{describe, hosted_state_word};
use harw_types::{ApprovalId, ItemId, ReviewDecision, TurnId};

use crate::hosted::{
    Action, Attached, AttachmentRef, Driver, DriverEvent, HostedConnector, SessionRef, Visit,
};
use crate::runtime_root::TuiClientSources;
use crate::sanitize::sanitize_inline;

use super::*;

const HOSTED_HELP: &str = "Hosted chat: /workers, /sessions, /dod, /files, /fleet, /new [title], /status, /usage, /plan-status (local grant required), /model [id], /mode <mode>, /effort <level>, /commands, /interrupt, /continue, /reconnect, /receipts, /review <receipt>, /detach.";

fn source_label(source: &dyn HostedConnector) -> String {
    format!(
        "{} · {}",
        sanitize_inline(source.alias()),
        sanitize_inline(source.node())
    )
}

pub(crate) async fn run(
    source: Arc<dyn HostedConnector>,
    initial: Option<String>,
    sources: TuiClientSources,
) -> Result<(), TuiError> {
    let mut guard = TerminalGuard::enter()?;
    let label = source_label(source.as_ref());
    let mut driver = Driver::start(source.clone(), initial);
    let mut view = View::new(label, driver.initial_visit.clone());
    #[cfg(any(
        feature = "onion-dod",
        feature = "onion-cloud-files",
        all(unix, feature = "onion-fleet")
    ))]
    {
        view.pinned_source = Some(source);
    }
    let mut app = ChatApp::hosted(SessionId::new(), view.title());
    app.push_line(Role::System, HOSTED_HELP);
    app.refresh_cell_aspect();
    let (tui_tx, mut tui_rx) = tokio::sync::mpsc::unbounded_channel::<QueuedTuiEvent>();
    let (harw_tx, mut harw_rx) = crate::events::harw_event_channel();
    let (wake, frame_rx) = crate::frame_requester::frame_channel();
    let scheduler = tokio::spawn(frame_scheduler(frame_rx, tui_tx.clone()));
    #[cfg(all(unix, feature = "onion-terminal"))]
    let capture = sources.terminal.as_ref().map(|factory| {
        let workspace = remote_terminal::Workspace::new(
            Arc::clone(factory),
            tokio::runtime::Handle::current(),
            wake.clone(),
        );
        let capture = workspace.capture();
        app.terminal_workspace = Some(RefCell::new(workspace));
        capture
    });
    #[cfg(all(unix, feature = "onion-operator-command"))]
    if let Some(factory) = sources.commands.as_ref() {
        app.command_workspace = Some(pinned_command::Workspace::new(
            Arc::clone(factory),
            tokio::runtime::Handle::current(),
            Some(wake.clone()),
        ));
    }
    let _ = sources;
    let reader = crate::input_reader::spawn_input_reader(
        tui_tx,
        crate::hard_kill::HardKill::hosted_client(),
        #[cfg(all(unix, feature = "onion-terminal"))]
        capture,
    );
    let mut spinner = Spinner::new();
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    wake.schedule_frame();
    let result = async {
        'view_loop: loop {
            tokio::select! {
                input = tui_rx.recv() => {
                    let Some(input) = input else { break };
                    if !matches!(input.event, TuiEvent::Draw | TuiEvent::Resize(..))
                        && !view.accepts_input(input.captured_at) {
                        if let TuiEvent::Key(key) = input.event
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                            && matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D'))
                        {
                            view.expire_quit_arm(&mut app);
                            if key_routing::scroll_and_composer_key(&mut app, key, &harw_tx) {
                                wake.schedule_frame();
                            }
                            if matches!(harw_rx.try_recv(), Ok(HarwEvent::Quit)) {
                                break 'view_loop;
                            }
                        }
                        continue;
                    }
                    let input_time = input.captured_at;
                    let event = match route_workspace_input(&mut app, input) {
                        Ok(event) => event,
                        Err(redraw) => {
                            if redraw { wake.schedule_frame(); }
                            continue;
                        }
                    };
                    if matches!(event, TuiEvent::Draw) {
                        view.dismiss_stale_status(&mut app);
                        draw_viewport(&mut guard, &app, &spinner, app.session_ui.pending_quit.map(|arm| arm.label))?;
                        view.did_draw(&mut app);
                    } else if view.handle_input(&mut app, event, input_time, &harw_tx, &driver) {
                        wake.schedule_frame();
                    }
                    // Bind a composer effect to the attachment visible during
                    // this key event, before a queued attach can change it.
                    while let Ok(effect) = harw_rx.try_recv() {
                        if view.handle_effect(&mut app, effect, &driver) {
                            break 'view_loop;
                        }
                    }
                }
                event = driver.events.recv() => {
                    let Some(event) = event else { break };
                    view.apply(&mut app, event);
                    wake.schedule_frame();
                }
                _ = tick.tick() => {
                    if view.tick(&mut app, &mut spinner, &driver) { wake.schedule_frame(); }
                }
            }
        }
        Ok(())
    }.await;
    drop(reader);
    scheduler.abort();
    #[cfg(all(unix, feature = "onion-terminal"))]
    if let Some(workspace) = app.terminal_workspace.take() {
        if workspace.borrow().visible() {
            remote_terminal::flush_local_input();
        }
        drop(workspace);
    }
    #[cfg(all(unix, feature = "onion-operator-command"))]
    drop(app.command_workspace.take());
    drop(guard);
    driver.finish().await;
    result
}

/// A turn may arrive on both session and turn streams, in either order.
/// Keep the presence of a report separate from the numeric sum (including zero).
#[derive(Default)]
struct TranscriptUsage {
    turns: HashMap<TurnId, bool>,
    reports: usize,
    reads: usize,
    writes: usize,
    reasoning: usize,
}

impl TranscriptUsage {
    fn record(&mut self, total: &mut TokenUsage, turn: TurnId, usage: Option<TokenUsage>) {
        let counted = self.turns.entry(turn).or_default();
        let Some(usage) = usage else {
            return;
        };
        if *counted {
            return;
        }
        *counted = true;
        self.reports += 1;
        self.reads += usize::from(usage.cached_tokens.is_some());
        self.writes += usize::from(usage.cache_write_tokens.is_some());
        self.reasoning += usize::from(usage.reasoning_tokens.is_some());
        total.add(&usage);
    }

    fn report(&self, total: &TokenUsage) -> String {
        if self.reports == 0 {
            return "Observed transcript usage unavailable.".to_owned();
        }
        let turns = self.turns.len();
        let counter = |value: Option<u64>, reports: usize| match value {
            None => "n/v".to_owned(),
            Some(n) if reports < turns => format!("{n} ({reports}/{turns} turns)"),
            Some(n) => n.to_string(),
        };
        format!(
            "Observed transcript usage (tokens)\nPrompt: {}\nOutput: {}\n\
             Cache read: {}\nCache write: {}\nReasoning: {}",
            counter(Some(total.prompt_tokens()), self.reports),
            counter(Some(total.output_tokens), self.reports),
            counter(total.cached_tokens, self.reads),
            counter(total.cache_write_tokens, self.writes),
            counter(total.reasoning_tokens, self.reasoning),
        )
    }
}

struct View {
    source: String,
    visit: Visit,
    switching: bool,
    input_after: Option<Instant>,
    workers: Vec<Arc<dyn HostedConnector>>,
    #[cfg(any(
        feature = "onion-dod",
        feature = "onion-cloud-files",
        all(unix, feature = "onion-fleet")
    ))]
    pinned_source: Option<Arc<dyn HostedConnector>>,
    retired_aux: VecDeque<String>,
    connection: &'static str,
    sessions: Vec<(SessionRef, SessionSummary)>,
    selected: Option<SessionRef>,
    target: Option<AttachmentRef>,
    head: Option<Cursor>,
    status_head: Cursor,
    state: Option<HostedState>,
    caps: ClientCaps,
    active: Option<TurnId>,
    turns: TurnEventState,
    items: HashSet<(SessionId, ItemId)>,
    plans: plan::History,
    plan_status: std::rc::Weak<plan_status::Panel>,
    completed_tools: HashSet<harw_types::ToolCallId>,
    usages: TranscriptUsage,
    approvals: VecDeque<ApprovalRequest>,
    approval_shown: Option<Instant>,
    question: Option<question::Question>,
    deciding: Option<ApprovalId>,
    /// Drafts refused while a worker switch is pending. The switch replaces
    /// both the composer and the transcript, so they are placed afterwards.
    refused: Vec<(AttachmentRef, String)>,
}

impl View {
    fn new(source: String, visit: Visit) -> Self {
        Self {
            source,
            visit,
            switching: false,
            input_after: None,
            workers: Vec::new(),
            #[cfg(any(
                feature = "onion-dod",
                feature = "onion-cloud-files",
                all(unix, feature = "onion-fleet")
            ))]
            pinned_source: None,
            retired_aux: VecDeque::new(),
            connection: "connecting",
            sessions: Vec::new(),
            selected: None,
            target: None,
            head: None,
            status_head: Cursor::default(),
            state: None,
            caps: ClientCaps::NONE,
            active: None,
            turns: TurnEventState::default(),
            items: HashSet::new(),
            plans: plan::History::default(),
            plan_status: std::rc::Weak::new(),
            completed_tools: HashSet::new(),
            usages: TranscriptUsage::default(),
            approvals: VecDeque::new(),
            approval_shown: None,
            question: None,
            deciding: None,
            refused: Vec::new(),
        }
    }

    fn accepts_input(&self, captured: Option<Instant>) -> bool {
        !self.switching
            && self
                .input_after
                .zip(captured)
                .is_some_and(|(drawn, read)| read >= drawn)
    }

    fn title(&self) -> String {
        let mut title = format!("{} · {}", self.source, self.connection);
        if let Some(state) = self.state.as_ref() {
            title.push_str(" · ");
            title.push_str(hosted_state_word(state));
        }
        if self.selected.is_some() && self.connection == "connected" && !self.caps.steer {
            title.push_str(" · observe-only");
        }
        title
    }

    fn notice(app: &mut ChatApp, text: &str) {
        for line in text.lines() {
            app.push_line(Role::System, sanitize_inline(line));
        }
    }

    fn apply(&mut self, app: &mut ChatApp, event: DriverEvent) {
        match event {
            DriverEvent::Connection(state) => {
                self.connection = state;
                if state == "access revoked" && auxiliary_pane_open(app) {
                    app.session_ui.overlay = None;
                }
                if state != "connected" {
                    self.head = None;
                    self.target = None;
                    self.clear_approvals(app);
                }
            }
            DriverEvent::Notice(text) => Self::notice(app, &text),
            DriverEvent::PlanStatus(ticket, snapshot) => self.receive_status(&ticket, snapshot),
            DriverEvent::Sources(sessions) if !self.switching => self.open_picker(app, sessions),
            DriverEvent::Workers(workers) if !self.switching && !auxiliary_pane_open(app) => {
                self.open_workers(app, workers)
            }
            DriverEvent::Switched(visit, source) => self.switched(app, visit, source),
            DriverEvent::SwitchRefused(reason) => {
                self.switching = false;
                Self::notice(app, &reason);
                for (reference, text) in std::mem::take(&mut self.refused) {
                    self.submit_refused(app, &reference, &text);
                }
            }
            DriverEvent::SubmitRefused(reference, text) => {
                if self.switching {
                    self.refused.push((reference, text));
                } else {
                    self.submit_refused(app, &reference, &text);
                }
            }
            DriverEvent::Attached(attached)
                if attached.reference.belongs_to(&self.visit)
                    && attached.reference.session.id == attached.summary.session_id
                    && attached.caps.observe
                    && (attached.reset
                        || self.selected.as_ref() == Some(&attached.reference.session)) =>
            {
                self.attach(app, attached)
            }
            DriverEvent::Frame(reference, envelope, head)
                if self
                    .target
                    .as_ref()
                    .is_some_and(|target| target.same(&reference))
                    && self.selected.as_ref() == Some(&reference.session)
                    && envelope.session_id == reference.session.id
                    && &envelope.session_id == app.session_id() =>
            {
                // The driver has checked generation and replay identity. Keep
                // plan events out of the local plan-store fallback, including
                // malformed projections that must produce no history entry.
                self.status_head = self.status_head.max(envelope.cursor);
                match &envelope.frame {
                    SessionFrame::Turn(TurnEvent::PlanUpdated { .. })
                    | SessionFrame::Child {
                        event: TurnEvent::PlanUpdated { .. },
                        ..
                    } => {
                        if !self.switching && self.caps.observe {
                            self.plans.apply(app, &envelope);
                        }
                    }
                    _ => self.frame(app, envelope.frame),
                }
                self.head = head;
            }
            DriverEvent::Catalog(reference, live) if self.selected.as_ref() == Some(&reference) => {
                Self::model(app, live)
            }
            DriverEvent::ApprovalDone(reference, id)
                if self
                    .target
                    .as_ref()
                    .is_some_and(|target| target.same(&reference)) =>
            {
                self.remove_approval(app, &id)
            }
            DriverEvent::ApprovalRefused(reference, id)
                if self
                    .target
                    .as_ref()
                    .is_some_and(|target| target.same(&reference))
                    && self.deciding.as_ref() == Some(&id) =>
            {
                self.show_approval(app);
            }
            _ => {}
        }
        self.dismiss_stale_status(app);
        app.session_ui.title_override = Some(self.title());
    }

    fn attach(&mut self, app: &mut ChatApp, attached: Attached) {
        let same = self.selected.as_ref() == Some(&attached.reference.session);
        self.selected = Some(attached.reference.session.clone());
        self.target = Some(attached.reference);
        self.head = attached.ready_head;
        self.status_head = attached.status_head;
        self.state = Some(attached.summary.state);
        if !matches!(
            self.state,
            Some(
                HostedState::Running
                    | HostedState::WaitingForApproval
                    | HostedState::WaitingForChild
            )
        ) {
            self.active = None;
            app.clear_live_stream();
        }
        self.caps = attached.caps;
        self.clear_approvals(app);
        if attached.reset {
            self.workers.clear();
            self.turns = TurnEventState::default();
            self.items.clear();
            self.plans = plan::History::default();
            self.completed_tools.clear();
            self.usages = TranscriptUsage::default();
            self.active = None;
            let mut next = ChatApp::hosted(attached.summary.session_id.clone(), self.title());
            if same {
                std::mem::swap(&mut next.interaction.input, &mut app.interaction.input);
            }
            if auxiliary_pane_open(app) {
                next.session_ui.overlay = app.session_ui.overlay.take();
            }
            #[cfg(all(unix, feature = "onion-terminal"))]
            {
                next.terminal_workspace = app.terminal_workspace.take();
            }
            #[cfg(all(unix, feature = "onion-operator-command"))]
            {
                next.command_workspace = app.command_workspace.take().map(|mut workspace| {
                    if !same {
                        workspace.hide();
                    }
                    workspace
                });
            }
            next.refresh_cell_aspect();
            next.viewport.full_redraw.set(true);
            *app = next;
            Self::notice(
                app,
                &format!("Hosted session {}", attached.summary.session_id.as_str()),
            );
        }
        if let Some(title) = attached.summary.title {
            app.set_session_title(sanitize_inline(&title));
        }
        if let Some(model) = attached.summary.model {
            Self::model(
                app,
                CatalogLive {
                    provider: None,
                    model: Some(model),
                },
            );
        }
    }

    fn model(app: &mut ChatApp, live: CatalogLive) {
        if let Some(model) = live.model {
            let _ = app
                .session_controller
                .set_active_model(sanitize_inline(&model));
        }
        if let Some(provider) = live.provider {
            let _ = app
                .session_controller
                .set_active_provider(sanitize_inline(&provider));
        }
    }

    fn open_workers(&mut self, app: &mut ChatApp, workers: Vec<Arc<dyn HostedConnector>>) {
        if app.approval.pending_approval_dialog.is_some() || self.question.is_some() {
            Self::notice(
                app,
                "A session approval is pending. Open /workers after resolving it.",
            );
            return;
        }
        if workers.is_empty() {
            Self::notice(app, "There are no other enrolled, pinned workers.");
            return;
        }
        app.session_ui.overlay = Some(Overlay::SessionPicker(SessionPicker::for_workers(
            workers
                .iter()
                .map(|worker| SessionEntry {
                    id: worker.alias().to_owned(),
                    title: sanitize_inline(worker.alias()),
                    project_label: Some(sanitize_inline(worker.node())),
                    last_active: std::time::SystemTime::UNIX_EPOCH,
                    turns: None,
                    badge: None,
                })
                .collect(),
        )));
        self.workers = workers;
        self.input_after = None;
    }

    fn worker_key(&mut self, app: &mut ChatApp, key: KeyEvent, driver: &Driver) -> bool {
        let Some(Overlay::SessionPicker(picker)) = app.session_ui.overlay.as_mut() else {
            return false;
        };
        if self.workers.is_empty() {
            return false;
        }
        app.session_ui.pending_quit = None;
        let choice = picker.handle_key(key);
        if choice == PickerAction::Stay {
            return true;
        }
        let workers = std::mem::take(&mut self.workers);
        app.session_ui.overlay = None;
        if let PickerAction::Open(alias) = choice
            && let Some(source) = workers.into_iter().find(|source| source.alias() == alias)
        {
            self.begin_worker_switch(app, driver, source);
        }
        true
    }

    fn begin_worker_switch(
        &mut self,
        app: &mut ChatApp,
        driver: &Driver,
        source: Arc<dyn HostedConnector>,
    ) {
        if self.send(app, driver, Action::Switch(source)) {
            app.session_ui.overlay = None;
            self.switching = true;
            self.input_after = None;
            self.retire_input(app);
            Self::notice(app, "Switching pinned worker…");
        }
    }

    fn retire_input(&mut self, app: &mut ChatApp) {
        app.interaction.input.clear();
        app.interaction.command_popup = None;
        app.interaction.mention_popup = None;
        #[cfg(all(unix, feature = "onion-terminal"))]
        if let Some(workspace) = app.terminal_workspace.as_ref() {
            let mut workspace = workspace.borrow_mut();
            if workspace.visible() {
                remote_terminal::flush_local_input();
            }
            self.retired_aux.extend(workspace.retire_hosted_visit());
        }
        #[cfg(all(unix, feature = "onion-operator-command"))]
        if let Some(note) = app
            .command_workspace
            .as_mut()
            .and_then(pinned_command::Workspace::retire_hosted_visit)
        {
            self.retired_aux.push_back(note);
        }
        while self.retired_aux.len() > 32 {
            self.retired_aux.pop_front();
        }
    }

    fn switched(&mut self, app: &mut ChatApp, visit: Visit, source: Arc<dyn HostedConnector>) {
        let notes = std::mem::take(&mut self.retired_aux);
        let refused = std::mem::take(&mut self.refused);
        *self = Self::new(source_label(source.as_ref()), visit);
        #[cfg(any(
            feature = "onion-dod",
            feature = "onion-cloud-files",
            all(unix, feature = "onion-fleet")
        ))]
        {
            self.pinned_source = Some(source);
        }
        self.retired_aux = notes;
        #[allow(unused_mut)]
        let mut next = ChatApp::hosted(SessionId::new(), self.title());
        #[cfg(all(unix, feature = "onion-terminal"))]
        {
            next.terminal_workspace = app.terminal_workspace.take();
        }
        #[cfg(all(unix, feature = "onion-operator-command"))]
        {
            next.command_workspace = app.command_workspace.take();
        }
        next.refresh_cell_aspect();
        next.viewport.full_redraw.set(true);
        *app = next;
        Self::notice(
            app,
            "Choose a session, or enter /new to create one. Review pending outcomes with /receipts.",
        );
        for (reference, text) in refused {
            self.submit_refused(app, &reference, &text);
        }
    }

    fn open_picker(&mut self, app: &mut ChatApp, sessions: Vec<(SessionRef, SessionSummary)>) {
        self.sessions = sessions;
        if !self.workers.is_empty() || auxiliary_pane_open(app) {
            return;
        }
        if self.sessions.is_empty() {
            app.session_ui.overlay = None;
            Self::notice(
                app,
                "No hosted sessions on this worker. Enter /new to create one explicitly.",
            );
            return;
        }
        if app.approval.pending_approval_dialog.is_some() || self.question.is_some() {
            Self::notice(
                app,
                "A session approval is pending. Open /sessions after resolving it.",
            );
            return;
        }
        app.open_session_picker(
            self.sessions
                .iter()
                .map(|(_, row)| crate::SessionEntry {
                    id: row.session_id.as_str().to_owned(),
                    title: sanitize_inline(row.title.as_deref().unwrap_or("Untitled")),
                    last_active: row.updated_at.into(),
                    project_label: Some(self.source.clone()),
                    turns: None,
                    badge: None,
                })
                .collect(),
        );
    }

    fn frame(&mut self, app: &mut ChatApp, frame: SessionFrame) {
        match frame {
            SessionFrame::Turn(event) => self.turn(app, event),
            SessionFrame::Child {
                agent,
                parent,
                role,
                event,
            } => {
                if let TurnEvent::ItemAdded {
                    turn_id,
                    item: TurnItem::BackgroundResult(notice),
                } = &event
                    && !self.accept_notice(&agent, turn_id, notice)
                {
                    return;
                }
                app.conversation
                    .child_stream
                    .apply(&agent, parent.as_ref(), &role, &event);
                app.absorb_child_stream_handles();
            }
            SessionFrame::Session(SessionEvent::TurnCompleted {
                session_id,
                turn_id,
                usage,
            }) if &session_id == app.session_id() => {
                self.usages
                    .record(&mut app.session_ui.total_usage, turn_id, Some(usage));
            }
            SessionFrame::Session(SessionEvent::SessionConfigured { model, .. }) => {
                Self::model(
                    app,
                    CatalogLive {
                        provider: None,
                        model: Some(model),
                    },
                );
            }
            SessionFrame::Session(SessionEvent::SessionClosed { reason, .. }) => {
                self.state = Some(HostedState::Closed);
                self.active = None;
                self.caps = ClientCaps::OBSERVE;
                self.target = None;
                self.clear_approvals(app);
                let closed = reason.map_or_else(
                    || "Session closed.".to_owned(),
                    |reason| format!("Session closed — {reason}"),
                );
                Self::notice(app, &closed);
            }
            SessionFrame::Session(SessionEvent::SessionError { message, .. })
            | SessionFrame::Session(SessionEvent::SessionFailed {
                reason: message, ..
            }) => Self::notice(app, &message),
            SessionFrame::Snapshot {
                turn_id,
                assistant_text,
                reasoning_text,
                ..
            } => {
                self.active = Some(turn_id);
                self.state = Some(HostedState::Running);
                app.conversation.live_stream = assistant_text;
                app.conversation.live_reasoning = reasoning_text.unwrap_or_default();
            }
            SessionFrame::ApprovalRequested(request) => self.queue_approval(app, request),
            SessionFrame::ApprovalResolved { request_id, .. } => {
                self.remove_approval(app, &request_id)
            }
            SessionFrame::Job {
                work_id,
                kind,
                state,
                summary,
            } => {
                let summary = summary.map_or_else(String::new, |text| format!(" — {text}"));
                Self::notice(app, &format!("Job {work_id} · {kind} · {state}{summary}"));
            }
            SessionFrame::Resync { reason, .. } => {
                Self::notice(app, &format!("Host rotated transcript history — {reason}"))
            }
            _ => {}
        }
    }

    fn turn(&mut self, app: &mut ChatApp, event: TurnEvent) {
        match event {
            TurnEvent::ItemAdded { turn_id, item } => self.item(app, turn_id, item),
            TurnEvent::TurnStarted { turn_id, .. } => {
                self.active = Some(turn_id);
                self.state = Some(HostedState::Running);
                app.clear_live_stream();
            }
            TurnEvent::TurnCompleted { turn_id, usage } => {
                self.usages
                    .record(&mut app.session_ui.total_usage, turn_id.clone(), usage);
                self.finish_turn(app, &turn_id);
            }
            TurnEvent::TurnAborted { turn_id } => {
                self.finish_turn(app, &turn_id);
                Self::notice(app, "Hosted turn interrupted.");
            }
            TurnEvent::TurnFailed {
                turn_id, reason, ..
            } => {
                self.finish_turn(app, &turn_id);
                Self::notice(app, &reason);
            }
            TurnEvent::ToolCallCompleted { ref call_id, .. }
                if !self.completed_tools.insert(call_id.clone()) => {}
            other => {
                handle_turn_event(app, &mut self.turns, other);
            }
        }
    }

    fn accept_notice(
        &mut self,
        recipient: &SessionId,
        turn: &TurnId,
        notice: &BackgroundResultItem,
    ) -> bool {
        // Validate against the enclosing event before reserving the ID. A
        // replay can belong to an older turn while an approval is pending.
        &notice.turn == turn
            && notice.result.valid_for(recipient)
            && self
                .items
                .insert((recipient.clone(), notice.result.id().clone()))
    }

    fn item(&mut self, app: &mut ChatApp, turn_id: TurnId, item: TurnItem) {
        match item {
            TurnItem::UserMessage(message)
                if self
                    .items
                    .insert((app.session_id().clone(), message.id.clone())) =>
            {
                app.push_line(Role::User, visible_message_text(&message.content));
            }
            TurnItem::AssistantMessage(message)
                if self
                    .items
                    .insert((app.session_id().clone(), message.id.clone())) =>
            {
                app.clear_live_stream();
                app.push_line(Role::Assistant, visible_message_text(&message.content));
            }
            TurnItem::BackgroundResult(notice)
                if self.accept_notice(app.session_id(), &turn_id, &notice) =>
            {
                app.push_background_result(&notice.result);
            }
            TurnItem::ToolCall(call)
                if !self.turns.pending_tool_cells.contains_key(&call.call_id) =>
            {
                handle_turn_event(
                    app,
                    &mut self.turns,
                    TurnEvent::ToolCallRequested {
                        turn_id,
                        call_id: call.call_id,
                        tool_name: call.tool_name,
                        arguments: call.arguments,
                    },
                );
            }
            TurnItem::ToolResult(result) if self.completed_tools.insert(result.call_id.clone()) => {
                handle_turn_event(
                    app,
                    &mut self.turns,
                    TurnEvent::ToolCallCompleted {
                        turn_id,
                        call_id: result.call_id,
                        result: result.result,
                        duration_ms: result.duration_ms,
                        placement: None,
                    },
                );
            }
            TurnItem::Reasoning(_) | TurnItem::Error(_) => {
                handle_turn_event(app, &mut self.turns, TurnEvent::ItemAdded { turn_id, item });
            }
            _ => {}
        }
    }

    fn finish_turn(&mut self, app: &mut ChatApp, turn: &TurnId) {
        if self.active.as_ref() == Some(turn) {
            self.active = None;
            self.state = Some(HostedState::Idle);
            app.clear_live_stream();
        }
    }

    fn expire_quit_arm(&self, app: &mut ChatApp) {
        if app
            .session_ui
            .pending_quit
            .is_some_and(|arm| arm.at.elapsed() > QUIT_HINT_WINDOW)
        {
            app.session_ui.pending_quit = None;
        }
    }

    fn handle_input(
        &mut self,
        app: &mut ChatApp,
        event: TuiEvent,
        input_time: Option<Instant>,
        bus: &HarwEventSender,
        driver: &Driver,
    ) -> bool {
        self.expire_quit_arm(app);
        #[cfg(not(any(
            feature = "onion-dod",
            feature = "onion-cloud-files",
            all(unix, feature = "onion-fleet")
        )))]
        let _ = input_time;
        if let Some(redraw) = scroll_routing::route_scroll_input(app, &event) {
            return redraw;
        }
        if self.question.is_some()
            && matches!(&event, TuiEvent::Key(_) | TuiEvent::Paste(_))
            && !matches!(&event,TuiEvent::Key(key) if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code,KeyCode::Char('d' | 'D')))
        {
            return self.question_event(app, event, input_time, driver);
        }
        match event {
            TuiEvent::Key(key) => {
                let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c' | 'C'));
                let ctrl_d = key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('d' | 'D'));
                if (ctrl_c || ctrl_d) && self.plan_status.strong_count() > 0 {
                    app.session_ui.overlay = None;
                    app.session_ui.pending_quit = None;
                    return true;
                }
                if ctrl_c
                    && !auxiliary_pane_open(app)
                    && app.session_ui.pending_quit.is_none()
                    && self.request_interrupt(app, driver)
                {
                    app.session_ui.pending_quit = Some(QuitArm {
                        label: "Ctrl+C",
                        at: Instant::now(),
                    });
                    return true;
                }
                if !ctrl_c && !ctrl_d && app.approval.pending_approval_dialog.is_some() {
                    self.approval_key(app, key, driver);
                    return true;
                }
                #[cfg(feature = "onion-dod")]
                if !ctrl_c
                    && !ctrl_d
                    && let Some(Overlay::HostedDod(view)) = app.session_ui.overlay.as_mut()
                {
                    if view.key(key, input_time) {
                        app.session_ui.overlay = None;
                    }
                    app.session_ui.pending_quit = None;
                    return true;
                }
                #[cfg(feature = "onion-cloud-files")]
                if !ctrl_c
                    && !ctrl_d
                    && let Some(Overlay::HostedFiles(view)) = app.session_ui.overlay.as_mut()
                {
                    if view.key(key, input_time) {
                        app.session_ui.overlay = None;
                    }
                    app.session_ui.pending_quit = None;
                    return true;
                }
                #[cfg(all(unix, feature = "onion-fleet"))]
                if !ctrl_c
                    && !ctrl_d
                    && let Some(Overlay::HostedFleet(view)) = app.session_ui.overlay.as_mut()
                {
                    if view.key(key, input_time) {
                        app.session_ui.overlay = None;
                    }
                    app.session_ui.pending_quit = None;
                    return true;
                }
                if !ctrl_c && !ctrl_d && self.worker_key(app, key, driver) {
                    return true;
                }
                // Shared composer and overlay routing, without local runtime hotkeys.
                crate::i18n::with_language(app.language, || {
                    key_routing::scroll_and_composer_key(app, key, bus)
                })
            }
            TuiEvent::Paste(_)
                if app.session_ui.overlay.is_some()
                    || app.approval.pending_approval_dialog.is_some() =>
            {
                false
            }
            TuiEvent::Paste(text) => {
                app.interaction
                    .input
                    .insert_paste(&text.replace("\r\n", "\n").replace('\r', "\n"));
                app.sync_popup();
                true
            }
            TuiEvent::Resize(_, _) => {
                #[cfg(feature = "onion-dod")]
                if let Some(Overlay::HostedDod(view)) = app.session_ui.overlay.as_mut() {
                    view.invalidate_draw();
                }
                #[cfg(feature = "onion-cloud-files")]
                if let Some(Overlay::HostedFiles(view)) = app.session_ui.overlay.as_mut() {
                    view.invalidate_draw();
                }
                #[cfg(all(unix, feature = "onion-fleet"))]
                if let Some(Overlay::HostedFleet(view)) = app.session_ui.overlay.as_mut() {
                    view.invalidate_draw();
                }
                self.approval_shown = None;
                app.viewport.full_redraw.set(true);
                app.refresh_cell_aspect();
                true
            }
            TuiEvent::Mouse(_) | TuiEvent::Draw => false,
        }
    }

    fn handle_effect(&mut self, app: &mut ChatApp, event: HarwEvent, driver: &Driver) -> bool {
        match event {
            HarwEvent::Quit => return true,
            HarwEvent::SystemMessage(text) => Self::notice(app, &text),
            HarwEvent::Submit(text) => {
                if let (Some(reference), Some(head)) = (self.target.clone(), self.head)
                    && self.connection == "connected"
                    && self.caps.steer
                {
                    self.send(app, driver, Action::Submit(reference, head, text));
                } else {
                    Self::notice(
                        app,
                        "A connected, caught-up session with steering access is required to submit.",
                    );
                    self.restore_draft(app, &text);
                }
            }
            HarwEvent::Command(line) => return self.command(app, driver, &line),
        }
        false
    }

    fn command(&mut self, app: &mut ChatApp, driver: &Driver, line: &str) -> bool {
        let line = line.trim();
        let (command, arg) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(cmd, rest)| (cmd, rest.trim()));
        let arg = (!arg.is_empty()).then(|| arg.to_owned());
        let action = match command {
            "/detach" | "/quit" | "/q" => return true,
            "/help" => {
                Self::notice(app, HOSTED_HELP);
                return false;
            }
            "/dod" => {
                #[cfg(feature = "onion-dod")]
                if arg.is_none()
                    && app.approval.pending_approval_dialog.is_none()
                    && self.question.is_none()
                    && let Some(source) = self.pinned_source.clone()
                {
                    app.session_ui.overlay = Some(Overlay::HostedDod(Box::new(
                        super::hosted_dod::HostedDod::open(source),
                    )));
                    return false;
                }
                Self::notice(app, "Use /dod on an enrolled Onion worker with DoD access.");
                return false;
            }
            "/files" => {
                #[cfg(feature = "onion-cloud-files")]
                if arg.is_none()
                    && app.approval.pending_approval_dialog.is_none()
                    && self.question.is_none()
                    && let Some(source) = self.pinned_source.clone()
                {
                    app.session_ui.overlay = Some(Overlay::HostedFiles(Box::new(
                        super::hosted_files::HostedFiles::open(source),
                    )));
                    return false;
                }
                Self::notice(
                    app,
                    "Use /files on an enrolled Onion worker with Cloud Files access.",
                );
                return false;
            }
            "/fleet" => {
                #[cfg(all(unix, feature = "onion-fleet"))]
                if arg.is_none()
                    && app.approval.pending_approval_dialog.is_none()
                    && self.question.is_none()
                    && let Some(source) = self.pinned_source.clone()
                {
                    app.session_ui.overlay = Some(Overlay::HostedFleet(Box::new(
                        super::hosted_fleet::HostedFleet::open(source),
                    )));
                    return false;
                }
                Self::notice(
                    app,
                    "Use /fleet with a configured, independently enrolled Fleet owner.",
                );
                return false;
            }
            "/sessions" => Action::Discover,
            "/workers" => Action::Workers,
            "/receipts" => {
                for line in &self.retired_aux {
                    Self::notice(app, line);
                }
                Action::Receipts
            }
            "/review" => {
                let Some(id) = arg else {
                    Self::notice(
                        app,
                        "Use /receipts to find the receipt ID. Inspect its worker before entering /review <receipt>.",
                    );
                    return false;
                };
                Action::Review(id)
            }
            "/new" => Action::New(arg),
            "/reconnect" => Action::Reconnect,
            "/command" | "/terminal" => {
                Self::notice(
                    app,
                    "This attachment has no active operator command or terminal route for that action.",
                );
                return false;
            }
            "/interrupt" => {
                if !self.request_interrupt(app, driver) {
                    Self::notice(app, "No interruptible hosted turn is visible.");
                }
                return false;
            }
            "/resume" => {
                let target = arg.as_deref().and_then(|id| {
                    self.sessions
                        .iter()
                        .find(|(target, _)| target.id.as_str() == id)
                });
                let Some((target, _)) = target else {
                    self.send(app, driver, Action::Discover);
                    return false;
                };
                Action::Attach(target.clone())
            }
            "/status" | "/usage" => {
                self.report_status(app, command == "/usage");
                return false;
            }
            "/plan-status" => {
                if arg.is_some() {
                    Self::notice(
                        app,
                        "Use /plan-status without arguments on the selected session.",
                    );
                } else {
                    self.open_status(app, driver);
                }
                return false;
            }
            command if command.starts_with('!') => {
                Self::notice(
                    app,
                    "Local shell is unavailable on a hosted attachment. Use an explicitly selected operator command or terminal when available.",
                );
                return false;
            }
            command => {
                let Some(reference) = self.target.clone() else {
                    Self::notice(app, "Select a hosted session or use /new first.");
                    return false;
                };
                match (command, arg) {
                    ("/model" | "/models", model) => Action::Model(reference, model),
                    ("/mode", Some(mode)) => Action::Mode(reference, mode),
                    ("/effort", Some(effort)) => Action::Effort(reference, effort),
                    ("/continue", None) => Action::Resume(reference),
                    ("/commands", None) => Action::Commands(reference),
                    _ if command.starts_with('/') => Action::Command(reference, line.to_owned()),
                    _ => {
                        Self::notice(
                            app,
                            "This local action is unavailable on a hosted attachment.",
                        );
                        return false;
                    }
                }
            }
        };
        self.send(app, driver, action);
        false
    }

    fn report_status(&self, app: &mut ChatApp, include_usage: bool) {
        let (provider, model) = app.live_model();
        Self::notice(
            app,
            &format!(
                "{} · model {} · provider {}",
                self.title(),
                model.as_deref().unwrap_or("unknown"),
                provider.as_deref().unwrap_or("unknown")
            ),
        );
        if include_usage {
            let report = self.usages.report(&app.session_ui.total_usage);
            Self::notice(app, &report);
        }
        if let Some(context) = app.session_controller.context_usage() {
            Self::notice(app, &harw_ops::status::format_context_line(&context));
        }
        if let Some(diagnostics) = app.session_controller.request_diagnostics() {
            Self::notice(
                app,
                &harw_ops::status::format_request_diagnostics(&diagnostics),
            );
        } else {
            Self::notice(app, "Last model round diagnostics unavailable.");
        }
    }

    fn send(&self, app: &mut ChatApp, driver: &Driver, action: Action) -> bool {
        match driver.send(&self.visit, action) {
            Ok(()) => true,
            Err(action) => {
                if let Action::Submit(_, _, draft) = action {
                    self.restore_draft(app, &draft);
                }
                Self::notice(
                    app,
                    "The hosted request queue is unavailable. Try again after checking the connection.",
                );
                false
            }
        }
    }

    fn restore_draft(&self, app: &mut ChatApp, text: &str) {
        if app.interaction.input.text().is_empty() {
            app.interaction.input.insert_str(text);
            app.sync_popup();
        } else {
            Self::unsent(app, text);
        }
    }

    /// Returns a draft the host did not take. A redial issues a new attachment
    /// for the same session, so only the session decides where it belongs.
    fn submit_refused(&self, app: &mut ChatApp, reference: &AttachmentRef, text: &str) {
        if self.selected.as_ref() == Some(&reference.session) {
            self.restore_draft(app, text);
        } else {
            Self::unsent(app, text);
        }
    }

    fn unsent(app: &mut ChatApp, text: &str) {
        Self::notice(app, &format!("Not sent: {text}"));
    }

    fn request_interrupt(&self, app: &mut ChatApp, driver: &Driver) -> bool {
        match (self.target.clone(), self.active.clone()) {
            (Some(reference), Some(turn)) if self.caps.steer && self.connection == "connected" => {
                self.send(app, driver, Action::Interrupt(reference, turn))
            }
            _ => false,
        }
    }

    fn clear_approvals(&mut self, app: &mut ChatApp) {
        self.close_question(app);
        self.approvals.clear();
        self.approval_shown = None;
        self.deciding = None;
        app.approval.pending_approval_dialog = None;
    }

    fn queue_approval(&mut self, app: &mut ChatApp, request: ApprovalRequest) {
        if request.is_expired(jiff::Timestamp::now())
            || self.approvals.iter().any(|entry| entry.id == request.id)
        {
            return;
        }
        if !self.caps.approve {
            Self::notice(
                app,
                &format!("Approval pending on worker — {}", request.summary),
            );
            return;
        }
        self.approvals.push_back(request);
        if app.approval.pending_approval_dialog.is_none() && self.question.is_none() {
            self.show_approval(app);
        }
    }

    fn remove_approval(&mut self, app: &mut ChatApp, id: &ApprovalId) {
        let was_current = self
            .approvals
            .front()
            .is_some_and(|request| &request.id == id);
        self.approvals.retain(|request| &request.id != id);
        if was_current {
            self.show_approval(app);
        }
    }

    fn show_approval(&mut self, app: &mut ChatApp) {
        self.close_question(app);
        self.approval_shown = None;
        self.deciding = None;
        if let Some(request) = self.approvals.front()
            && !request.is_expired(jiff::Timestamp::now())
            && let Some(question) = question::Question::open(app, request)
        {
            app.approval.pending_approval_dialog = None;
            self.question = Some(question);
            app.session_ui.overlay = None;
            self.workers.clear();
            return;
        }
        app.approval.pending_approval_dialog = self
            .approvals
            .front()
            .filter(|request| !request.is_expired(jiff::Timestamp::now()))
            .map(|request| {
                // The common renderer takes a ToolCall shape. The work id is
                // display-only, and responding always uses the exact approval id.
                let summary = describe(request);
                let wall_seconds = request
                    .timeout_at
                    .as_second()
                    .saturating_sub(jiff::Timestamp::now().as_second());
                let deadline =
                    Instant::now() + Duration::from_secs(wall_seconds.clamp(0, 86_400) as u64);
                ApprovalDialog::new(ApprovalDialogRequest {
                    call: ToolCall {
                        id: harw_types::ToolCallId::from_str(summary.call_id),
                        name: ToolName::new(summary.tool),
                        arguments: summary.arguments,
                    },
                    cwd: match &request.kind {
                        ApprovalKind::Exec { cwd, .. } => Some(cwd.clone()),
                        _ => None,
                    },
                    justification: Some(request.summary.clone()),
                    risk: Some(request.risk.to_string()),
                    origin: Some(self.source.clone()),
                    remember_rule: None,
                    deadline,
                    reason_input_enabled: true,
                })
                .once_only()
            });
        if app.approval.pending_approval_dialog.is_some() || self.question.is_some() {
            // The approval replaces the editor. It must not be hidden behind
            // an open session picker or an auxiliary workspace.
            app.session_ui.overlay = None;
            self.workers.clear();
        }
    }

    fn did_draw(&mut self, app: &mut ChatApp) {
        #[cfg(feature = "onion-dod")]
        if let Some(Overlay::HostedDod(view)) = app.session_ui.overlay.as_mut() {
            view.did_draw();
        }
        #[cfg(feature = "onion-cloud-files")]
        if let Some(Overlay::HostedFiles(view)) = app.session_ui.overlay.as_mut() {
            view.did_draw();
        }
        #[cfg(all(unix, feature = "onion-fleet"))]
        if let Some(Overlay::HostedFleet(view)) = app.session_ui.overlay.as_mut() {
            view.did_draw();
        }
        if !self.switching {
            self.input_after.get_or_insert_with(Instant::now);
        }
        let area = app.viewport.last_regions.get().dialog;
        let visible = if let Some(question) = &self.question {
            match question {
                question::Question::Prompt(_) => {
                    app.session_ui.plan_ui.is_open()
                        && area.is_some_and(|area| area.width >= 18 && area.height >= 7)
                }
                question::Question::Unavailable => !self.switching,
            }
        } else {
            app.approval.pending_approval_dialog.is_some()
                && area.is_some_and(|area| area.width >= 12 && area.height >= 6)
        };
        if visible {
            self.approval_shown.get_or_insert_with(Instant::now);
        } else {
            self.approval_shown = None;
        }
    }

    fn approval_key(&mut self, app: &mut ChatApp, key: KeyEvent, driver: &Driver) {
        if self.deciding.is_some() {
            return;
        }
        let Some(shown) = self.approval_shown else {
            return;
        };
        let Some(dialog) = app.approval.pending_approval_dialog.as_mut() else {
            return;
        };
        let Some(request) = self
            .approvals
            .front()
            .filter(|a| !a.is_expired(jiff::Timestamp::now()))
        else {
            return;
        };
        let DialogAction::Decided(choice) =
            dialog.handle_key(key, approval_dialog_key_is_armed(key, shown.elapsed()))
        else {
            return;
        };
        let (decision, reason) = match choice {
            ApprovalChoice::Approve => {
                let decision = [ReviewDecision::ApprovedOnce, ReviewDecision::Approved]
                    .into_iter()
                    .find(|decision| request.decisions.contains(decision));
                (decision, None)
            }
            ApprovalChoice::Reject { reason } => (
                request
                    .decisions
                    .contains(&ReviewDecision::Rejected)
                    .then_some(ReviewDecision::Rejected),
                reason,
            ),
            _ => (None, None),
        };
        let (Some(reference), Some(decision)) = (self.target.clone(), decision) else {
            return;
        };
        let request_id = request.id.clone();
        let params = ApprovalRespondParams {
            request_id: request_id.clone(),
            decision,
            reason,
        };
        if let Some(action) = Action::reviewed_response(reference, request, params)
            && self.send(app, driver, action)
        {
            self.deciding = Some(request_id);
        }
    }

    fn tick(&mut self, app: &mut ChatApp, spinner: &mut Spinner, driver: &Driver) -> bool {
        let _ = driver;
        let mut redraw = self.dismiss_stale_status(app);
        #[cfg(feature = "onion-dod")]
        if let Some(Overlay::HostedDod(view)) = app.session_ui.overlay.as_mut() {
            redraw |= view.poll();
        }
        #[cfg(feature = "onion-cloud-files")]
        if let Some(Overlay::HostedFiles(view)) = app.session_ui.overlay.as_mut() {
            redraw |= view.poll();
        }
        #[cfg(all(unix, feature = "onion-fleet"))]
        if let Some(Overlay::HostedFleet(view)) = app.session_ui.overlay.as_mut() {
            let update = view.poll();
            redraw |= update.redraw;
            if let Some(source) = update.switch {
                self.begin_worker_switch(app, driver, source);
            }
        }
        let before = self.approvals.len();
        if self
            .approvals
            .front()
            .is_some_and(|approval| approval.is_expired(jiff::Timestamp::now()))
        {
            self.approvals
                .retain(|approval| !approval.is_expired(jiff::Timestamp::now()));
            self.show_approval(app);
        }
        redraw |= before != self.approvals.len();
        if self.active.is_some()
            || app.approval.pending_approval_dialog.is_some()
            || self.question.is_some()
        {
            spinner.tick();
            redraw = true;
        }
        redraw
    }
}

fn auxiliary_pane_open(app: &ChatApp) -> bool {
    #[cfg(feature = "onion-dod")]
    if matches!(app.session_ui.overlay, Some(Overlay::HostedDod(_))) {
        return true;
    }
    #[cfg(feature = "onion-cloud-files")]
    if matches!(app.session_ui.overlay, Some(Overlay::HostedFiles(_))) {
        return true;
    }
    #[cfg(all(unix, feature = "onion-fleet"))]
    if matches!(app.session_ui.overlay, Some(Overlay::HostedFleet(_))) {
        return true;
    }
    let _ = app;
    false
}

#[cfg(test)]
fn attachment_for_test(reference: &AttachmentRef, reset: bool) -> Attached {
    Attached {
        reference: reference.clone(),
        summary: SessionSummary {
            session_id: reference.session.id.clone(),
            title: None,
            tenant: None,
            state: HostedState::Idle,
            attached: 1,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        },
        caps: ClientCaps::OBSERVE,
        reset,
        ready_head: None,
        status_head: Cursor::default(),
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::items::AssistantMessageItem;
    use harw_types::background_result::{BackgroundResult, BackgroundSource};

    use super::*;
    use crate::test_support::{TestError, TestResult};

    fn notice(
        recipient: &SessionId,
        turn: &TurnId,
        id: &ItemId,
        text: &str,
    ) -> TestResult<TurnEvent> {
        let result = BackgroundResult::capture_with_id(
            id.clone(),
            recipient.clone(),
            BackgroundSource::OperatorShell {
                request: id.clone(),
            },
            text.to_owned(),
        )
        .ok_or(TestError::Missing("background result"))?;
        Ok(TurnEvent::ItemAdded {
            turn_id: turn.clone(),
            item: TurnItem::BackgroundResult(BackgroundResultItem {
                turn: turn.clone(),
                result,
            }),
        })
    }

    #[test]
    fn notice_replay_and_live_share_one_row_without_disturbing_approval_or_answer() -> TestResult {
        for replay_first in [true, false] {
            let mut view = View::new("worker".into(), Visit::new());
            view.caps = ClientCaps::OPERATE;
            let mut app = ChatApp::hosted(SessionId::new(), view.title());
            let turn = TurnId::new();
            let event = notice(app.session_id(), &turn, &ItemId::new(), "worker result")?;
            if replay_first {
                view.active = Some(TurnId::new());
                view.frame(&mut app, SessionFrame::Turn(event.clone()));
                assert_eq!(app.conversation.cells.len(), 1);
            }
            view.active = Some(turn.clone());
            view.frame(&mut app, SessionFrame::Turn(event.clone()));
            let answer = TurnEvent::ItemAdded {
                turn_id: turn.clone(),
                item: TurnItem::AssistantMessage(AssistantMessageItem {
                    id: ItemId::new(),
                    content: vec![ContentPart::Text {
                        text: "answer".into(),
                    }],
                    phase: Some(harw_types::MessagePhase::FinalAnswer),
                }),
            };
            view.turn(&mut app, answer.clone());
            view.turn(
                &mut app,
                TurnEvent::TurnCompleted {
                    turn_id: turn,
                    usage: None,
                },
            );

            let now = jiff::Timestamp::now();
            let request = ApprovalRequest {
                id: ApprovalId::new(),
                work_id: harw_types::WorkId::new(),
                kind: ApprovalKind::DynamicTool {
                    turn_id: TurnId::new(),
                    tool_name: "fs.read".into(),
                    arguments: serde_json::json!({ "path": "notes" }),
                },
                summary: "Review read".into(),
                risk: harw_types::RiskLevel::Medium,
                requested_at: now,
                timeout_at: ApprovalRequest::default_timeout_at(now),
                decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
            };
            view.active = Some(request.kind.turn_id().clone());
            let id = request.id.clone();
            view.frame(&mut app, SessionFrame::ApprovalRequested(request));
            if !replay_first {
                view.frame(&mut app, SessionFrame::Turn(event));
            }
            view.turn(&mut app, answer);
            assert_eq!(view.approvals.front().map(|r| &r.id), Some(&id));
            assert!(app.approval.pending_approval_dialog.is_some());
            assert_eq!(app.conversation.cells.len(), 2);
            assert_eq!(
                app.session_ui.export_entries,
                [
                    ExportEntry::Notice("worker result".into()),
                    ExportEntry::Assistant("answer".into())
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn wrong_recipient_and_turn_do_not_reserve_an_id_or_enter_history() -> TestResult {
        let mut view = View::new("worker".into(), Visit::new());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let turn = TurnId::new();
        let id = ItemId::new();
        let foreign = notice(&SessionId::new(), &turn, &id, "wrong recipient")?;
        view.turn(&mut app, foreign);
        let mut wrong = notice(app.session_id(), &turn, &id, "wrong turn")?;
        if let TurnEvent::ItemAdded { turn_id, .. } = &mut wrong {
            *turn_id = TurnId::new();
        }
        view.turn(&mut app, wrong);
        assert!(app.conversation.cells.is_empty());
        assert!(app.session_ui.export_entries.is_empty());
        assert!(view.items.is_empty());

        for distinct in [id, ItemId::new()] {
            let valid = notice(app.session_id(), &turn, &distinct, "same text")?;
            view.turn(&mut app, valid);
        }
        assert_eq!(app.conversation.cells.len(), 2);
        assert_eq!(
            app.session_ui.export_entries,
            vec![ExportEntry::Notice("same text".into()); 2]
        );
        Ok(())
    }

    #[test]
    fn switching_attachments_replaces_notice_history_and_fences_late_frames() -> TestResult {
        let visit = Visit::new();
        let delivered = |reference: &AttachmentRef, frame| {
            let envelope = harw_protocol::FrameEnvelope {
                session_id: reference.session.id.clone(),
                cursor: Cursor::start(0),
                frame,
            };
            DriverEvent::Frame(reference.clone(), envelope, None)
        };
        let mut view = View::new("worker".into(), visit.clone());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let turn = TurnId::new();
        let id = ItemId::new();
        let old = AttachmentRef::for_test(visit.clone(), SessionId::new());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&old, true)),
        );
        let previous = SessionFrame::Turn(notice(&old.session.id, &turn, &id, "old")?);
        view.apply(&mut app, delivered(&old, previous.clone()));
        assert!(matches!(
            app.session_ui.export_entries.last(),
            Some(ExportEntry::Notice(text)) if text == "old"
        ));

        let current = AttachmentRef::for_test(visit, SessionId::new());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&current, true)),
        );
        let late = SessionFrame::Turn(notice(&current.session.id, &turn, &id, "stale source")?);
        view.apply(&mut app, delivered(&old, late));
        view.apply(&mut app, delivered(&current, previous));
        assert!(view.items.is_empty());
        let valid = SessionFrame::Turn(notice(&current.session.id, &turn, &id, "new")?);
        view.apply(&mut app, delivered(&current, valid.clone()));
        view.apply(&mut app, delivered(&current, valid));
        assert!(matches!(
            app.session_ui.export_entries.as_slice(),
            [ExportEntry::System(_), ExportEntry::Notice(text)] if text == "new"
        ));
        Ok(())
    }

    #[test]
    fn child_notice_is_bound_to_the_agent_and_does_not_consume_a_root_id() -> TestResult {
        let mut view = View::new("worker".into(), Visit::new());
        let root = SessionId::new();
        let child = SessionId::new();
        let mut app = ChatApp::hosted(root.clone(), view.title());
        app.conversation
            .child_stream
            .set_mode(crate::child_stream::ChildStreamMode::All);
        let block = app
            .conversation
            .child_stream
            .attach_root_child(child.as_str(), "worker")
            .ok_or(TestError::Missing("child block"))?;
        let turn = TurnId::new();
        let id = ItemId::new();
        let root_notice = notice(&root, &turn, &id, "root only")?;
        let child_notice = notice(&child, &turn, &id, "child only")?;
        for event in [root_notice.clone(), child_notice.clone(), child_notice] {
            view.frame(
                &mut app,
                SessionFrame::Child {
                    agent: child.clone(),
                    parent: Some(root.clone()),
                    role: "worker".into(),
                    event,
                },
            );
        }
        let lines = block
            .lock()
            .map_err(|_| TestError::Unexpected("child block lock poisoned".into()))?
            .display_lines(100, style::Theme::Dark);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].to_string().contains("child only"));
        view.turn(&mut app, root_notice);
        assert_eq!(
            app.session_ui.export_entries,
            [ExportEntry::Notice("root only".into())]
        );
        Ok(())
    }

    fn system_lines(app: &ChatApp) -> Vec<&str> {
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
    fn a_refused_submission_returns_to_its_own_composer_or_stays_visible() {
        let visit = Visit::new();
        let mut view = View::new("worker".into(), visit.clone());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let sent = AttachmentRef::for_test(visit.clone(), SessionId::new());
        // A redial gives the same session a new attachment.
        let current = AttachmentRef::for_test(visit.clone(), sent.session.id.clone());
        assert!(!sent.same(&current));
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&current, true)),
        );
        app.session_ui.export_entries.clear();

        view.apply(
            &mut app,
            DriverEvent::SubmitRefused(sent.clone(), "first\nsecond".into()),
        );
        assert_eq!(app.interaction.input.text(), "first\nsecond");
        assert!(system_lines(&app).is_empty());

        view.apply(
            &mut app,
            DriverEvent::SubmitRefused(sent.clone(), "later\ndraft".into()),
        );
        assert_eq!(app.interaction.input.text(), "first\nsecond");
        assert_eq!(system_lines(&app), ["Not sent: later", "draft"]);

        let other = AttachmentRef::for_test(visit, SessionId::new());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&other, true)),
        );
        app.session_ui.export_entries.clear();
        view.apply(
            &mut app,
            DriverEvent::SubmitRefused(sent, "for the previous session".into()),
        );
        assert!(app.interaction.input.text().is_empty());
        assert_eq!(system_lines(&app), ["Not sent: for the previous session"]);
    }

    #[test]
    fn a_draft_refused_during_a_worker_switch_waits_for_its_outcome() {
        let visit = Visit::new();
        let mut view = View::new("worker".into(), visit.clone());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let target = AttachmentRef::for_test(visit, SessionId::new());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&target, true)),
        );
        view.switching = true;
        view.apply(
            &mut app,
            DriverEvent::SubmitRefused(target, "kept draft".into()),
        );
        assert!(app.interaction.input.text().is_empty());
        view.apply(
            &mut app,
            DriverEvent::SwitchRefused("worker unavailable".into()),
        );
        assert_eq!(app.interaction.input.text(), "kept draft");
        assert!(view.refused.is_empty());
    }

    #[test]
    fn hosted_projection_has_no_local_authority() {
        let app = ChatApp::hosted(SessionId::new(), "worker · pinned-node".into());
        assert!(app.sandbox().is_err());
        assert!(app.runtime().is_none());
        assert!(app.adapters().is_empty());
    }

    #[test]
    fn a_final_item_rendered_by_replay_and_live_appears_once() {
        let mut view = View::new("worker".into(), Visit::new());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let turn_id = TurnId::new();
        let item = TurnItem::AssistantMessage(AssistantMessageItem {
            id: ItemId::new(),
            content: vec![ContentPart::Text {
                text: "host response".into(),
            }],
            phase: Some(harw_types::MessagePhase::FinalAnswer),
        });
        view.turn(
            &mut app,
            TurnEvent::ItemAdded {
                turn_id: turn_id.clone(),
                item: item.clone(),
            },
        );
        view.turn(&mut app, TurnEvent::ItemAdded { turn_id, item });
        assert_eq!(app.conversation.cells.len(), 1);
        assert!(
            matches!(app.session_ui.export_entries.as_slice(), [ExportEntry::Assistant(text)] if text == "host response")
        );
    }
}

#[cfg(test)]
mod context_tests {
    use super::*;

    fn usage_report(view: &View, app: &mut ChatApp) -> String {
        app.session_ui.export_entries.clear();
        view.report_status(app, true);
        app.session_ui
            .export_entries
            .iter()
            .filter_map(|entry| match entry {
                ExportEntry::System(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hosted_usage_counts_each_completed_turn_once_and_keeps_rounds_separate() {
        for session_first in [false, true] {
            let mut view = View::new("worker".into(), Visit::new());
            let session_id = SessionId::new();
            let mut app = ChatApp::hosted(session_id.clone(), view.title());
            let turn_id = TurnId::new();
            let usage = TokenUsage {
                input_tokens: 100,
                cached_tokens: Some(90),
                ..Default::default()
            };
            let session = SessionFrame::Session(SessionEvent::TurnCompleted {
                session_id,
                turn_id: turn_id.clone(),
                usage: usage.clone(),
            });
            let turn = SessionFrame::Turn(TurnEvent::TurnCompleted {
                turn_id,
                usage: Some(usage),
            });
            let frames = if session_first {
                [session, turn]
            } else {
                [turn, session]
            };
            for frame in frames {
                view.frame(&mut app, frame);
            }
            let turn_id = TurnId::new();
            let usage = TokenUsage {
                input_tokens: 10,
                cached_tokens: Some(90),
                cache_write_tokens: Some(5),
                cache_separate: true,
                ..Default::default()
            };
            view.turn(
                &mut app,
                TurnEvent::ContextUpdated {
                    turn_id: turn_id.clone(),
                    used_tokens: 91,
                    window_tokens: 300,
                    history_items_dropped: 0,
                    estimated_next_tokens: None,
                    threshold_tokens: None,
                    reserve_tokens: None,
                    diagnostics: Some(harw_types::RequestDiagnostics {
                        estimated_prompt_tokens: 17,
                        observed_usage: Some(usage.clone()),
                        ..Default::default()
                    }),
                },
            );
            view.turn(
                &mut app,
                TurnEvent::TurnCompleted {
                    turn_id,
                    usage: Some(usage),
                },
            );
            let report = usage_report(&view, &mut app);
            assert!(
                report.contains("Prompt: 205\nOutput: 0\nCache read: 180"),
                "{report}"
            );
            assert!(
                report.contains("Cache write: 5 (1/2 turns)\nReasoning: n/v"),
                "{report}"
            );
            assert!(report.contains("17 Tokens / 0 Byte"), "{report}");
            assert!(
                report.contains("Prompt 105, Cache-Read 90, Cache-Write 5"),
                "{report}"
            );
        }
    }

    #[test]
    fn foreign_session_usage_cannot_claim_a_turn_or_enter_the_inspector() {
        let mut view = View::new("worker".into(), Visit::new());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let turn_id = TurnId::from_str("private-turn-label");
        app.push_line(Role::User, "private-prompt-text");
        view.frame(
            &mut app,
            SessionFrame::Session(SessionEvent::TurnCompleted {
                session_id: SessionId::from_str("private-foreign-session"),
                turn_id: turn_id.clone(),
                usage: TokenUsage {
                    input_tokens: 123_456,
                    ..Default::default()
                },
            }),
        );
        assert!(view.usages.turns.is_empty());
        assert!(usage_report(&view, &mut app).contains("Observed transcript usage unavailable."));

        view.turn(
            &mut app,
            TurnEvent::TurnCompleted {
                turn_id,
                usage: Some(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 7,
                    cached_tokens: Some(90),
                    cache_write_tokens: Some(5),
                    cache_separate: true,
                    reasoning_tokens: Some(0),
                }),
            },
        );
        let report = usage_report(&view, &mut app);
        assert!(report.contains("Prompt: 105\nOutput: 7"));
        assert!(report.contains("Cache read: 90\nCache write: 5\nReasoning: 0"));
        assert!(!report.contains("private-"));
        assert!(!report.contains("123456"));
    }

    #[test]
    fn missing_completion_can_be_filled_by_a_later_report_of_zero() {
        let mut view = View::new("worker".into(), Visit::new());
        let session_id = SessionId::new();
        let mut app = ChatApp::hosted(session_id.clone(), view.title());
        let turn_id = TurnId::new();
        view.turn(
            &mut app,
            TurnEvent::TurnCompleted {
                turn_id: turn_id.clone(),
                usage: None,
            },
        );
        assert!(usage_report(&view, &mut app).contains("Observed transcript usage unavailable."));
        view.frame(
            &mut app,
            SessionFrame::Session(SessionEvent::TurnCompleted {
                session_id,
                turn_id,
                usage: TokenUsage {
                    cache_write_tokens: Some(0),
                    ..Default::default()
                },
            }),
        );
        assert_eq!(app.display_usage().cache_write_tokens, Some(0));
        let report = usage_report(&view, &mut app);
        assert!(report.contains("Prompt: 0\nOutput: 0"), "{report}");
        assert!(
            report.contains("Cache read: n/v\nCache write: 0"),
            "{report}"
        );
        view.turn(
            &mut app,
            TurnEvent::TurnCompleted {
                turn_id: TurnId::new(),
                usage: None,
            },
        );
        let partial = usage_report(&view, &mut app);
        assert!(partial.contains("Prompt: 0 (1/2 turns)"), "{partial}");
        assert!(partial.contains("Cache write: 0 (1/2 turns)"), "{partial}");
    }

    #[test]
    fn hosted_status_uses_round_diagnostics_and_clears_an_older_sender_projection() {
        let mut view = View::new("worker".into(), Visit::new());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let context = |diagnostics| TurnEvent::ContextUpdated {
            turn_id: TurnId::new(),
            used_tokens: 80,
            window_tokens: 100,
            history_items_dropped: 0,
            estimated_next_tokens: None,
            threshold_tokens: None,
            reserve_tokens: None,
            diagnostics,
        };
        view.turn(
            &mut app,
            context(Some(harw_types::RequestDiagnostics {
                estimated_prompt_tokens: 17,
                omitted_fragments: 3,
                ..Default::default()
            })),
        );
        view.report_status(&mut app, false);
        assert!(
            app.session_ui
                .export_entries
                .iter()
                .any(|entry| matches!(entry,
                    ExportEntry::System(text) if text.contains("17 Tokens / 0 Byte")
                ))
        );
        app.session_ui.export_entries.clear();
        view.turn(&mut app, context(None));
        view.report_status(&mut app, true);
        assert!(
            app.session_ui
                .export_entries
                .iter()
                .any(|entry| matches!(entry,
                    ExportEntry::System(text) if text == "Last model round diagnostics unavailable."
                ))
        );
        assert!(
            !app.session_ui
                .export_entries
                .iter()
                .any(|entry| matches!(entry,
                    ExportEntry::System(text) if text.contains("17 Tokens")
                ))
        );
    }
}

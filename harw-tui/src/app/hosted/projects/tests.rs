use std::sync::atomic::{AtomicUsize, Ordering};

use harw_protocol::project_memory::{
    PartId, ProjectConfirmation, ProjectFolderDecision, ProjectId, ProjectMemoryChallenge,
    ProjectMemoryChoice, ProjectMemorySettings, ProjectMemoryState,
};
use harw_protocol::session_wire::{
    AttachAck, AttachParams, CreateParams, HelloAck, HelloParams, HistoryParams, InterruptParams,
    PageResult, RespondResult, RowOrigin, SessionRow, SessionRowPurpose, SetEffortParams,
    SetModeParams, SetModelParams, SubmitParams, SubmitResult,
};
use harw_protocol::{FrameEnvelope, FrameSource};
use ratatui::buffer::Buffer;

use super::panel::Panel;
use super::*;
use crate::hosted::HostedMutation;
use crate::overlay_view::OverlayView;
use crate::test_support::{TestError, TestResult, ctx};

const LABEL: &str = "Garden";
const AREA: Rect = Rect::new(0, 0, 100, 30);

/// Counts receipts: how many were written and how many are still open.
#[derive(Default)]
struct Journal {
    written: AtomicUsize,
    open: Arc<AtomicUsize>,
    /// Another receipt blocks every change.
    blocked: bool,
    /// The enrollment is gone.
    revoked: bool,
}

struct Receipt(Arc<AtomicUsize>);

impl HostedMutation for Receipt {
    fn settled(self: Box<Self>) -> Result<(), PortError> {
        self.0.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

impl HostedConnector for Journal {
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
        let revoked = self.revoked;
        Box::pin(async move {
            if revoked {
                Err(PortError::Revoked)
            } else {
                Ok(())
            }
        })
    }
    fn begin_mutation(
        &self,
        _: &str,
        _: &str,
        session: Option<&str>,
    ) -> Result<Box<dyn HostedMutation>, PortError> {
        if self.blocked || session.is_some() {
            return Err(PortError::Busy("another receipt is open".to_owned()));
        }
        self.written.fetch_add(1, Ordering::SeqCst);
        self.open.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Receipt(Arc::clone(&self.open))))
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

type Relinked = Result<ProjectMemoryChange, PortError>;

/// A host that gives one answer to every change and lists `rows`.
struct Host {
    calls: AtomicUsize,
    relinked: Relinked,
    created: Mutex<Option<ProjectCreateResult>>,
    rows: Mutex<Vec<SessionRow>>,
    /// Whose memory was asked for.
    asked: Mutex<Vec<Option<AssistantInstanceId>>>,
}

impl Host {
    fn new(relinked: Relinked) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            relinked,
            created: Mutex::new(None),
            rows: Mutex::new(Vec::new()),
            asked: Mutex::new(Vec::new()),
        })
    }

    fn ask(&self, target: ProjectMemoryTarget) {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(target.instance_id);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

macro_rules! refused {
    ($($name:ident: $params:ty => $out:ty),* $(,)?) => {
        $(fn $name(&self, _: $params) -> PortFuture<'_, $out> {
            Box::pin(async { Err(PortError::NotFound) })
        })*
    };
}

impl SessionPort for Host {
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn page(&self, _: PageParams) -> PortFuture<'_, PageResult> {
        let sessions = self
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Box::pin(async move {
            Ok(PageResult {
                sessions,
                next_cursor: None,
            })
        })
    }
    fn project_memory(&self, target: ProjectMemoryTarget) -> PortFuture<'_, ProjectMemoryView> {
        self.ask(target);
        Box::pin(async { Err(PortError::NotFound) })
    }
    fn project_memory_sources(
        &self,
        target: ProjectMemoryTarget,
    ) -> PortFuture<'_, ProjectMemorySourcesResult> {
        self.ask(target);
        Box::pin(async { Err(PortError::NotFound) })
    }
    fn project_create(&self, _: ProjectCreateParams) -> PortFuture<'_, ProjectCreateResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let created = self
            .created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Box::pin(async move { created.ok_or(PortError::NotFound) })
    }
    fn project_memory_relink(
        &self,
        _: ProjectMemoryRelinkParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = self.relinked.clone();
        Box::pin(async move { answer })
    }
    refused! {
        hello: HelloParams => HelloAck,
        create: CreateParams => SessionSummary,
        attach: AttachParams => (AttachAck, Box<dyn FrameSource>),
        detach: SessionId => (),
        history: HistoryParams => Vec<FrameEnvelope>,
        submit: SubmitParams => SubmitResult,
        interrupt: InterruptParams => (),
        resume: SessionId => (),
        close: SessionId => (),
        respond: ApprovalRespondParams => RespondResult,
        set_model: SetModelParams => (),
        set_mode: SetModeParams => (),
        set_effort: SetEffortParams => (),
    }
}

fn relink() -> TestResult<ProjectMemoryRelinkParams> {
    Ok(ProjectMemoryRelinkParams {
        project_key: "garden-key".to_owned(),
        project_id: ProjectId::parse(&"0a".repeat(16)).map_err(ctx("project ID"))?,
        expected_revision: 3,
        decision: ProjectFolderDecision::Moved,
        confirmation: None,
    })
}

fn isolated_view() -> TestResult<ProjectMemoryView> {
    Ok(ProjectMemoryView {
        project_key: "key-of-the-host".to_owned(),
        label: LABEL.to_owned(),
        instance_id: None,
        project_id: Some(ProjectId::parse(&"0a".repeat(16)).map_err(ctx("project ID"))?),
        part_id: Some(PartId::parse(&"0b".repeat(32)).map_err(ctx("part ID"))?),
        revision: 1,
        state: ProjectMemoryState::Isolated,
        settings: Some(ProjectMemorySettings {
            read_general: false,
            include_unknown_origin: false,
            read_projects: false,
            released: false,
        }),
        selected: Vec::new(),
        unknown_origin_entries: None,
    })
}

fn row(session: &SessionId, state: ProjectMemoryState) -> SessionRow {
    SessionRow {
        session_id: session.clone(),
        title: None,
        project_key: Some("garden-key".to_owned()),
        updated_at: jiff::Timestamp::UNIX_EPOCH,
        turns: None,
        state: HostedState::Idle,
        attached: 0,
        model: None,
        origin: RowOrigin::Hosted,
        purpose: SessionRowPurpose::Unknown,
        continuable: true,
        reason: None,
        holder: None,
        last_origin: None,
        first_message: None,
        memory: Some(ProjectMemoryBadge {
            state,
            project_id: None,
            part_id: None,
            settings: None,
            learned_in: None,
        }),
    }
}

/// A connected view that offers projects through `host`.
fn view(source: Arc<Journal>, host: Arc<Host>) -> (View, ChatApp) {
    let visit = Visit::new();
    let mut view = View::new("worker".into(), visit);
    let mut app = ChatApp::hosted(SessionId::new(), view.title());
    app.session_ui.export_entries.clear();
    app.language = UiLanguage::English;
    let port = ProjectPort::new(source);
    port.set(Some(host));
    view.projects.mount(&mut app, Some(port));
    (view, app)
}

/// Puts the dialog on a frame, so that later keys count.
fn draw(view: &View, app: &ChatApp) -> TestResult {
    let panel = view.projects.board.panel.as_ref();
    let panel = panel.ok_or(TestError::Missing("dialog"))?;
    panel.render(AREA, &mut Buffer::empty(AREA), app.theme);
    view.projects_drawn();
    Ok(())
}

fn press(code: KeyCode) -> TuiEvent {
    TuiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

/// Long after the last frame.
fn later() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// One key long after the dialog was drawn.
fn act(view: &mut View, app: &mut ChatApp, driver: &Driver, code: KeyCode) -> TestResult {
    draw(view, app)?;
    view.input_after = Some(Instant::now());
    let taken = view.projects_event(app, &press(code), Some(later()), driver);
    assert!(taken.is_some());
    Ok(())
}

/// Opens the form for a new project and sends it.
fn send_new(view: &mut View, app: &mut ChatApp, driver: &Driver) -> TestResult {
    view.project_command(app, "new Garden");
    assert!(view.projects.board.visible());
    // Both kinds of memory, then "Continue".
    for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter] {
        act(view, app, driver, code)?;
    }
    // "Back" is marked first.
    for code in [KeyCode::Down, KeyCode::Enter] {
        act(view, app, driver, code)?;
    }
    assert!(view.projects.board.change.is_some());
    Ok(())
}

/// Ticks until the change has ended.
async fn settle(view: &mut View, app: &mut ChatApp) -> TestResult {
    for _ in 0..200 {
        view.projects_tick(app);
        if view.projects.board.change.is_none() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err(TestError::Missing("end of the change"))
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

#[tokio::test]
async fn one_change_is_one_call_and_only_a_definite_answer_settles_it() -> TestResult {
    let transport = || PortError::Transport("connection lost".to_owned());
    // The answer of the host, whether it is uncertain, or the refusal.
    let cases: Vec<(Relinked, Result<bool, NotDone>)> = vec![
        (Ok(ProjectMemoryChange::Conflict { revision: 9 }), Ok(false)),
        (Ok(ProjectMemoryChange::Unavailable), Ok(false)),
        (Ok(ProjectMemoryChange::Unknown), Ok(true)),
        (Err(transport()), Ok(true)),
        (Err(PortError::Revoked), Ok(true)),
        (
            Err(PortError::Denied("no".to_owned())),
            Err(NotDone::Denied),
        ),
        (Err(PortError::NotFound), Err(NotDone::Missing)),
        (Err(PortError::Busy("no".to_owned())), Err(NotDone::Busy)),
        (
            Err(PortError::Protocol("no".to_owned())),
            Err(NotDone::Invalid),
        ),
    ];
    for (relinked, expected) in cases {
        let journal = Arc::new(Journal::default());
        let host = Host::new(relinked);
        let port = ProjectPort::new(journal.clone());
        port.set(Some(host.clone()));
        let answer = port.relink(relink()?).await;
        let uncertain = expected == Ok(true);
        match answer {
            Ok(answer) => {
                assert_eq!(expected, Ok(answer.receipt_open));
                assert_eq!(answer.value == ProjectMemoryChange::Unknown, uncertain);
            }
            Err(reason) => assert_eq!(expected, Err(reason)),
        }
        assert_eq!(host.calls(), 1);
        assert_eq!(journal.written.load(Ordering::SeqCst), 1);
        assert_eq!(journal.open.load(Ordering::SeqCst), usize::from(uncertain));
    }
    Ok(())
}

#[tokio::test]
async fn without_a_connection_or_a_free_journal_nothing_is_sent() -> TestResult {
    let host = Host::new(Ok(ProjectMemoryChange::Unavailable));
    let journal = Arc::new(Journal::default());
    let port = ProjectPort::new(journal.clone());
    assert!(!port.offered());
    let refused = port.relink(relink()?).await.err();
    assert_eq!(refused, Some(NotDone::NoConnection));
    let unread = port.view("garden-key".to_owned()).await.err();
    assert_eq!(unread, Some(ReadFault::NoConnection));
    port.set(Some(host.clone()));
    let mut invalid = relink()?;
    invalid.expected_revision = 0;
    let refused = port.relink(invalid).await.err();
    assert_eq!(refused, Some(NotDone::Invalid));
    assert_eq!(journal.written.load(Ordering::SeqCst), 0);

    for (journal, expected) in [
        (
            Journal {
                blocked: true,
                ..Journal::default()
            },
            NotDone::OpenReceipt,
        ),
        (
            Journal {
                revoked: true,
                ..Journal::default()
            },
            NotDone::Enrolment,
        ),
    ] {
        let port = ProjectPort::new(Arc::new(journal));
        port.set(Some(host.clone()));
        assert_eq!(port.relink(relink()?).await.err(), Some(expected));
    }
    assert_eq!(host.calls(), 0);
    Ok(())
}

#[tokio::test]
async fn a_port_asks_only_for_its_own_assistant() -> TestResult {
    let own = AssistantInstanceId::parse("garden").map_err(ctx("assistant"))?;
    let other = AssistantInstanceId::parse("other").map_err(ctx("assistant"))?;
    for assistant in [None, Some(own)] {
        let host = Host::new(Ok(ProjectMemoryChange::Unavailable));
        let journal = Arc::new(Journal::default());
        let port = match &assistant {
            Some(id) => ProjectPort::for_assistant(journal.clone(), host.clone(), id.clone()),
            None => {
                let port = ProjectPort::new(journal.clone());
                port.set(Some(host.clone()));
                port
            }
        };
        assert!(port.view("garden-key".to_owned()).await.is_err());
        assert!(port.sources("garden-key".to_owned()).await.is_err());
        let asked = host
            .asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(asked == [assistant.clone(), assistant.clone()]);

        let foreign = if assistant.is_some() {
            None
        } else {
            Some(other.clone())
        };
        let target = ProjectMemoryTarget {
            project_key: "garden-key".to_owned(),
            instance_id: foreign.clone(),
        };
        let create = ProjectCreateParams {
            request_id: "request-1".to_owned(),
            name: LABEL.to_owned(),
            memory: ProjectMemoryChoice::Isolated,
            read_general: false,
            read_projects: false,
            released: false,
            instance_id: foreign,
            confirmation: None,
        };
        assert_eq!(port.create(create).await.err(), Some(NotDone::Invalid));
        let update = ProjectMemoryUpdateParams {
            target: target.clone(),
            project_id: Some(relink()?.project_id),
            expected_revision: 3,
            read_general: Some(true),
            include_unknown_origin: None,
            read_projects: None,
            released: None,
            sources: None,
            confirmation: None,
        };
        assert_eq!(port.update(update).await.err(), Some(NotDone::Invalid));
        let delete = ProjectMemoryDeleteParams {
            target,
            project_id: relink()?.project_id,
            part_id: PartId::parse(&"0b".repeat(32)).map_err(ctx("part ID"))?,
            expected_revision: 3,
            name: LABEL.to_owned(),
            delete_chats: false,
            confirmation: None,
        };
        assert_eq!(port.delete(delete).await.err(), Some(NotDone::Invalid));
        assert_eq!(host.calls(), 0);
        assert_eq!(journal.written.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[test]
fn lines_are_read_exactly() {
    for (line, expected) in [
        ("", Some(Request::List)),
        ("  ", Some(Request::List)),
        ("new", Some(Request::New(""))),
        ("new  My garden ", Some(Request::New("My garden"))),
        ("memory", Some(Request::Memory)),
        ("memory now", None),
        ("delete", None),
    ] {
        assert_eq!(Request::parse(line), expected, "{line}");
    }
}

#[tokio::test]
async fn without_the_feature_nothing_is_offered_or_read() {
    let host = Host::new(Ok(ProjectMemoryChange::Unavailable));
    let (mut view, mut app) = view(Arc::default(), host);
    assert!(view.projects.offered());
    assert!(view.projects.help(UiLanguage::English).is_some());
    view.project_command(&mut app, "delete everything");
    assert!(!view.projects.board.visible());
    assert!(system(&app).concat().starts_with("Usage: /project"));

    view.project_command(&mut app, "new");
    assert!(view.projects.board.visible());
    view.projects.mount(&mut app, None);
    assert!(!view.projects.offered() && !view.projects.board.visible());
    assert!(app.session_ui.overlay.is_none());
    assert!(view.projects.help(UiLanguage::English).is_none());
    assert_eq!(view.projects.title(UiLanguage::English), "");
    view.projects_tick(&mut app);
    assert!(view.projects.chat.reading.is_none());
}

#[tokio::test]
async fn the_first_chat_opens_after_the_project_was_created() -> TestResult {
    let driver = Driver::start(Arc::new(Journal::default()), None);
    let journal = Arc::new(Journal::default());
    let host = Host::new(Err(PortError::NotFound));
    *host.created.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(ProjectCreateResult::Created {
            memory: Box::new(isolated_view()?),
            session_id: None,
        });
    let (mut view, mut app) = view(journal.clone(), host.clone());
    view.visit = driver.initial_visit.clone();
    send_new(&mut view, &mut app, &driver)?;
    settle(&mut view, &mut app).await?;
    assert!(view.projects.board.visible());
    assert_eq!(host.calls(), 1);
    assert_eq!(journal.open.load(Ordering::SeqCst), 0);
    // "Open the first chat" is the first option. It hands the key of the host
    // to the driver unchanged and leaves the session to it.
    draw(&view, &app)?;
    let panel = view.projects.board.panel.as_ref();
    let panel = panel.ok_or(TestError::Missing("dialog"))?;
    let step = panel.0.borrow_mut().input(&press(KeyCode::Enter), later());
    let Step::OpenChat { key, session, .. } = step else {
        return Err(TestError::Missing("first chat"));
    };
    assert!(matches!(
        first_chat(key, session),
        Action::ProjectChat(key, None) if key == "key-of-the-host"
    ));
    // Once the action is queued the dialog closes.
    act(&mut view, &mut app, &driver, KeyCode::Enter)?;
    assert!(!view.projects.board.visible() && app.session_ui.overlay.is_none());
    assert!(system(&app).is_empty());
    Ok(())
}

#[tokio::test]
async fn a_running_change_survives_the_dialog_and_the_worker_and_is_told_once() -> TestResult {
    let driver = Driver::start(Arc::new(Journal::default()), None);
    let host = Host::new(Err(PortError::NotFound));
    *host.created.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(ProjectCreateResult::Unknown);
    let (mut old, mut app) = view(Arc::default(), host.clone());
    send_new(&mut old, &mut app, &driver)?;
    // What an arriving approval does to the overlay.
    app.session_ui.overlay = None;
    assert!(!old.projects.board.visible());

    let mut next = View::new("other".into(), Visit::new());
    next.projects = std::mem::take(&mut old.projects).in_flight();
    assert!(!next.projects.offered() && next.projects.board.panel.is_none());
    next.project_command(&mut app, "");
    assert!(!next.projects.board.visible());
    settle(&mut next, &mut app).await?;
    next.projects_tick(&mut app);
    let told = system(&app);
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].contains("still running"));
    assert!(told[1].contains("may have taken effect") && !told[1].contains(LABEL));
    assert_eq!(host.calls(), 1);
    Ok(())
}

#[tokio::test]
async fn a_displaced_question_of_the_host_is_dropped_without_an_answer() -> TestResult {
    let driver = Driver::start(Arc::new(Journal::default()), None);
    let host = Host::new(Err(PortError::NotFound));
    *host.created.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(ProjectCreateResult::ConfirmationRequired {
            challenge: ProjectMemoryChallenge {
                confirmation: ProjectConfirmation::parse(&"0c".repeat(32))
                    .map_err(ctx("confirmation"))?,
                expires_at: jiff::Timestamp::now()
                    .checked_add(jiff::SignedDuration::from_secs(60))
                    .map_err(ctx("expiry"))?,
            },
        });
    let (mut view, mut app) = view(Arc::default(), host.clone());
    send_new(&mut view, &mut app, &driver)?;
    settle(&mut view, &mut app).await?;
    assert!(view.projects.board.visible());
    app.session_ui.overlay = None;
    view.projects_tick(&mut app);
    assert!(view.projects.board.panel.is_none() && view.projects.board.change.is_none());
    assert_eq!(host.calls(), 1);
    Ok(())
}

#[tokio::test]
async fn the_title_marks_the_selected_chat_only() -> TestResult {
    let host = Host::new(Err(PortError::NotFound));
    let session = SessionId::new();
    let mut rows = vec![row(&SessionId::new(), ProjectMemoryState::Locked)];
    rows.push(row(&session, ProjectMemoryState::Isolated));
    *host.rows.lock().unwrap_or_else(PoisonError::into_inner) = rows;
    let (mut view, mut app) = view(Arc::default(), host);
    view.target = Some(AttachmentRef::for_test(view.visit.clone(), session));
    for _ in 0..200 {
        if view.projects_tick(&mut app) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        view.projects.title(UiLanguage::English),
        " · Isolated memory · Read access unknown"
    );
    let known = view.projects.chat.memory.as_ref();
    let key = known.and_then(|memory| memory.key.as_deref());
    assert_eq!(key, Some("garden-key"));

    // Another chat never shows the mark of this one.
    view.target = Some(AttachmentRef::for_test(
        view.visit.clone(),
        SessionId::new(),
    ));
    view.projects_tick(&mut app);
    assert_eq!(view.projects.title(UiLanguage::English), "");
    Ok(())
}

#[test]
fn the_dialog_prints_nothing_about_the_project() {
    let panel = Panel(RefCell::new(ProjectDialog::new_project(
        UiLanguage::English,
        LABEL,
    )));
    assert_eq!(format!("{panel:?}"), "ProjectMemory");
}

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use harw_protocol::project_memory::{
    ProjectConfirmation, ProjectCreateParams, ProjectCreateResult, ProjectMemoryChallenge,
    ProjectMemoryChange, ProjectMemoryDeleteParams, ProjectMemoryRelinkParams,
    ProjectMemorySourcesResult, ProjectMemoryState, ProjectMemoryUpdateParams, ProjectMemoryView,
};
use harw_protocol::session_wire::ProjectsResult;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use tokio::sync::Notify;

use super::super::tests::test_chat_app;
use super::*;
use crate::export::ExportEntry;
use crate::frame_requester::frame_channel;
use crate::overlay_view::OverlayView;
use crate::project_memory_view::{Answer, LocalPlace, NotDone, ReadFault, SourceFuture};
use crate::test_support::{TestError, TestResult, ctx};

const AREA: Rect = Rect::new(0, 0, 100, 30);

/// Counts every change and answers the creations in the given order.
#[derive(Default)]
struct Shelf {
    changes: AtomicUsize,
    created: Mutex<VecDeque<ProjectCreateResult>>,
    command: Option<String>,
    /// A creation waits here until the test lets it end.
    gate: Option<Arc<Notify>>,
}

impl Shelf {
    fn new(created: impl IntoIterator<Item = ProjectCreateResult>) -> Self {
        Self {
            created: Mutex::new(created.into_iter().collect()),
            ..Self::default()
        }
    }

    fn changes(&self) -> usize {
        self.changes.load(Ordering::SeqCst)
    }

    fn refuse(&self) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.changes.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Err(NotDone::Busy)))
    }
}

impl ProjectSource for Shelf {
    fn local(&self) -> Option<LocalPlace> {
        Some(LocalPlace {
            current: Some("current-key".to_owned()),
            parent: Some("/home/someone/projects".to_owned()),
        })
    }
    fn start_command(&self, _: String) -> SourceFuture<'_, Option<String>> {
        Box::pin(std::future::ready(self.command.clone()))
    }
    fn projects(&self, _: Option<String>) -> SourceFuture<'_, Result<ProjectsResult, ReadFault>> {
        Box::pin(std::future::ready(Err(ReadFault::Failed)))
    }
    fn view(&self, _: String) -> SourceFuture<'_, Result<ProjectMemoryView, ReadFault>> {
        Box::pin(std::future::ready(Err(ReadFault::Missing)))
    }
    fn sources(
        &self,
        _: String,
    ) -> SourceFuture<'_, Result<ProjectMemorySourcesResult, ReadFault>> {
        Box::pin(std::future::ready(Err(ReadFault::Missing)))
    }
    fn create(
        &self,
        _: ProjectCreateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectCreateResult>, NotDone>> {
        self.changes.fetch_add(1, Ordering::SeqCst);
        let value = self
            .created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .ok_or(NotDone::Busy);
        Box::pin(async move {
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            value.map(|value| Answer {
                value,
                receipt_open: false,
            })
        })
    }
    fn update(
        &self,
        _: ProjectMemoryUpdateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.refuse()
    }
    fn relink(
        &self,
        _: ProjectMemoryRelinkParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.refuse()
    }
    fn delete(
        &self,
        _: ProjectMemoryDeleteParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.refuse()
    }
}

fn created() -> ProjectCreateResult {
    ProjectCreateResult::Created {
        memory: Box::new(ProjectMemoryView {
            project_key: "new-key".to_owned(),
            label: "Garden".to_owned(),
            instance_id: None,
            project_id: None,
            part_id: None,
            revision: 0,
            state: ProjectMemoryState::Ordinary,
            settings: None,
            selected: Vec::new(),
            unknown_origin_entries: None,
        }),
        session_id: None,
    }
}

fn question(milliseconds: i64) -> TestResult<ProjectCreateResult> {
    Ok(ProjectCreateResult::ConfirmationRequired {
        challenge: ProjectMemoryChallenge {
            confirmation: ProjectConfirmation::parse(&"0c".repeat(32))
                .map_err(ctx("confirmation"))?,
            expires_at: jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_millis(milliseconds))
                .map_err(ctx("expiry"))?,
        },
    })
}

fn chat(shelf: &Arc<Shelf>) -> TestResult<(LocalProjects, ChatApp)> {
    let mut app = test_chat_app()?;
    app.language = UiLanguage::English;
    app.session_ui.export_entries.clear();
    let source: Arc<dyn ProjectSource> = shelf.clone();
    Ok((LocalProjects::new(Some(source)), app))
}

/// One key long after the dialog was drawn.
fn act(projects: &mut LocalProjects, app: &mut ChatApp, code: KeyCode) -> TestResult {
    draw(projects, app)?;
    let at = Instant::now() + Duration::from_secs(5);
    let taken = projects.event(app, &press(code), Some(at));
    assert!(taken.is_some());
    Ok(())
}

fn draw(projects: &LocalProjects, app: &ChatApp) -> TestResult {
    let panel = projects.board.panel.as_ref();
    let panel = panel.ok_or(TestError::Missing("dialog"))?;
    panel.render(AREA, &mut Buffer::empty(AREA), app.theme);
    projects.did_draw();
    Ok(())
}

fn press(code: KeyCode) -> TuiEvent {
    TuiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

/// Opens the form, goes to the preview and marks "Send".
fn preview(projects: &mut LocalProjects, app: &mut ChatApp) -> TestResult {
    assert!(projects.command(app, "/project new Garden"));
    assert!(projects.is_open());
    for code in [KeyCode::Down, KeyCode::Down, KeyCode::Enter, KeyCode::Down] {
        act(projects, app, code)?;
    }
    Ok(())
}

/// Polls until the running change has ended.
async fn settle(projects: &mut LocalProjects, app: &mut ChatApp) -> TestResult {
    for _ in 0..200 {
        projects.poll(app);
        if projects.board.change.is_none() {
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
async fn only_the_exact_command_is_taken() -> TestResult {
    let shelf = Arc::new(Shelf::default());
    let (mut projects, mut app) = chat(&shelf)?;
    for line in [
        "/projects",
        "/project\nnew",
        "project",
        "/new",
        "say /project",
    ] {
        assert!(!projects.command(&mut app, line), "{line}");
    }
    assert!(system(&app).is_empty() && !projects.is_open());
    assert!(projects.command(&mut app, "/project delete everything"));
    assert!(!projects.is_open());
    assert!(system(&app).concat().starts_with("Usage: /project"));
    assert!(projects.command(&mut app, " /project "));
    assert!(projects.is_open());

    // Without projects there is one answer and no dialog.
    let mut without = LocalProjects::new(None);
    projects.step_aside(&mut app);
    app.session_ui.export_entries.clear();
    assert!(!without.command(&mut app, "/projects"));
    assert!(without.command(&mut app, "/project new Garden"));
    assert!(!without.is_open());
    assert_eq!(system(&app), ["Not available. Nothing was changed."]);
    Ok(())
}

#[tokio::test]
async fn a_replayed_key_never_answers_and_one_change_is_one_call() -> TestResult {
    let shelf = Arc::new(Shelf::new([ProjectCreateResult::Unknown]));
    let (mut projects, mut app) = chat(&shelf)?;
    preview(&mut projects, &mut app)?;
    draw(&projects, &app)?;
    let enter = press(KeyCode::Enter);
    assert_eq!(projects.event(&mut app, &enter, None), Some(false));
    assert!(projects.board.change.is_none());

    act(&mut projects, &mut app, KeyCode::Enter)?;
    assert!(projects.board.change.is_some());
    act(&mut projects, &mut app, KeyCode::Down)?;
    settle(&mut projects, &mut app).await?;
    // The uncertain end is shown in the dialog and offers only to read.
    act(&mut projects, &mut app, KeyCode::Enter)?;
    projects.poll(&mut app);
    assert!(projects.board.change.is_none());
    assert_eq!(shelf.changes(), 1);
    assert!(system(&app).is_empty());
    Ok(())
}

#[tokio::test]
async fn a_change_that_runs_on_is_reported_exactly_once() -> TestResult {
    let gate = Arc::new(Notify::new());
    let shelf = Arc::new(Shelf {
        gate: Some(gate.clone()),
        ..Shelf::new([ProjectCreateResult::Unknown])
    });
    let (mut projects, mut app) = chat(&shelf)?;
    preview(&mut projects, &mut app)?;
    act(&mut projects, &mut app, KeyCode::Enter)?;
    projects.step_aside(&mut app);
    assert!(!projects.is_open() && app.session_ui.overlay.is_none());
    assert!(projects.command(&mut app, "/project"));
    assert!(!projects.is_open());
    gate.notify_one();
    settle(&mut projects, &mut app).await?;
    projects.poll(&mut app);
    let told = system(&app);
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].contains("still running"));
    assert!(told[1].contains("not certain") && !told[1].contains("Garden"));
    assert_eq!(shelf.changes(), 1);
    Ok(())
}

#[tokio::test]
async fn the_first_chat_is_a_command_and_the_running_chat_stays() -> TestResult {
    let shown = "harw --home '/home/someone/.harw' --profile 'default' -C '/tmp/a b'";
    for (command, expected) in [
        (Some(shown.to_owned()), Some(shown)),
        (Some("harw -C '/tmp/a\u{1b}[31m'".to_owned()), None),
        (None, None),
    ] {
        let shelf = Arc::new(Shelf {
            command,
            ..Shelf::new([created()])
        });
        let (mut projects, mut app) = chat(&shelf)?;
        let session = app.session_id().clone();
        preview(&mut projects, &mut app)?;
        act(&mut projects, &mut app, KeyCode::Enter)?;
        settle(&mut projects, &mut app).await?;
        act(&mut projects, &mut app, KeyCode::Enter)?;
        assert!(!projects.is_open());
        for _ in 0..200 {
            if projects.poll(&mut app) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let told = system(&app);
        match expected {
            Some(command) => {
                assert_eq!(told.len(), 2, "{told:?}");
                assert_eq!(told[1], command);
            }
            None => {
                assert_eq!(told.len(), 1, "{told:?}");
                assert!(told[0].contains("could not be determined"));
            }
        }
        assert_eq!(app.session_id(), &session);
        assert_eq!(shelf.changes(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn an_expired_question_wakes_the_loop_and_sends_nothing() -> TestResult {
    let shelf = Arc::new(Shelf::new([question(400)?]));
    let (mut projects, mut app) = chat(&shelf)?;
    let (waker, mut frames) = frame_channel();
    projects.set_waker(waker);
    preview(&mut projects, &mut app)?;
    act(&mut projects, &mut app, KeyCode::Enter)?;
    settle(&mut projects, &mut app).await?;
    while frames.try_recv().is_ok() {}
    while projects.closing.is_some() {
        tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .map_err(ctx("wake-up"))?;
        projects.poll(&mut app);
    }
    let panel = projects.board.panel.as_ref();
    let panel = panel.ok_or(TestError::Missing("dialog"))?;
    assert!(panel.0.borrow().expires_at().is_none());
    // "Back" is marked again, so Enter sends nothing.
    act(&mut projects, &mut app, KeyCode::Enter)?;
    assert!(projects.board.change.is_none());
    assert_eq!(shelf.changes(), 1);
    Ok(())
}

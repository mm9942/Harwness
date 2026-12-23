use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::sync::Mutex;
use std::time::Duration;

use harw_protocol::project_memory::{PartId, ProjectId, ProjectMemoryName};
use harw_protocol::session_wire::{ProjectSummary, ShareInfo, ShareMode};
use harw_types::PermissionTier;

use super::*;
use crate::overlay_view::buffer_text;
use crate::test_support::{TestError, TestResult, ctx};

const KEY: &str = "garden-key";
const LABEL: &str = "Garden";

/// Answers in the given order and records every change.
#[derive(Default)]
struct Script {
    pages: Mutex<VecDeque<ProjectsResult>>,
    views: Mutex<VecDeque<ProjectMemoryView>>,
    sources: Vec<ProjectMemorySource>,
    created: Mutex<VecDeque<ProjectCreateResult>>,
    changed: Mutex<VecDeque<ProjectMemoryChange>>,
    sent: Mutex<Vec<Change>>,
}

fn next<T>(queue: &Mutex<VecDeque<T>>) -> Option<T> {
    queue.lock().ok()?.pop_front()
}

impl Script {
    fn record(&self, change: Change) {
        if let Ok(mut sent) = self.sent.lock() {
            sent.push(change);
        }
    }

    fn sent(&self) -> Vec<Change> {
        self.sent
            .lock()
            .map(|sent| sent.clone())
            .unwrap_or_default()
    }

    fn change(
        &self,
        change: Change,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.record(change);
        let value = next(&self.changed).ok_or(NotDone::NoConnection);
        Box::pin(async move {
            value.map(|value| Answer {
                receipt_open: value == ProjectMemoryChange::Unknown,
                value,
            })
        })
    }
}

impl ProjectSource for Script {
    fn projects(&self, _: Option<String>) -> SourceFuture<'_, Result<ProjectsResult, ReadFault>> {
        let page = next(&self.pages).ok_or(ReadFault::Failed);
        Box::pin(async move { page })
    }
    fn view(&self, _: String) -> SourceFuture<'_, Result<ProjectMemoryView, ReadFault>> {
        let view = next(&self.views).ok_or(ReadFault::Missing);
        Box::pin(async move { view })
    }
    fn sources(
        &self,
        _: String,
    ) -> SourceFuture<'_, Result<ProjectMemorySourcesResult, ReadFault>> {
        let sources = self.sources.clone();
        Box::pin(async move { Ok(ProjectMemorySourcesResult { sources }) })
    }
    fn create(
        &self,
        params: ProjectCreateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectCreateResult>, NotDone>> {
        self.record(Change::Create(params));
        let value = next(&self.created).ok_or(NotDone::NoConnection);
        Box::pin(async move {
            value.map(|value| Answer {
                receipt_open: value == ProjectCreateResult::Unknown,
                value,
            })
        })
    }
    fn update(
        &self,
        params: ProjectMemoryUpdateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.change(Change::Update(params))
    }
    fn relink(
        &self,
        params: ProjectMemoryRelinkParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.change(Change::Relink(params))
    }
    fn delete(
        &self,
        params: ProjectMemoryDeleteParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        self.change(Change::Delete(params))
    }
}

fn project_id(digits: &str) -> TestResult<ProjectId> {
    ProjectId::parse(&digits.repeat(16)).map_err(ctx("project ID"))
}

fn epoch(value: u64) -> TestResult<NonZeroU64> {
    NonZeroU64::new(value).ok_or(TestError::Missing("release epoch"))
}

fn selection(digits: &str, value: u64) -> TestResult<ProjectSourceSelection> {
    Ok(ProjectSourceSelection {
        project_id: project_id(digits)?,
        release_epoch: epoch(value)?,
    })
}

fn source(digits: &str, label: &str, value: u64) -> TestResult<ProjectMemorySource> {
    Ok(ProjectMemorySource {
        project_id: project_id(digits)?,
        label: label.to_owned(),
        release_epoch: epoch(value)?,
    })
}

fn ordinary() -> ProjectMemoryView {
    ProjectMemoryView {
        project_key: KEY.to_owned(),
        label: LABEL.to_owned(),
        instance_id: None,
        project_id: None,
        part_id: None,
        revision: 0,
        state: ProjectMemoryState::Ordinary,
        settings: None,
        selected: Vec::new(),
        unknown_origin_entries: None,
    }
}

fn isolated(read_general: bool, include_unknown_origin: bool) -> TestResult<ProjectMemoryView> {
    Ok(ProjectMemoryView {
        project_id: Some(project_id("0a")?),
        part_id: Some(PartId::parse(&"0b".repeat(32)).map_err(ctx("part ID"))?),
        revision: 3,
        state: ProjectMemoryState::Isolated,
        settings: Some(ProjectMemorySettings {
            read_general,
            include_unknown_origin,
            read_projects: false,
            released: false,
        }),
        ..ordinary()
    })
}

fn challenge(seconds: i64) -> TestResult<ProjectMemoryChallenge> {
    Ok(ProjectMemoryChallenge {
        confirmation: ProjectConfirmation::parse(&"0c".repeat(32)).map_err(ctx("confirmation"))?,
        expires_at: jiff::Timestamp::now()
            .checked_add(jiff::SignedDuration::from_secs(seconds))
            .map_err(ctx("expiry"))?,
    })
}

fn press(code: KeyCode) -> TuiEvent {
    TuiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn draw_in(dialog: &ProjectDialog, area: Rect) -> String {
    let mut buffer = Buffer::empty(area);
    dialog.render(area, &mut buffer, Theme::Dark);
    dialog.did_draw(true);
    buffer_text(&buffer)
}

fn draw(dialog: &ProjectDialog) -> String {
    draw_in(dialog, Rect::new(0, 0, 120, 40))
}

/// One event long after the step was drawn.
fn act(dialog: &mut ProjectDialog, event: &TuiEvent) -> Step {
    draw(dialog);
    dialog.input(event, Instant::now() + Duration::from_secs(60))
}

fn type_text(dialog: &mut ProjectDialog, text: &str) {
    for letter in text.chars() {
        act(dialog, &press(KeyCode::Char(letter)));
    }
}

/// Marks the option and presses Enter, as a user does.
fn pick(dialog: &mut ProjectDialog, wanted: Pick) -> TestResult<Step> {
    let index = dialog
        .picks
        .iter()
        .position(|pick| *pick == wanted)
        .ok_or_else(|| TestError::Unexpected(format!("{wanted:?} is not offered")))?;
    for _ in 0..dialog.picks.len() {
        act(dialog, &press(KeyCode::Up));
    }
    for _ in 0..index {
        act(dialog, &press(KeyCode::Down));
    }
    Ok(act(dialog, &press(KeyCode::Enter)))
}

fn to_send(step: Step) -> TestResult<Change> {
    match step {
        Step::Send(change) => Ok(change),
        _ => Err(TestError::Missing("change to send")),
    }
}

/// Answers a read or a change the way the owner of the dialog does.
async fn run(dialog: &mut ProjectDialog, source: &Arc<Script>, step: Step) {
    match step {
        Step::Read(wanted) => {
            let loaded = read(source.clone(), wanted).await;
            dialog.loaded(loaded);
        }
        Step::Send(change) => {
            let end = send(source.clone(), change).await;
            dialog.sent(end);
        }
        _ => {}
    }
}

/// The dialog with `view` on the screen.
async fn opened(source: &Arc<Script>, view: ProjectMemoryView) -> TestResult<ProjectDialog> {
    source
        .views
        .lock()
        .map_err(|_| TestError::Missing("script"))?
        .push_back(view);
    let (mut dialog, wanted) = ProjectDialog::project(UiLanguage::English, KEY.to_owned());
    run(&mut dialog, source, Step::Read(wanted)).await;
    assert!(matches!(dialog.stage, Stage::Detail));
    Ok(dialog)
}

fn script(changed: Vec<ProjectMemoryChange>, sources: Vec<ProjectMemorySource>) -> Arc<Script> {
    Arc::new(Script {
        changed: Mutex::new(changed.into()),
        sources,
        ..Script::default()
    })
}

fn update(change: &Change) -> TestResult<&ProjectMemoryUpdateParams> {
    match change {
        Change::Update(params) => Ok(params),
        _ => Err(TestError::Missing("settings change")),
    }
}

#[tokio::test]
async fn an_unknown_outcome_offers_only_to_read_and_never_sends_again() -> TestResult {
    let source = Arc::new(Script {
        created: Mutex::new([ProjectCreateResult::Unknown].into()),
        ..Script::default()
    });
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, LABEL);
    pick(&mut dialog, Pick::Continue)?;
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    let screen = draw(&dialog);
    assert!(screen.contains("may have taken effect") && screen.contains("/receipts"));
    assert_eq!(dialog.picks, [Pick::Again, Pick::Close]);
    assert!(dialog.change.is_none());
    assert!(matches!(
        pick(&mut dialog, Pick::Again)?,
        Step::Read(Read::List { cursor: None })
    ));
    assert_eq!(source.sent().len(), 1);

    // Work that ends without an answer is as uncertain.
    let mut lost = ProjectDialog::new_project(UiLanguage::English, LABEL);
    pick(&mut lost, Pick::Continue)?;
    to_send(pick(&mut lost, Pick::Send)?)?;
    lost.lost();
    assert_eq!(lost.picks, [Pick::Again, Pick::Close]);
    Ok(())
}

#[tokio::test]
async fn the_confirmation_is_sent_only_after_a_second_choice() -> TestResult {
    let question = challenge(60)?;
    let source = Arc::new(Script {
        created: Mutex::new(
            [
                ProjectCreateResult::ConfirmationRequired {
                    challenge: question.clone(),
                },
                ProjectCreateResult::Created {
                    memory: Box::new(ProjectMemoryView {
                        project_key: "key-of-the-host".to_owned(),
                        ..isolated(true, false)?
                    }),
                    session_id: None,
                },
            ]
            .into(),
        ),
        ..Script::default()
    });
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, LABEL);
    pick(&mut dialog, Pick::Memory(ProjectMemoryChoice::Isolated))?;
    pick(&mut dialog, Pick::ReadGeneral)?;
    pick(&mut dialog, Pick::Continue)?;
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;

    // The same effect again, with "Back" first. Characters choose nothing.
    assert!(matches!(dialog.stage, Stage::Confirm(_)));
    assert_eq!(dialog.picks, [Pick::Back, Pick::Send]);
    let screen = draw(&dialog);
    assert!(
        screen.contains("May read the general memory: on"),
        "{screen}"
    );
    assert!(matches!(
        act(&mut dialog, &press(KeyCode::Char('2'))),
        Step::Ignored
    ));
    assert_eq!(source.sent().len(), 1);

    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    let sent = source.sent();
    let [Change::Create(first), Change::Create(second)] = sent.as_slice() else {
        return Err(TestError::Missing("two requests"));
    };
    assert!(first.confirmation.is_none());
    assert!(second.confirmation.as_ref() == Some(&question.confirmation));
    assert!(sent[1].clone().with_confirmation(None) == sent[0]);

    let Step::OpenChat { key, session, .. } = pick(&mut dialog, Pick::OpenChat)? else {
        return Err(TestError::Missing("first chat"));
    };
    assert_eq!((key.as_str(), session), ("key-of-the-host", None));
    Ok(())
}

#[tokio::test]
async fn an_expired_or_repeated_question_sends_nothing_by_itself() -> TestResult {
    let ask = |seconds| {
        Ok::<_, TestError>(ProjectMemoryChange::ConfirmationRequired {
            challenge: challenge(seconds)?,
        })
    };
    let source = script(vec![ask(60)?, ask(60)?], Vec::new());
    let mut dialog = opened(&source, isolated(false, false)?).await?;
    pick(&mut dialog, Pick::Settings)?;
    pick(&mut dialog, Pick::ReadGeneral)?;
    pick(&mut dialog, Pick::Continue)?;
    for sent in 1..=2 {
        let step = pick(&mut dialog, Pick::Send)?;
        run(&mut dialog, &source, step).await;
        assert!(matches!(dialog.stage, Stage::Confirm(_)));
        assert_eq!(source.sent().len(), sent);
    }

    // The time ends between two looks at the clock.
    if let Stage::Confirm(challenge) = &mut dialog.stage {
        challenge.expires_at = jiff::Timestamp::now();
    }
    assert!(matches!(pick(&mut dialog, Pick::Send)?, Step::Redraw));
    assert!(matches!(dialog.stage, Stage::Preview));
    assert!(draw(&dialog).contains("The time to confirm is over"));
    assert_eq!(source.sent().len(), 2);

    dialog.enter(Stage::Confirm(challenge(-1)?));
    assert!(dialog.tick(jiff::Timestamp::now()));
    assert!(matches!(dialog.stage, Stage::Preview));
    // Sent again only by a new choice, and without the old confirmation.
    let again = to_send(pick(&mut dialog, Pick::Send)?)?;
    assert!(update(&again)?.confirmation.is_none());
    Ok(())
}

#[test]
fn only_an_isolated_new_project_has_switches_and_all_are_off() -> TestResult {
    let switches = [Pick::ReadGeneral, Pick::ReadProjects, Pick::Released];
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, "");
    type_text(&mut dialog, "Plan 9");
    assert_eq!(
        dialog.picks[..2],
        [
            Pick::Memory(ProjectMemoryChoice::Normal),
            Pick::Memory(ProjectMemoryChoice::Isolated)
        ]
    );
    let screen = draw(&dialog);
    assert!(screen.contains("❯ 1. (x) Normal memory"), "{screen}");
    assert!(screen.contains("Personal assistants cannot"));
    assert!(switches.iter().all(|pick| !dialog.picks.contains(pick)));

    pick(&mut dialog, Pick::Memory(ProjectMemoryChoice::Isolated))?;
    assert!(switches.iter().all(|pick| dialog.picks.contains(pick)));
    let draft = &dialog.create;
    assert!(!draft.read_general && !draft.read_projects && !draft.released);
    assert!(draw(&dialog).contains("restart all Harwness services"));
    for switch in switches {
        pick(&mut dialog, switch)?;
    }
    // Back to the normal memory clears them.
    pick(&mut dialog, Pick::Memory(ProjectMemoryChoice::Normal))?;
    pick(&mut dialog, Pick::Continue)?;
    let Change::Create(params) = to_send(pick(&mut dialog, Pick::Send)?)? else {
        return Err(TestError::Missing("new project"));
    };
    assert_eq!(params.name, "Plan 9");
    assert!(params.memory == ProjectMemoryChoice::Normal && params.instance_id.is_none());
    assert!(!params.read_general && !params.read_projects && !params.released);
    Ok(())
}

#[test]
fn a_name_takes_clean_pasted_text_and_is_checked_before_the_preview() -> TestResult {
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, "");
    pick(&mut dialog, Pick::Continue)?;
    assert!(matches!(dialog.stage, Stage::Create));
    assert!(draw(&dialog).contains("valid name"));
    act(&mut dialog, &TuiEvent::Paste("Gar\u{1b}den\r\n".to_owned()));
    assert_eq!(dialog.create.name, "Garden");
    act(&mut dialog, &TuiEvent::Paste("x".repeat(1_000)));
    assert_eq!(dialog.create.name.len(), MAX_NAME_BYTES);
    Ok(())
}

#[tokio::test]
async fn only_changed_settings_are_sent() -> TestResult {
    let source = script(Vec::new(), Vec::new());
    let mut dialog = opened(&source, isolated(true, true)?).await?;
    pick(&mut dialog, Pick::Settings)?;
    // The number of older entries is unknown, which is not zero.
    let screen = draw(&dialog);
    assert!(screen.contains("unknown origin (not counted)"), "{screen}");
    pick(&mut dialog, Pick::Continue)?;
    assert!(matches!(dialog.stage, Stage::Settings));
    assert!(draw(&dialog).contains("nothing to change"));

    // Without the general memory the older entries go as well.
    pick(&mut dialog, Pick::ReadGeneral)?;
    assert!(!dialog.picks.contains(&Pick::UnknownOrigin));
    pick(&mut dialog, Pick::Continue)?;
    let screen = draw(&dialog);
    assert!(
        screen.contains("May read the general memory: on → off"),
        "{screen}"
    );
    let change = to_send(pick(&mut dialog, Pick::Send)?)?;
    let params = update(&change)?;
    assert_eq!(params.read_general, Some(false));
    assert_eq!(params.include_unknown_origin, Some(false));
    assert!(params.read_projects.is_none() && params.released.is_none());
    assert!(params.sources.is_none() && params.expected_revision == 3);

    let counted = ProjectMemoryView {
        unknown_origin_entries: Some(7),
        ..isolated(true, false)?
    };
    let mut dialog = opened(&source, counted).await?;
    pick(&mut dialog, Pick::Settings)?;
    assert!(draw(&dialog).contains("unknown origin (7)"));
    Ok(())
}

#[tokio::test]
async fn an_old_selection_stays_until_it_is_removed_or_chosen_again() -> TestResult {
    let offered = vec![source("1a", "Kitchen", 2)?, source("1b", "Attic", 5)?];
    let source = script(Vec::new(), offered);
    let view = ProjectMemoryView {
        selected: vec![selection("1a", 1)?, selection("1c", 1)?],
        ..isolated(false, false)?
    };
    let mut dialog = opened(&source, view.clone()).await?;
    pick(&mut dialog, Pick::Settings)?;
    let screen = draw(&dialog);
    assert!(screen.contains("no longer available"), "{screen}");
    assert!(!screen.contains("1c1c"));
    // Old Kitchen, the unknown project, Kitchen, Attic.
    pick(&mut dialog, Pick::Source(3))?;
    pick(&mut dialog, Pick::Continue)?;
    let change = to_send(pick(&mut dialog, Pick::Send)?)?;
    let sources = update(&change)?.sources.clone().unwrap_or_default();
    assert!(
        sources
            == [
                selection("1a", 1)?,
                selection("1c", 1)?,
                selection("1b", 5)?
            ]
    );

    // The same project again takes its current release; the other goes.
    let mut dialog = opened(&source, view).await?;
    pick(&mut dialog, Pick::Settings)?;
    pick(&mut dialog, Pick::Source(2))?;
    pick(&mut dialog, Pick::Source(1))?;
    pick(&mut dialog, Pick::Continue)?;
    let screen = draw(&dialog);
    assert!(screen.contains("current release: Kitchen"), "{screen}");
    let change = to_send(pick(&mut dialog, Pick::Send)?)?;
    assert!(update(&change)?.sources == Some(vec![selection("1a", 2)?]));
    Ok(())
}

#[tokio::test]
async fn an_ordinary_project_only_selects_at_most_sixteen_sources() -> TestResult {
    let mut offered = Vec::new();
    for index in 0..=MAX_SELECTED_SOURCES {
        offered.push(source(&format!("{:02x}", index + 32), "Source", 1)?);
    }
    let source = script(Vec::new(), offered);
    let mut dialog = opened(&source, ordinary()).await?;
    assert_eq!(dialog.picks, [Pick::Back, Pick::Settings]);
    assert!(draw(&dialog).contains("cannot be given an isolated memory"));
    pick(&mut dialog, Pick::Settings)?;
    for switch in [Pick::ReadGeneral, Pick::ReadProjects, Pick::Released] {
        assert!(!dialog.picks.contains(&switch));
    }
    for index in 0..=MAX_SELECTED_SOURCES {
        pick(&mut dialog, Pick::Source(index))?;
    }
    assert_eq!(dialog.note, Some(Note::SourceLimit));
    pick(&mut dialog, Pick::Continue)?;
    let change = to_send(pick(&mut dialog, Pick::Send)?)?;
    let params = update(&change)?;
    assert!(params.project_id.is_none() && params.expected_revision == 0);
    assert!(params.read_general.is_none() && params.released.is_none());
    let chosen = params.sources.as_ref().map(Vec::len);
    assert_eq!(chosen, Some(MAX_SELECTED_SOURCES));
    Ok(())
}

#[tokio::test]
async fn a_deletion_needs_the_exact_name_typed_by_hand() -> TestResult {
    let source = script(Vec::new(), Vec::new());
    let mut dialog = opened(&source, isolated(false, false)?).await?;
    pick(&mut dialog, Pick::Delete)?;
    act(&mut dialog, &TuiEvent::Paste(LABEL.to_owned()));
    assert!(dialog.typed.is_empty());
    type_text(&mut dialog, "garden");
    assert_eq!(dialog.picks, [Pick::Back, Pick::DeleteChats]);
    for _ in 0..6 {
        act(&mut dialog, &press(KeyCode::Backspace));
    }
    type_text(&mut dialog, LABEL);
    assert_eq!(
        dialog.picks,
        [Pick::Back, Pick::DeleteChats, Pick::Continue]
    );
    pick(&mut dialog, Pick::Continue)?;
    let screen = draw(&dialog);
    assert!(screen.contains("Backups") && screen.contains("chats of the project stay"));
    let Change::Delete(params) = to_send(pick(&mut dialog, Pick::Send)?)? else {
        return Err(TestError::Missing("deletion"));
    };
    assert!(params.name == LABEL && !params.delete_chats && params.expected_revision == 3);
    Ok(())
}

#[tokio::test]
async fn a_locked_folder_offers_only_the_three_decisions() -> TestResult {
    let source = script(vec![ProjectMemoryChange::Unavailable], Vec::new());
    let locked = ProjectMemoryView {
        state: ProjectMemoryState::Locked,
        settings: None,
        part_id: None,
        ..isolated(false, false)?
    };
    let mut dialog = opened(&source, locked).await?;
    assert_eq!(dialog.picks, [Pick::Back, Pick::Relink]);
    pick(&mut dialog, Pick::Relink)?;
    assert_eq!(dialog.picks.len(), 4);
    pick(&mut dialog, Pick::Decide(ProjectFolderDecision::PartOf))?;
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    assert!(draw(&dialog).contains("Nothing was changed"));
    assert_eq!(dialog.picks, [Pick::Again, Pick::Close]);

    for state in [
        ProjectMemoryState::Deleting,
        ProjectMemoryState::Deleted,
        ProjectMemoryState::Unavailable,
        ProjectMemoryState::Unknown,
    ] {
        let view = ProjectMemoryView {
            state,
            ..isolated(false, false)?
        };
        let dialog = opened(&source, view).await?;
        assert_eq!(dialog.picks, [Pick::Back, Pick::Again]);
    }
    Ok(())
}

#[tokio::test]
async fn a_conflict_drops_the_draft_and_reads_again() -> TestResult {
    let conflict = ProjectMemoryChange::Conflict { revision: 9 };
    let source = script(vec![conflict], Vec::new());
    let mut dialog = opened(&source, isolated(false, false)?).await?;
    pick(&mut dialog, Pick::Settings)?;
    pick(&mut dialog, Pick::Released)?;
    pick(&mut dialog, Pick::Continue)?;
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    assert!(draw(&dialog).contains("changed elsewhere"));
    assert!(dialog.settings.is_none() && dialog.detail.is_none());
    let Step::Read(Read::Project { key }) = pick(&mut dialog, Pick::Again)? else {
        return Err(TestError::Missing("new read"));
    };
    assert_eq!(key, KEY);
    Ok(())
}

#[tokio::test]
async fn a_refusal_names_the_reason_and_the_existing_project() -> TestResult {
    let source = Arc::new(Script {
        created: Mutex::new(
            [ProjectCreateResult::Refused {
                reason: ProjectCreateRefusal::KnownProject,
                existing: Some(ProjectMemoryName {
                    project_key: "other".to_owned(),
                    label: "Shed".to_owned(),
                }),
            }]
            .into(),
        ),
        ..Script::default()
    });
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, LABEL);
    pick(&mut dialog, Pick::Continue)?;
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    let screen = draw(&dialog);
    assert!(screen.contains("already knows this folder") && screen.contains("Shed"));
    pick(&mut dialog, Pick::Form)?;
    assert!(matches!(dialog.stage, Stage::Create));
    assert_eq!(dialog.create.name, LABEL);
    Ok(())
}

#[tokio::test]
async fn the_list_never_calls_a_missing_statement_normal() -> TestResult {
    let row = |key: &str, state: Option<ProjectMemoryState>| ProjectSummary {
        project_key: key.to_owned(),
        label: format!("Label {key}"),
        path_hint: None,
        session_count: 1,
        last_activity: jiff::Timestamp::UNIX_EPOCH,
        active_count: 0,
        memory: state.map(|state| ProjectMemoryBadge {
            state,
            project_id: None,
            part_id: None,
            settings: None,
            learned_in: None,
        }),
    };
    let page = |rows, next: Option<&str>| ProjectsResult {
        projects: rows,
        next_cursor: next.map(str::to_owned),
        share: ShareInfo {
            mode: ShareMode::Continue,
            tier: PermissionTier::Operator,
        },
    };
    let source = Arc::new(Script {
        pages: Mutex::new(
            [
                page(
                    vec![
                        row(NO_PROJECT_KEY, None),
                        row("one", None),
                        row("two", Some(ProjectMemoryState::Ordinary)),
                    ],
                    Some("next"),
                ),
                page(
                    vec![
                        row("two", Some(ProjectMemoryState::Ordinary)),
                        row("three", Some(ProjectMemoryState::Isolated)),
                    ],
                    Some("next"),
                ),
            ]
            .into(),
        ),
        ..Script::default()
    });
    let (mut dialog, wanted) = ProjectDialog::list(UiLanguage::English);
    run(&mut dialog, &source, Step::Read(wanted)).await;
    let screen = draw(&dialog);
    assert!(screen.contains("1. New project"), "{screen}");
    assert!(screen.contains("Label one · Memory not stated by the server"));
    assert!(screen.contains("Label two · Normal memory"));
    let step = pick(&mut dialog, Pick::More)?;
    run(&mut dialog, &source, step).await;
    // The repeated row and the cursor that does not move are dropped.
    assert_eq!(
        dialog.picks,
        [
            Pick::New,
            Pick::Project(0),
            Pick::Project(1),
            Pick::Project(2)
        ]
    );
    assert!(draw(&dialog).contains("Label three · Isolated memory"));
    Ok(())
}

#[test]
fn keys_count_only_after_the_step_could_be_read() -> TestResult {
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, LABEL);
    let late = Instant::now() + Duration::from_secs(60);
    // Not drawn yet, then drawn only a moment ago.
    for _ in 0..2 {
        assert!(matches!(
            dialog.input(&press(KeyCode::Char('x')), late),
            Step::Ignored
        ));
        dialog.resized();
        draw(&dialog);
        let now = dialog.shown.get().ok_or(TestError::Missing("shown"))?;
        assert!(matches!(
            dialog.input(&press(KeyCode::Enter), now),
            Step::Ignored
        ));
        dialog.resized();
    }
    assert_eq!(dialog.create.name, LABEL);
    // Every new step has to be read again.
    pick(&mut dialog, Pick::Continue)?;
    assert!(dialog.shown.get().is_none());
    // A held key is no choice.
    draw(&dialog);
    let held = KeyEvent::new_with_kind(KeyCode::Down, KeyModifiers::NONE, KeyEventKind::Repeat);
    assert!(matches!(
        dialog.input(&TuiEvent::Key(held), late),
        Step::Ignored
    ));
    Ok(())
}

#[test]
fn a_small_terminal_shows_the_choice_or_only_lets_the_user_leave() -> TestResult {
    let late = Instant::now() + Duration::from_secs(60);
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, LABEL);
    pick(&mut dialog, Pick::Continue)?;
    let screen = draw_in(&dialog, Rect::new(0, 0, 40, 12));
    for expected in ["Please check the change", "1. Back", "2. Send this change"] {
        assert!(screen.contains(expected), "{expected}: {screen}");
    }

    draw_in(&dialog, Rect::new(0, 0, 39, 11));
    assert!(matches!(
        dialog.input(&press(KeyCode::Down), late),
        Step::Ignored
    ));
    assert!(matches!(
        dialog.input(&press(KeyCode::Enter), late),
        Step::Ignored
    ));
    assert!(matches!(
        dialog.input(&press(KeyCode::Esc), late),
        Step::Redraw
    ));
    assert!(matches!(dialog.stage, Stage::Create));
    let quit = TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    draw_in(&dialog, Rect::new(0, 0, 39, 11));
    assert!(matches!(dialog.input(&quit, late), Step::Close));
    Ok(())
}

#[tokio::test]
async fn a_notice_names_no_project_and_an_unconfirmed_change_is_not_made() -> TestResult {
    let params = ProjectCreateParams {
        request_id: "request-1".to_owned(),
        name: LABEL.to_owned(),
        memory: ProjectMemoryChoice::Normal,
        read_general: false,
        read_projects: false,
        released: false,
        instance_id: None,
        confirmation: None,
    };
    let source = Arc::new(Script {
        created: Mutex::new(
            [
                ProjectCreateResult::ConfirmationRequired {
                    challenge: challenge(60)?,
                },
                ProjectCreateResult::Unknown,
                ProjectCreateResult::Created {
                    memory: Box::new(ordinary()),
                    session_id: None,
                },
            ]
            .into(),
        ),
        ..Script::default()
    });
    for (expected, changed) in [
        ("was not made", false),
        ("may have taken effect", true),
        ("was created", true),
    ] {
        let sent = send(source.clone(), Change::Create(params.clone())).await;
        assert_eq!(sent.may_have_changed(), changed);
        let notice = sent.notice(UiLanguage::English, false);
        assert!(notice.contains(expected), "{notice}");
        for private in [LABEL, KEY, "request-1", "0c0c"] {
            assert!(!notice.contains(private), "{notice}");
        }
    }
    Ok(())
}

/// Projects on this machine; the chat runs in the project [`KEY`].
fn here() -> Option<LocalPlace> {
    Some(LocalPlace {
        current: Some(KEY.to_owned()),
        parent: Some("/home/someone/projects".to_owned()),
    })
}

/// A local text names neither a server nor the journal of a connection.
fn assert_local(text: &str) {
    for hosted in ["server", "/receipts", "/review", "connection"] {
        assert!(!text.contains(hosted), "{hosted}: {text}");
    }
}

#[tokio::test]
async fn projects_on_this_machine_have_texts_of_their_own() -> TestResult {
    let (hosted, _) = ProjectDialog::list(UiLanguage::English);
    assert!(draw(&hosted).contains("Reading from the server"));
    let (local, _) = ProjectDialog::list(UiLanguage::English);
    let screen = draw(&local.at(here()));
    assert!(screen.contains("Reading on this computer"), "{screen}");
    assert_local(&screen);

    // The folder of a new project is part of the preview.
    let mut dialog = ProjectDialog::new_project(UiLanguage::English, LABEL).at(here());
    pick(&mut dialog, Pick::Continue)?;
    let screen = draw(&dialog);
    assert!(screen.contains("/home/someone/projects"), "{screen}");
    let change = to_send(pick(&mut dialog, Pick::Send)?)?;
    let screen = draw(&dialog);
    assert!(screen.contains("The change is being made"), "{screen}");
    assert_local(&screen);

    let source = Arc::new(Script {
        created: Mutex::new(
            [ProjectCreateResult::ConfirmationRequired {
                challenge: challenge(60)?,
            }]
            .into(),
        ),
        ..Script::default()
    });
    assert!(dialog.expires_at().is_none());
    run(&mut dialog, &source, Step::Send(change)).await;
    assert!(dialog.expires_at().is_some());
    let screen = draw(&dialog);
    assert!(screen.contains("once more"), "{screen}");
    assert_local(&screen);

    // Work that ends without an answer is uncertain, but has no receipt here.
    to_send(pick(&mut dialog, Pick::Send)?)?;
    dialog.lost();
    assert!(matches!(
        dialog.stage,
        Stage::Result {
            outcome: Outcome::Unknown,
            receipt_open: false,
            ..
        }
    ));
    let screen = draw(&dialog);
    assert!(screen.contains("not certain"), "{screen}");
    assert_local(&screen);

    // Without a known folder nothing is said about one.
    let mut dialog =
        ProjectDialog::new_project(UiLanguage::English, LABEL).at(Some(LocalPlace::default()));
    pick(&mut dialog, Pick::Continue)?;
    assert!(!draw(&dialog).contains("new folder"));
    Ok(())
}

#[tokio::test]
async fn the_project_of_the_running_chat_tells_about_the_restart() -> TestResult {
    let source = script(Vec::new(), Vec::new());
    let dialog = opened(&source, isolated(false, false)?).await?;
    assert!(!draw(&dialog).contains("Restart it"));
    let mut dialog = dialog.at(here());
    assert!(draw(&dialog).contains("Restart it"));
    pick(&mut dialog, Pick::Settings)?;
    pick(&mut dialog, Pick::ReadGeneral)?;
    pick(&mut dialog, Pick::Continue)?;
    assert!(draw(&dialog).contains("Restart it"));
    Ok(())
}

#[test]
fn hosted_and_local_results_keep_their_own_words() {
    let language = UiLanguage::English;
    let hosted = lost_notice(language, false);
    assert!(
        hosted.contains("may have taken effect") && hosted.contains("/receipts"),
        "{hosted}"
    );
    assert_local(&lost_notice(language, true));
    let params = ProjectMemoryUpdateParams {
        target: target(&ordinary(), None),
        project_id: None,
        expected_revision: 0,
        read_general: None,
        include_unknown_origin: None,
        read_projects: None,
        released: None,
        sources: Some(Vec::new()),
        confirmation: None,
    };
    for reason in [
        NotDone::NoConnection,
        NotDone::OpenReceipt,
        NotDone::Enrolment,
        NotDone::Denied,
        NotDone::Missing,
        NotDone::Busy,
        NotDone::Invalid,
    ] {
        let sent = Sent::not_done(Change::Update(params.clone()), reason);
        assert_local(&sent.notice(language, true));
    }
    let busy = Sent::not_done(Change::Update(params), NotDone::Busy);
    assert!(busy.notice(language, false).contains("the server is busy"));
}

/// The text on the screen without line breaks and borders.
fn words(dialog: &ProjectDialog) -> String {
    draw(dialog)
        .replace(['│', '┃'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn garden_assistant() -> TestResult<AssistantInstanceId> {
    AssistantInstanceId::parse("garden").map_err(ctx("assistant"))
}

/// The dialog of one assistant with its isolated project on the screen.
async fn opened_for_assistant(
    source: &Arc<Script>,
    view: ProjectMemoryView,
) -> TestResult<ProjectDialog> {
    let assistant = garden_assistant()?;
    source
        .views
        .lock()
        .map_err(|_| TestError::Missing("script"))?
        .push_back(ProjectMemoryView {
            instance_id: Some(assistant.clone()),
            ..view
        });
    let (dialog, wanted) = ProjectDialog::project(UiLanguage::English, KEY.to_owned());
    let mut dialog = dialog.for_assistant(assistant);
    run(&mut dialog, source, Step::Read(wanted)).await;
    assert!(matches!(dialog.stage, Stage::Detail));
    Ok(dialog)
}

#[tokio::test]
async fn every_change_names_the_assistant_except_a_decision_about_the_folder() -> TestResult {
    let own = Some(garden_assistant()?);
    for assistant in [None, own] {
        let source = script(Vec::new(), Vec::new());
        let mut dialog = ProjectDialog::new_project(UiLanguage::English, LABEL);
        if let Some(assistant) = &assistant {
            dialog = dialog.for_assistant(assistant.clone());
        }
        pick(&mut dialog, Pick::Memory(ProjectMemoryChoice::Isolated))?;
        pick(&mut dialog, Pick::Continue)?;
        let Change::Create(params) = to_send(pick(&mut dialog, Pick::Send)?)? else {
            return Err(TestError::Missing("new project"));
        };
        assert!(params.instance_id == assistant);

        let open = async |view: ProjectMemoryView| match &assistant {
            Some(_) => opened_for_assistant(&source, view).await,
            None => opened(&source, view).await,
        };
        let mut dialog = open(isolated(false, false)?).await?;
        pick(&mut dialog, Pick::Settings)?;
        pick(&mut dialog, Pick::ReadGeneral)?;
        pick(&mut dialog, Pick::Continue)?;
        let change = to_send(pick(&mut dialog, Pick::Send)?)?;
        assert!(update(&change)?.target.instance_id == assistant);

        let mut dialog = open(isolated(false, false)?).await?;
        pick(&mut dialog, Pick::Delete)?;
        type_text(&mut dialog, LABEL);
        pick(&mut dialog, Pick::Continue)?;
        let Change::Delete(params) = to_send(pick(&mut dialog, Pick::Send)?)? else {
            return Err(TestError::Missing("deletion"));
        };
        assert!(params.target.instance_id == assistant);

        // This request has no field for an assistant.
        let locked = ProjectMemoryView {
            state: ProjectMemoryState::Locked,
            settings: None,
            part_id: None,
            ..isolated(false, false)?
        };
        let mut dialog = open(locked).await?;
        pick(&mut dialog, Pick::Relink)?;
        assert_eq!(
            words(&dialog).contains("for all assistants"),
            assistant.is_some()
        );
        pick(&mut dialog, Pick::Decide(ProjectFolderDecision::Moved))?;
        let change = to_send(pick(&mut dialog, Pick::Send)?)?;
        assert!(matches!(change, Change::Relink(_)));
    }
    Ok(())
}

#[tokio::test]
async fn the_view_of_another_assistant_is_not_shown() -> TestResult {
    let other = AssistantInstanceId::parse("other").map_err(ctx("assistant"))?;
    for instance_id in [None, Some(other)] {
        let source = script(Vec::new(), Vec::new());
        source
            .views
            .lock()
            .map_err(|_| TestError::Missing("script"))?
            .push_back(ProjectMemoryView {
                instance_id,
                ..isolated(false, false)?
            });
        let (dialog, wanted) = ProjectDialog::project(UiLanguage::English, KEY.to_owned());
        let mut dialog = dialog.for_assistant(garden_assistant()?);
        run(&mut dialog, &source, Step::Read(wanted)).await;
        assert!(matches!(dialog.stage, Stage::Unread(_, ReadFault::Failed)));
        assert!(dialog.detail.is_none() && !words(&dialog).contains(LABEL));
    }
    Ok(())
}

#[tokio::test]
async fn an_assistant_has_no_list_and_starts_without_any_right() -> TestResult {
    let switches = [Pick::ReadGeneral, Pick::ReadProjects, Pick::Released];
    let mut dialog =
        ProjectDialog::new_project(UiLanguage::English, "").for_assistant(garden_assistant()?);
    let screen = words(&dialog);
    assert!(
        screen.contains("belongs to this assistant only"),
        "{screen}"
    );
    assert!(!screen.contains("Personal assistants cannot"));
    assert!(switches.iter().all(|pick| !dialog.picks.contains(pick)));
    pick(&mut dialog, Pick::Memory(ProjectMemoryChoice::Isolated))?;
    assert!(switches.iter().all(|pick| dialog.picks.contains(pick)));
    let draft = &dialog.create;
    assert!(!draft.read_general && !draft.read_projects && !draft.released);
    assert!(matches!(pick(&mut dialog, Pick::Back)?, Step::Close));

    let source = script(Vec::new(), Vec::new());
    let mut dialog = opened_for_assistant(&source, isolated(true, false)?).await?;
    pick(&mut dialog, Pick::Settings)?;
    let screen = words(&dialog);
    assert!(screen.contains("already in the chat stays"), "{screen}");
    assert!(screen.contains("automatic recall"), "{screen}");
    pick(&mut dialog, Pick::Back)?;
    pick(&mut dialog, Pick::Delete)?;
    let screen = words(&dialog);
    assert!(screen.contains("stays readable"), "{screen}");
    assert!(!screen.contains("chats of the project stay"));
    pick(&mut dialog, Pick::Back)?;
    assert!(matches!(pick(&mut dialog, Pick::Back)?, Step::Close));

    // An uncertain creation leads to the list only by closing.
    let mut dialog =
        ProjectDialog::new_project(UiLanguage::English, LABEL).for_assistant(garden_assistant()?);
    pick(&mut dialog, Pick::Continue)?;
    to_send(pick(&mut dialog, Pick::Send)?)?;
    dialog.lost();
    assert_eq!(dialog.picks, [Pick::Close]);
    assert!(words(&dialog).contains("harw attach"));
    Ok(())
}

#[tokio::test]
async fn only_an_isolated_new_project_opens_the_conversation_of_the_assistant() -> TestResult {
    for isolated_memory in [true, false] {
        let assistant = garden_assistant()?;
        let memory = if isolated_memory {
            isolated(false, false)?
        } else {
            ordinary()
        };
        let source = Arc::new(Script {
            created: Mutex::new(
                [ProjectCreateResult::Created {
                    memory: Box::new(ProjectMemoryView {
                        instance_id: Some(assistant.clone()),
                        ..memory
                    }),
                    session_id: None,
                }]
                .into(),
            ),
            ..Script::default()
        });
        let mut dialog =
            ProjectDialog::new_project(UiLanguage::English, LABEL).for_assistant(assistant);
        if isolated_memory {
            pick(&mut dialog, Pick::Memory(ProjectMemoryChoice::Isolated))?;
        }
        pick(&mut dialog, Pick::Continue)?;
        let step = pick(&mut dialog, Pick::Send)?;
        run(&mut dialog, &source, step).await;
        if isolated_memory {
            let Step::OpenChat { project, .. } = pick(&mut dialog, Pick::OpenChat)? else {
                return Err(TestError::Missing("conversation"));
            };
            assert!(project == Some(project_id("0a")?));
        } else {
            assert_eq!(dialog.picks, [Pick::Close]);
            assert!(words(&dialog).contains("no conversation of its own"));
        }
    }
    Ok(())
}

#[test]
fn a_notice_of_an_assistant_names_a_place_that_exists_there() -> TestResult {
    let language = UiLanguage::English;
    let lost = assistant_lost_notice(language);
    assert!(lost.contains("may have taken effect") && lost.contains("harw attach"));
    let change = Change::Delete(ProjectMemoryDeleteParams {
        target: target(&ordinary(), Some(&garden_assistant()?)),
        project_id: project_id("0a")?,
        part_id: PartId::parse(&"0b".repeat(32)).map_err(ctx("part ID"))?,
        expected_revision: 3,
        name: LABEL.to_owned(),
        delete_chats: false,
        confirmation: None,
    });
    let open = Sent::not_done(change.clone(), NotDone::OpenReceipt);
    assert!(open.assistant_notice(language).contains("harw attach"));
    let unconfirmed = Sent {
        change,
        answer: Ok(Answer {
            value: Reply::Changed(ProjectMemoryChange::ConfirmationRequired {
                challenge: challenge(60)?,
            }),
            receipt_open: false,
        }),
    };
    let notice = unconfirmed.assistant_notice(language);
    assert!(notice.contains("was not made") && !notice.contains("/project"));
    assert!(!notice.contains(LABEL) && !notice.contains(KEY));
    Ok(())
}

/// Opens the deletion of the shown project and types its name.
fn name_deletion(dialog: &mut ProjectDialog) -> TestResult {
    pick(dialog, Pick::Delete)?;
    type_text(dialog, LABEL);
    Ok(())
}

fn deletion(change: &Change) -> TestResult<&ProjectMemoryDeleteParams> {
    match change {
        Change::Delete(params) => Ok(params),
        _ => Err(TestError::Missing("deletion")),
    }
}

fn deleted_view() -> TestResult<ProjectMemoryView> {
    Ok(ProjectMemoryView {
        state: ProjectMemoryState::Deleted,
        settings: None,
        ..isolated(false, false)?
    })
}

#[tokio::test]
async fn chats_are_deleted_only_when_chosen_and_the_confirmed_request_says_so() -> TestResult {
    let question = ProjectMemoryChange::ConfirmationRequired {
        challenge: challenge(60)?,
    };
    let source = script(vec![question], Vec::new());
    let mut dialog = opened(&source, isolated(false, false)?).await?;
    name_deletion(&mut dialog)?;
    assert!(words(&dialog).contains("[ ] Also delete the chats of this project. This is final."));
    pick(&mut dialog, Pick::DeleteChats)?;
    let screen = words(&dialog);
    assert!(screen.contains("[x] Also delete the chats"), "{screen}");
    assert_eq!(dialog.typed, LABEL);

    // Leaving the page switches it off again.
    pick(&mut dialog, Pick::Back)?;
    assert!(matches!(dialog.stage, Stage::Detail));
    name_deletion(&mut dialog)?;
    let screen = words(&dialog);
    assert!(screen.contains("[ ] Also delete the chats"), "{screen}");
    assert!(
        screen.contains("The chats of the project stay."),
        "{screen}"
    );

    pick(&mut dialog, Pick::DeleteChats)?;
    pick(&mut dialog, Pick::Continue)?;
    let screen = words(&dialog);
    assert!(
        screen.contains("The chats of the project are deleted too."),
        "{screen}"
    );
    assert!(!screen.contains("The chats of the project stay."));
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    assert!(matches!(dialog.stage, Stage::Confirm(_)));
    assert!(words(&dialog).contains("The chats of the project are deleted too."));
    let confirmed = to_send(pick(&mut dialog, Pick::Send)?)?;
    let sent = source.sent();
    let [first] = sent.as_slice() else {
        return Err(TestError::Missing("one request"));
    };
    assert!(deletion(first)?.delete_chats && deletion(first)?.confirmation.is_none());
    let confirmed = deletion(&confirmed)?;
    assert!(confirmed.delete_chats && confirmed.confirmation.is_some());
    Ok(())
}

#[tokio::test]
async fn deleted_chats_of_an_assistant_are_not_called_readable() -> TestResult {
    let source = script(Vec::new(), Vec::new());
    let mut dialog = opened_for_assistant(&source, isolated(false, false)?).await?;
    name_deletion(&mut dialog)?;
    assert!(words(&dialog).contains("stays readable"));
    pick(&mut dialog, Pick::DeleteChats)?;
    for _ in 0..2 {
        let screen = words(&dialog);
        assert!(!screen.contains("stays readable"), "{screen}");
        assert!(screen.contains("are deleted too"), "{screen}");
        if matches!(dialog.stage, Stage::Delete) {
            pick(&mut dialog, Pick::Continue)?;
        }
    }
    let change = to_send(pick(&mut dialog, Pick::Send)?)?;
    let params = deletion(&change)?;
    assert!(params.delete_chats && params.target.instance_id == Some(garden_assistant()?));
    Ok(())
}

#[tokio::test]
async fn a_deleted_memory_names_the_way_to_an_empty_one() -> TestResult {
    let command = "harw project new --own-memory";
    let applied = |instance_id| -> TestResult<ProjectMemoryChange> {
        Ok(ProjectMemoryChange::Applied {
            memory: Box::new(ProjectMemoryView {
                instance_id,
                ..deleted_view()?
            }),
        })
    };

    let source = script(vec![applied(None)?], Vec::new());
    let dialog = opened(&source, deleted_view()?).await?;
    assert!(words(&dialog).contains(command));
    let dialog = dialog.at(here());
    let screen = words(&dialog);
    assert!(screen.contains(command), "{screen}");
    assert_local(&screen);
    let mut dialog = opened(&source, isolated(false, false)?).await?;
    assert!(!words(&dialog).contains(command));
    name_deletion(&mut dialog)?;
    pick(&mut dialog, Pick::Continue)?;
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    let screen = words(&dialog);
    assert!(screen.contains(command), "{screen}");
    // It is only named, never offered as a request.
    assert_eq!(dialog.picks, [Pick::Again, Pick::Close]);

    // An assistant starts over in its own list.
    let action = "choose “Start with empty memory”";
    let source = script(vec![applied(Some(garden_assistant()?))?], Vec::new());
    let dialog = opened_for_assistant(&source, deleted_view()?).await?;
    let screen = words(&dialog);
    assert!(
        screen.contains(action) && !screen.contains(command),
        "{screen}"
    );
    let mut dialog = opened_for_assistant(&source, isolated(false, false)?).await?;
    name_deletion(&mut dialog)?;
    pick(&mut dialog, Pick::Continue)?;
    let step = pick(&mut dialog, Pick::Send)?;
    run(&mut dialog, &source, step).await;
    let screen = words(&dialog);
    assert!(
        screen.contains(action) && !screen.contains(command),
        "{screen}"
    );
    Ok(())
}

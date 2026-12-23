use harw_protocol::project_memory::{
    PartId, ProjectId as WireProjectId, ProjectMemoryChoice, ProjectMemoryState,
};

use super::*;
use crate::runtime_entry::memory_fixture::{World, tree};
use crate::test_support::{TestError, TestResult, ctx, some_or};

/// Ein laufender Chat im gewöhnlichen Projekt `home-project`; neue Projekte
/// liegen in `projects`.
struct Desk {
    world: World,
    parent: PathBuf,
    current: PathBuf,
}

impl Desk {
    fn new() -> TestResult<Self> {
        let world = World::new()?;
        Ok(Self {
            parent: world.folder("projects")?,
            current: world.folder("home-project")?,
            world,
        })
    }

    fn source(&self, current: &Path) -> TestResult<Arc<dyn ProjectSource>> {
        let memory = self.world.memory(current)?;
        let source = for_chat(&self.world.home, &memory, self.parent.to_str(), None);
        some_or(source, "project source")
    }

    /// Alles, was eine Anlage anfassen könnte.
    fn state(&self) -> TestResult<(Vec<PathBuf>, Option<Vec<u8>>)> {
        let registry = std::fs::read(harw_home::project_registry_path(&self.world.home)).ok();
        Ok((tree(&self.parent)?, registry))
    }
}

fn request(name: &str, memory: ProjectMemoryChoice, read_general: bool) -> ProjectCreateParams {
    ProjectCreateParams {
        request_id: format!("request-{name}"),
        name: name.to_owned(),
        memory,
        read_general,
        read_projects: false,
        released: false,
        instance_id: None,
        confirmation: None,
    }
}

fn answered<T>(answer: Result<Answer<T>, NotDone>) -> TestResult<T> {
    let answer = answer.map_err(|reason| TestError::Unexpected(format!("{reason:?}")))?;
    assert!(!answer.receipt_open, "a local change has no receipt");
    Ok(answer.value)
}

fn created(result: ProjectCreateResult) -> TestResult<ProjectMemoryView> {
    match result {
        ProjectCreateResult::Created { memory, .. } => Ok(*memory),
        _ => Err(TestError::Missing("created project")),
    }
}

fn question(result: ProjectCreateResult) -> TestResult<ProjectConfirmation> {
    match result {
        ProjectCreateResult::ConfirmationRequired { challenge } => Ok(challenge.confirmation),
        _ => Err(TestError::Missing("confirmation")),
    }
}

async fn viewed(source: &Arc<dyn ProjectSource>, key: &str) -> TestResult<ProjectMemoryView> {
    source
        .view(key.to_owned())
        .await
        .map_err(|fault| TestError::Unexpected(format!("{fault:?}")))
}

fn deletion(view: &ProjectMemoryView) -> TestResult<ProjectMemoryDeleteParams> {
    Ok(ProjectMemoryDeleteParams {
        target: own_target(view.project_key.clone()),
        project_id: some_or(view.project_id.clone(), "project ID")?,
        part_id: some_or(view.part_id.clone(), "part ID")?,
        expected_revision: view.revision,
        name: view.label.clone(),
        delete_chats: false,
        confirmation: None,
    })
}

#[tokio::test]
async fn only_an_isolated_project_with_a_right_asks_once_more() -> TestResult {
    let desk = Desk::new()?;
    let source = desk.source(&desk.current)?;
    let normal = request("Garden", ProjectMemoryChoice::Normal, false);
    let view = created(answered(source.create(normal).await)?)?;
    assert_eq!(view.state, ProjectMemoryState::Ordinary);
    let plain = request("Shed", ProjectMemoryChoice::Isolated, false);
    let view = created(answered(source.create(plain).await)?)?;
    assert_eq!(view.state, ProjectMemoryState::Isolated);
    let settings = some_or(view.settings, "settings")?;
    assert!(!settings.read_general && !settings.read_projects && !settings.released);

    // Bis zur Bestätigung wird nichts geschrieben.
    let before = desk.state()?;
    let mut widened = request("Cellar", ProjectMemoryChoice::Isolated, true);
    let token = question(answered(source.create(widened.clone()).await)?)?;
    assert!(desk.state()? == before);
    widened.confirmation = Some(token);
    let view = created(answered(source.create(widened).await)?)?;
    assert!(some_or(view.settings, "settings")?.read_general);
    Ok(())
}

#[tokio::test]
async fn a_confirmation_counts_once_and_only_for_its_request() -> TestResult {
    let desk = Desk::new()?;
    let source = desk.source(&desk.current)?;
    let asked = request("Garden", ProjectMemoryChoice::Isolated, true);
    let before = desk.state()?;
    let first = question(answered(source.create(asked.clone()).await)?)?;

    // Eine andere Anfrage verbraucht sie, ohne dass etwas geschieht.
    let mut other = ProjectCreateParams {
        released: true,
        ..asked.clone()
    };
    other.confirmation = Some(first.clone());
    question(answered(source.create(other).await)?)?;
    let mut late = asked.clone();
    late.confirmation = Some(first);
    let second = question(answered(source.create(late).await)?)?;
    assert!(desk.state()? == before);

    let mut confirmed = asked;
    confirmed.confirmation = Some(second);
    created(answered(source.create(confirmed).await)?)?;
    Ok(())
}

#[tokio::test]
async fn an_existing_ordinary_project_is_never_converted() -> TestResult {
    let desk = Desk::new()?;
    let source = desk.source(&desk.current)?;
    let normal = request("Garden", ProjectMemoryChoice::Normal, false);
    let view = created(answered(source.create(normal).await)?)?;
    let again = ProjectCreateParams {
        request_id: "another-request".to_owned(),
        ..request("Garden", ProjectMemoryChoice::Isolated, false)
    };
    assert!(matches!(
        answered(source.create(again).await)?,
        ProjectCreateResult::Refused { .. }
    ));
    let switched = source
        .update(ProjectMemoryUpdateParams {
            target: own_target(view.project_key.clone()),
            project_id: view.project_id.clone(),
            expected_revision: view.revision,
            read_general: Some(true),
            include_unknown_origin: None,
            read_projects: None,
            released: None,
            sources: None,
            confirmation: None,
        })
        .await;
    assert_eq!(switched.err(), Some(NotDone::Invalid));
    let now = viewed(&source, &view.project_key).await?;
    assert_eq!(now.state, ProjectMemoryState::Ordinary);
    assert_eq!(now.revision, view.revision);
    Ok(())
}

#[tokio::test]
async fn the_project_of_the_running_chat_is_neither_deleted_nor_moved() -> TestResult {
    let desk = Desk::new()?;
    let source = desk.source(&desk.current)?;
    let plain = request("Garden", ProjectMemoryChoice::Isolated, false);
    let view = created(answered(source.create(plain).await)?)?;
    let folder = desk.parent.join("garden");
    assert!(folder.is_dir());

    // Derselbe Dialog aus einem Chat in genau diesem Projekt.
    let inside = desk.source(&folder)?;
    let place = some_or(inside.local(), "place")?;
    assert_eq!(place.current.as_deref(), Some(view.project_key.as_str()));
    let deleted = inside.delete(deletion(&view)?).await;
    assert_eq!(deleted.err(), Some(NotDone::Busy));
    let moved = inside
        .relink(ProjectMemoryRelinkParams {
            project_key: view.project_key.clone(),
            project_id: some_or(view.project_id.clone(), "project ID")?,
            expected_revision: view.revision,
            decision: ProjectFolderDecision::Moved,
            confirmation: None,
        })
        .await;
    assert_eq!(moved.err(), Some(NotDone::Busy));

    // Von außen fragt das Löschen erst nach, auch wenn die Chats mitgehen sollen.
    let with_chats = ProjectMemoryDeleteParams {
        delete_chats: true,
        ..deletion(&view)?
    };
    assert!(matches!(
        answered(source.delete(with_chats).await)?,
        ProjectMemoryChange::ConfirmationRequired { .. }
    ));
    let mut deletion = deletion(&view)?;
    let ProjectMemoryChange::ConfirmationRequired { challenge } =
        answered(source.delete(deletion.clone()).await)?
    else {
        return Err(TestError::Missing("confirmation"));
    };
    let now = viewed(&source, &view.project_key).await?;
    assert_eq!(now.state, ProjectMemoryState::Isolated);
    deletion.confirmation = Some(challenge.confirmation);
    assert!(matches!(
        answered(source.delete(deletion).await)?,
        ProjectMemoryChange::Applied { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn a_new_part_belongs_to_the_assistant_of_the_chat() -> TestResult {
    let desk = Desk::new()?;
    let memory = desk.world.memory(&desk.current)?;
    let principal = some_or(memory.principal(), "principal")?.clone();
    let profile = UiaPrincipal::profile_root("default").map_err(ctx("profile"))?;
    let source = desk.source(&desk.current)?;
    let plain = request("Garden", ProjectMemoryChoice::Isolated, false);
    let view = created(answered(source.create(plain).await)?)?;
    let project: ProjectId = some_or(view.project_id, "project ID")?
        .as_str()
        .parse()
        .map_err(ctx("project ID"))?;
    let part = some_or(view.part_id, "part ID")?;
    let part_of = |principal| harw_home::PartId::derive(&project, principal);
    assert_eq!(part.as_str(), part_of(&principal).as_str());
    assert_ne!(part.as_str(), part_of(&profile).as_str());

    // Der erste Chat des neuen Projekts findet genau diesen Teil.
    let folder = desk.parent.join("garden");
    let first = desk.world.memory(&folder)?;
    assert!(first.is_isolated());
    let bound = first.context().memory.part().map(|part| part.as_str());
    assert_eq!(bound, Some(part.as_str()));
    Ok(())
}

#[tokio::test]
async fn the_start_command_quotes_every_value() -> TestResult {
    let desk = Desk::new()?;
    let folder = desk.world.isolated("it's a garden")?;
    let memory = desk.world.memory(&desk.current)?;
    let source = for_chat(&desk.world.home, &memory, None, Some("scout"));
    let source = some_or(source, "project source")?;
    let command = source.start_command(harw_home::project_key(&folder)).await;
    let command = some_or(command, "start command")?;
    let parent = some_or(folder.parent().and_then(Path::to_str), "parent")?;
    assert_eq!(
        command,
        format!(
            "harw --home '{}' --profile 'default' --agent 'scout' -C '{parent}/it'\\''s a garden'",
            desk.world.home.display()
        )
    );
    let unknown = source.start_command("not-a-project".to_owned()).await;
    assert!(unknown.is_none());
    assert_eq!(quoted("a\nb"), None);
    assert_eq!(quoted("$(x) `y`"), Some("'$(x) `y`'".to_owned()));
    Ok(())
}

#[test]
fn a_wrong_setting_for_new_projects_is_not_replaced() {
    let current = Path::new("/srv/work/garden");
    assert_eq!(parent_folder(None, current), Some("/srv/work".into()));
    assert_eq!(
        parent_folder(Some("/srv/new"), current),
        Some("/srv/new".into())
    );
    for wrong in ["", "new", "/srv/../etc", "/srv/./new"] {
        assert_eq!(parent_folder(Some(wrong), current), None, "{wrong}");
    }
}

#[tokio::test]
async fn an_unknown_project_is_missing_and_nothing_is_asked() -> TestResult {
    let desk = Desk::new()?;
    let source = desk.source(&desk.current)?;
    let missing = source.view("unknown-key".to_owned()).await;
    assert_eq!(missing.err(), Some(ReadFault::Missing));
    let params = ProjectMemoryDeleteParams {
        target: own_target("unknown-key".to_owned()),
        project_id: WireProjectId::parse(&"0a".repeat(16)).map_err(ctx("project ID"))?,
        part_id: PartId::parse(&"0b".repeat(32)).map_err(ctx("part ID"))?,
        expected_revision: 1,
        name: "Garden".to_owned(),
        delete_chats: false,
        confirmation: None,
    };
    // Beides heißt: sicher nichts geändert.
    match source.delete(params).await {
        Err(reason) => assert_eq!(reason, NotDone::Missing),
        Ok(answer) => assert!(answer.value == ProjectMemoryChange::Unavailable),
    }
    Ok(())
}

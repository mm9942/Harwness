use std::cell::Cell;
use std::error::Error;

use harw_protocol::session_wire::{PageParams, ProjectsParams};
use harw_protocol::uia::AssistantInstanceId;
use harw_session_host::index::{ProfileIndex, ResolvedProject};
use harw_session_store::{HolderKind, RecordKind, SessionLease, TranscriptRecord};
use harw_tools::serde_json::json;
use harw_types::ThreadRef;
use jiff::Timestamp;

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
type Created = ProjectMemoryOutcome<ProjectCreateResult>;
type Changed = ProjectMemoryOutcome<ProjectMemoryChange>;

/// `<tempdir>/user` mit einem Home, das seine Sessions im Speicher des Hosts führt, und dem
/// Projektordner darin wie auf dem Telefon.
struct Phone {
    _dir: tempfile::TempDir,
    home: PathBuf,
    projects: PathBuf,
    sessions: PathBuf,
    index: FolderProfileIndex,
}

impl Phone {
    fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let home = std::fs::canonicalize(dir.path())?.join("user/harw-home");
        harw_home::ensure_home(&home)?;
        let projects = home.join("projects");
        let sessions = home.join("state/local-host/sessions");
        std::fs::create_dir_all(&projects)?;
        std::fs::create_dir_all(&sessions)?;
        write_config(&home, &sessions)?;
        let index =
            FolderProfileIndex::new(sessions.clone(), projects.clone()).with_project_memory(&home);
        assert!(index.project_memory().is_some());
        Ok(Self {
            _dir: dir,
            home,
            projects,
            sessions,
            index,
        })
    }

    /// Dieselben Ordner für einen Index, der das Home nicht kennt.
    fn plain(&self) -> FolderProfileIndex {
        FolderProfileIndex::new(self.sessions.clone(), self.projects.clone())
    }

    fn folder(&self, name: &str) -> TestResult<PathBuf> {
        let folder = self.projects.join(name);
        std::fs::create_dir_all(&folder)?;
        Ok(folder)
    }

    fn folders(&self) -> TestResult<usize> {
        Ok(std::fs::read_dir(&self.projects)?.count())
    }

    fn records(&self) -> TestResult<usize> {
        let scope = self.index.memory.as_ref().ok_or("no project memory")?;
        Ok(scope.records()?.len())
    }

    fn create(
        &self,
        params: &wire::ProjectCreateParams,
        confirmed: bool,
    ) -> Result<Created, HostError> {
        self.index.create(params, confirmed, &admit)
    }

    /// Ein neues isoliertes Projekt, über den Host angelegt.
    fn isolated(&self, name: &str) -> TestResult<ProjectMemoryView> {
        let params = request(name, name, wire::ProjectMemoryChoice::Isolated);
        created_view(self.create(&params, false)?)
    }

    fn view(&self, key: &str) -> Result<ProjectMemoryView, HostError> {
        self.index.view(&target(key))
    }

    fn update(
        &self,
        view: &ProjectMemoryView,
        change: PolicyChange,
        sources: Option<Vec<wire::ProjectSourceSelection>>,
        confirmed: bool,
    ) -> Result<Changed, HostError> {
        let params = update_params(view, change, sources);
        self.index.update(&params, confirmed, &admit)
    }

    /// Eine Session mit einer Nachricht, wie der Host sie in `folder` anlegt.
    fn session(&self, folder: &Path, key: &str, id: &str) -> TestResult<SessionId> {
        let id = SessionId::from_str(id);
        self.index.bind_new_session(
            &id,
            &ResolvedProject {
                project_key: key.to_owned(),
                label: key.to_owned(),
                project_root: folder.to_path_buf(),
            },
        )?;
        self.message(&id)?;
        meta::set_project(&self.sessions, &id, Some(folder), Some(folder), Some(key))?;
        Ok(id)
    }

    fn message(&self, id: &SessionId) -> TestResult {
        TranscriptStore::new(&self.sessions).append(&TranscriptRecord::new(
            id.clone(),
            ThreadRef::from_str("session-host:test"),
            0,
            Timestamp::now(),
            RecordKind::Item,
            json!({
                "type": "user_message",
                "content": [{ "type": "text", "text": "Hallo" }],
            }),
        ))?;
        Ok(())
    }
}

/// Die Konfiguration des Profils mit `sessions` als Session-Speicher.
fn write_config(home: &Path, sessions: &Path) -> TestResult {
    std::fs::write(
        home.join("profiles/default/config.toml"),
        format!("[session]\nstore_dir = {sessions:?}\n"),
    )?;
    Ok(())
}

fn admit() -> Result<(), HostError> {
    Ok(())
}

fn request(id: &str, name: &str, memory: wire::ProjectMemoryChoice) -> wire::ProjectCreateParams {
    wire::ProjectCreateParams {
        request_id: id.to_owned(),
        name: name.to_owned(),
        memory,
        read_general: false,
        read_projects: false,
        released: false,
        instance_id: None,
        confirmation: None,
    }
}

fn target(key: &str) -> wire::ProjectMemoryTarget {
    wire::ProjectMemoryTarget {
        project_key: key.to_owned(),
        instance_id: None,
    }
}

fn update_params(
    view: &ProjectMemoryView,
    change: PolicyChange,
    sources: Option<Vec<wire::ProjectSourceSelection>>,
) -> wire::ProjectMemoryUpdateParams {
    wire::ProjectMemoryUpdateParams {
        target: target(&view.project_key),
        project_id: view.project_id.clone(),
        expected_revision: view.revision,
        read_general: change.read_general,
        include_unknown_origin: change.include_unknown_origin,
        read_projects: change.read_projects,
        released: change.released,
        sources,
        confirmation: None,
    }
}

fn deletion(
    view: &ProjectMemoryView,
    delete_chats: bool,
) -> TestResult<wire::ProjectMemoryDeleteParams> {
    Ok(wire::ProjectMemoryDeleteParams {
        target: target(&view.project_key),
        project_id: view.project_id.clone().ok_or("project id missing")?,
        part_id: view.part_id.clone().ok_or("part id missing")?,
        expected_revision: view.revision,
        name: view.label.clone(),
        delete_chats,
        confirmation: None,
    })
}

fn created_view(outcome: Created) -> TestResult<ProjectMemoryView> {
    match outcome {
        ProjectMemoryOutcome::Done(ProjectCreateResult::Created { memory, .. }) => {
            memory.validate()?;
            Ok(*memory)
        }
        _ => Err("the project was not created".into()),
    }
}

fn applied(outcome: Changed) -> TestResult<ProjectMemoryView> {
    match outcome {
        ProjectMemoryOutcome::Done(ProjectMemoryChange::Applied { memory }) => {
            memory.validate()?;
            Ok(*memory)
        }
        _ => Err("the change was not applied".into()),
    }
}

fn is_refused(outcome: &Created, expected: ProjectCreateRefusal) -> bool {
    matches!(
        outcome,
        ProjectMemoryOutcome::Done(ProjectCreateResult::Refused { reason, .. })
            if *reason == expected
    )
}

fn is_unavailable(outcome: &Changed) -> bool {
    matches!(
        outcome,
        ProjectMemoryOutcome::Done(ProjectMemoryChange::Unavailable)
    )
}

fn release(on: bool) -> PolicyChange {
    PolicyChange {
        released: Some(on),
        ..PolicyChange::default()
    }
}

/// Lässt die ersten `steps` Schritte zu und dann keinen mehr.
fn admit_first(steps: usize) -> impl Fn() -> Result<(), HostError> {
    let left = Cell::new(steps);
    move || match left.get().checked_sub(1) {
        Some(rest) => {
            left.set(rest);
            Ok(())
        }
        None => Err(HostError::Revoked),
    }
}

#[test]
fn the_feature_needs_the_session_store_of_the_profile() -> TestResult {
    let phone = Phone::new()?;
    let offered = || {
        phone
            .plain()
            .with_project_memory(&phone.home)
            .project_memory()
            .is_some()
    };
    assert!(offered());
    let sessions_only =
        FolderProfileIndex::sessions_only(phone.sessions.clone(), phone.projects.clone())
            .with_project_memory(&phone.home);
    assert!(sessions_only.project_memory().is_none());

    let other = phone.home.join("other");
    write_config(&phone.home, &other)?;
    assert!(!offered());
    std::fs::create_dir(&other)?;
    assert!(!offered());
    std::fs::write(phone.home.join("profiles/default/config.toml"), "[session")?;
    assert!(!offered());
    write_config(&phone.home, &phone.sessions)?;
    assert!(offered());
    std::fs::remove_dir(&phone.sessions)?;
    assert!(!offered());
    Ok(())
}

#[test]
fn ordinary_methods_never_show_or_open_an_isolated_project() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let folder = phone.projects.join("garden");
    let id = phone.session(&folder, &view.project_key, "sess-garden")?;
    let index = &phone.index;

    assert!(index.page(&PageParams::default())?.rows.is_empty());
    assert!(index.newest(5)?.is_empty());
    assert!(index.row(&id)?.is_none());
    let listed = index.projects(&ProjectsParams::default())?;
    assert!(listed.projects.is_empty());
    for key in ["garden", view.project_key.as_str()] {
        assert!(index.resolve_project(key)?.is_none());
        assert!(index.resolve_existing_project(key)?.is_none());
    }
    assert_eq!(phone.folders()?, 1);
    assert!(!format!("{index:?}").contains("garden"));
    Ok(())
}

#[test]
fn isolated_projects_are_listed_and_paged_with_ordinary_ones() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let empty = phone.isolated("Empty")?;
    let garden = phone.projects.join("garden");
    let notes = phone.folder("notes")?;
    for number in 0..3 {
        phone.session(&garden, &view.project_key, &format!("sess-g{number}"))?;
        phone.session(&notes, "notes", &format!("sess-n{number}"))?;
    }
    let index = &phone.index;

    let projects = index
        .projects_with_isolated(&ProjectsParams::default())?
        .projects;
    assert_eq!(projects.len(), 3);
    let summary = |key: &str| projects.iter().find(|project| project.project_key == key);
    let listed = summary(&view.project_key).ok_or("isolated project missing")?;
    assert_eq!((listed.label.as_str(), listed.session_count), ("Garden", 3));
    let badge = listed.memory.as_ref().ok_or("badge missing")?;
    assert_eq!(badge.state, ProjectMemoryState::Isolated);
    assert_eq!(badge.part_id, view.part_id);
    let listed = summary(&empty.project_key).ok_or("empty project missing")?;
    assert_eq!(listed.session_count, 0);
    let listed = summary("notes").ok_or("ordinary project missing")?;
    assert!(listed.memory.is_none() && listed.session_count == 3);

    let mut params = PageParams {
        limit: Some(2),
        ..PageParams::default()
    };
    let mut rows = Vec::new();
    loop {
        let page = index.page_with_isolated(&params)?;
        rows.extend(page.rows);
        params.cursor = page.next_cursor;
        if params.cursor.is_none() {
            break;
        }
    }
    let distinct: HashSet<&str> = rows.iter().map(|row| row.session_id.as_str()).collect();
    assert_eq!((rows.len(), distinct.len()), (6, 6));

    let page = index.page_with_isolated(&PageParams {
        project_key: Some(view.project_key.clone()),
        ..PageParams::default()
    })?;
    assert_eq!(page.rows.len(), 3);
    assert_eq!(page.rows[0].project_label.as_deref(), Some("Garden"));
    let row = index
        .row_with_isolated(&page.rows[0].session_id)?
        .ok_or("isolated row missing")?;
    assert_eq!(row, page.rows[0]);
    Ok(())
}

#[test]
fn without_a_known_home_a_marker_alone_refuses_the_folder() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let folder = phone.projects.join("garden");
    let id = phone.session(&folder, &view.project_key, "sess-garden")?;
    let index = phone.plain();

    assert!(index.project_memory().is_none());
    for key in ["garden", view.project_key.as_str()] {
        assert!(index.resolve_project(key)?.is_none());
        assert!(index.resolve_existing_project(key)?.is_none());
    }
    assert_eq!(phone.folders()?, 1);
    assert!(index.workdir(&id)?.is_none());
    assert!(index.row_with_isolated(&id)?.is_none());
    assert!(matches!(
        index.session_badge(&id),
        Err(HostError::Denied(_))
    ));
    let page = index.projects_with_isolated(&ProjectsParams::default())?;
    assert!(page.projects.is_empty());
    let project = ResolvedProject {
        project_key: "garden".to_owned(),
        label: "garden".to_owned(),
        project_root: folder,
    };
    let new = SessionId::from_str("sess-new");
    assert!(matches!(
        index.bind_new_session(&new, &project),
        Err(HostError::Denied(_))
    ));
    assert!(matches!(
        index.bind_fork(&id, &new),
        Err(HostError::Denied(_))
    ));
    Ok(())
}

#[test]
fn a_normal_project_is_named_like_its_folder_and_created_once() -> TestResult {
    let phone = Phone::new()?;
    let params = request("r1", "My Notes!", wire::ProjectMemoryChoice::Normal);
    let view = created_view(phone.create(&params, false)?)?;
    assert_eq!(view.project_key, "my-notes");
    assert_eq!(view.label, "my-notes");
    assert!(view.state == ProjectMemoryState::Ordinary && view.settings.is_none());
    let opened = phone
        .index
        .resolve_existing_project("my-notes")?
        .ok_or("new project is not reachable")?;
    assert_eq!(opened.project_root, phone.projects.join("my-notes"));
    let id = phone.session(&opened.project_root, "my-notes", "sess-notes")?;
    assert!(session_part(&phone.sessions, &id)?.is_none());
    assert!(phone.index.session_badge(&id)?.is_none());
    assert_eq!(phone.index.workdir(&id)?, Some(opened.project_root));
    assert!(phone.view("my-notes")? == view);

    let again = created_view(phone.create(&params, false)?)?;
    assert!(again == view);
    let other = request("r1", "Other", wire::ProjectMemoryChoice::Normal);
    assert!(is_refused(
        &phone.create(&other, false)?,
        ProjectCreateRefusal::RequestMismatch
    ));
    assert_eq!((phone.folders()?, phone.records()?), (1, 1));
    Ok(())
}

#[test]
fn an_isolated_project_needs_consent_for_switches_and_is_created_once() -> TestResult {
    let phone = Phone::new()?;
    let params = wire::ProjectCreateParams {
        released: true,
        ..request("r1", "Garden", wire::ProjectMemoryChoice::Isolated)
    };
    assert!(matches!(
        phone.create(&params, false)?,
        ProjectMemoryOutcome::ConfirmFirst
    ));
    assert_eq!((phone.folders()?, phone.records()?), (0, 0));
    let view = created_view(phone.create(&params, true)?)?;
    let settings = view.settings.ok_or("settings missing")?;
    assert!(settings.released && !settings.read_general && !settings.read_projects);
    assert_eq!(
        view.project_key,
        project_key(&phone.projects.join("garden"))
    );
    assert_eq!(view.label, "Garden");
    assert!(view.unknown_origin_entries.is_none());

    // Eine Wiederholung ändert nichts und fragt nicht noch einmal.
    assert!(created_view(phone.create(&params, false)?)? == view);
    for (name, memory) in [
        ("Orchard", wire::ProjectMemoryChoice::Isolated),
        ("Garden", wire::ProjectMemoryChoice::Isolated),
        ("Garden", wire::ProjectMemoryChoice::Normal),
    ] {
        assert!(is_refused(
            &phone.create(&request("r1", name, memory), true)?,
            ProjectCreateRefusal::RequestMismatch
        ));
    }

    let plain = phone.isolated("Orchard")?;
    let settings = plain.settings.ok_or("settings missing")?;
    assert!(!settings.released && !settings.read_general && !settings.read_projects);
    assert_eq!((phone.folders()?, phone.records()?), (2, 2));
    Ok(())
}

#[test]
fn an_existing_folder_is_never_taken_over() -> TestResult {
    let phone = Phone::new()?;
    phone.folder("empty")?;
    let notes = phone.folder("notes")?;
    phone.session(&notes, "notes", "sess-notes")?;
    for (name, key) in [("Empty", "empty"), ("Notes", "notes")] {
        for memory in [
            wire::ProjectMemoryChoice::Isolated,
            wire::ProjectMemoryChoice::Normal,
        ] {
            let ProjectMemoryOutcome::Done(ProjectCreateResult::Refused { reason, existing }) =
                phone.create(&request(name, name, memory), true)?
            else {
                return Err("an existing folder was accepted".into());
            };
            assert_eq!(reason, ProjectCreateRefusal::KnownProject);
            assert_eq!(existing.map(|name| name.project_key).as_deref(), Some(key));
        }
        assert!(!may_be_marked(&phone.projects.join(key)));
        assert!(phone.index.resolve_existing_project(key)?.is_some());
    }
    assert_eq!(phone.records()?, 0);
    Ok(())
}

#[test]
fn chats_that_cannot_be_counted_stop_the_creation_without_a_trace() -> TestResult {
    let phone = Phone::new()?;
    let params = request("r1", "Garden", wire::ProjectMemoryChoice::Isolated);
    let stopped = || -> TestResult<bool> {
        Ok(is_refused(
            &phone.create(&params, true)?,
            ProjectCreateRefusal::Unavailable,
        ) && phone.folders()? == 0
            && phone.records()? == 0)
    };
    let broken = phone.sessions.join("sess-broken.meta.json");
    std::fs::write(&broken, "{")?;
    assert!(stopped()?);
    std::fs::remove_file(&broken)?;

    let foreign = phone.home.join("profiles/default").join(FOREIGN_HOST_DIR);
    std::fs::create_dir(&foreign)?;
    assert!(stopped()?);
    std::fs::remove_dir(&foreign)?;

    let other = phone.home.join("profiles/other");
    std::fs::create_dir_all(&other)?;
    std::fs::write(other.join("config.toml"), "[session")?;
    assert!(stopped()?);
    std::fs::remove_dir_all(&other)?;

    created_view(phone.create(&params, true)?)?;
    Ok(())
}

#[test]
fn a_creation_that_lost_its_admission_can_be_repeated() -> TestResult {
    for memory in [
        wire::ProjectMemoryChoice::Isolated,
        wire::ProjectMemoryChoice::Normal,
    ] {
        let phone = Phone::new()?;
        let params = request("r1", "Garden", memory);
        assert!(matches!(
            phone.index.create(&params, false, &admit_first(0)),
            Err(HostError::Revoked)
        ));
        assert_eq!(phone.folders()?, 0);

        // Nur der Ordner ist entstanden und wieder fort.
        assert!(matches!(
            phone.index.create(&params, false, &admit_first(1))?,
            ProjectMemoryOutcome::Done(ProjectCreateResult::Unknown)
        ));
        assert_eq!((phone.folders()?, phone.records()?), (0, 0));

        if memory == wire::ProjectMemoryChoice::Isolated {
            // Der Eintrag entsteht noch, der nächste Schritt nicht mehr.
            assert!(matches!(
                phone.index.create(&params, false, &admit_first(2))?,
                ProjectMemoryOutcome::Done(ProjectCreateResult::Unknown)
            ));
            let key = project_key(&phone.projects.join("garden"));
            assert!(phone.view(&key)?.state == ProjectMemoryState::Locked);
            assert!(phone.index.resolve_isolated_project(&key)?.is_none());
            assert!(phone.index.resolve_project("garden")?.is_none());
        }
        created_view(phone.create(&params, false)?)?;
        assert_eq!((phone.folders()?, phone.records()?), (1, 1));
    }
    Ok(())
}

#[test]
fn a_new_chat_and_its_fork_stay_in_the_part() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let index = &phone.index;
    let opened = index
        .resolve_isolated_project(&view.project_key)?
        .ok_or("isolated project is not reachable")?;
    let source = phone.session(&opened.project_root, &view.project_key, "sess-source")?;
    let part = session_part(&phone.sessions, &source)?.ok_or("chat is not bound")?;
    let own = view.part_id.as_ref().ok_or("part id missing")?;
    assert_eq!(part.as_str(), own.as_str());
    assert!(!phone.sessions.join("sess-source.jsonl").exists());
    assert!(!phone.sessions.join("sess-source.meta.json").exists());
    assert_eq!(index.workdir(&source)?.as_ref(), Some(&opened.project_root));
    let badge = index.session_badge(&source)?.ok_or("badge missing")?;
    assert!(badge.project_id == view.project_id);

    let copy = SessionId::from_str("sess-copy");
    index.bind_fork(&source, &copy)?;
    assert!(session_part(&phone.sessions, &copy)? == Some(part));
    // Der Fork eines gewöhnlichen Chats braucht keine Bindung.
    let notes = phone.folder("notes")?;
    let ordinary = phone.session(&notes, "notes", "sess-notes")?;
    let copy = SessionId::from_str("sess-notes-copy");
    index.bind_fork(&ordinary, &copy)?;
    assert!(session_part(&phone.sessions, &copy)?.is_none());
    Ok(())
}

#[test]
fn a_bound_session_never_gets_another_folder() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let folder = phone.projects.join("garden");
    let id = phone.session(&folder, &view.project_key, "sess-garden")?;
    let notes = phone.folder("notes")?;

    // Der Sidecar nennt ein gewöhnliches Projekt oder gar keinen Ordner.
    for named in [Some(notes.as_path()), None] {
        meta::set_project(&phone.sessions, &id, named, named, Some("notes"))?;
        assert!(phone.index.workdir(&id)?.is_none());
    }
    meta::set_project(&phone.sessions, &id, Some(&folder), Some(&folder), None)?;
    assert_eq!(phone.index.workdir(&id)?.as_ref(), Some(&folder));

    // Anderswo aufgehoben, damit ein neuer Ordner nicht dieselbe Inode bekommt.
    std::fs::rename(&folder, phone.home.join("elsewhere"))?;
    assert!(phone.index.workdir(&id)?.is_none());
    // Ein neuer Ordner an derselben Stelle ist nicht das Projekt.
    assert!(phone.index.resolve_project("garden")?.is_none());
    assert!(!folder.exists());
    std::fs::create_dir(&folder)?;
    assert!(phone.index.workdir(&id)?.is_none());
    assert!(matches!(
        phone
            .index
            .bind_fork(&id, &SessionId::from_str("sess-copy")),
        Err(HostError::Denied(_))
    ));
    Ok(())
}

#[test]
fn a_source_is_pinned_to_the_release_the_owner_saw() -> TestResult {
    let phone = Phone::new()?;
    let source = phone.isolated("Source")?;
    let reader = phone.isolated("Reader")?;
    assert!(matches!(
        phone.update(&source, release(true), None, false)?,
        ProjectMemoryOutcome::ConfirmFirst
    ));
    assert!(phone.view(&source.project_key)? == source);
    let released = applied(phone.update(&source, release(true), None, true)?)?;
    assert!(released.revision > source.revision);
    assert!(matches!(
        phone.update(&source, release(false), None, true)?,
        ProjectMemoryOutcome::Done(ProjectMemoryChange::Conflict { revision })
            if revision == released.revision
    ));

    let offered = || -> TestResult<Vec<wire::ProjectSourceSelection>> {
        let sources = phone.index.sources(&target(&reader.project_key))?.sources;
        Ok(sources
            .into_iter()
            .map(|source| wire::ProjectSourceSelection {
                project_id: source.project_id,
                release_epoch: source.release_epoch,
            })
            .collect())
    };
    let old = offered()?;
    assert_eq!((old.len(), old[0].release_epoch.get()), (1, 1));
    let select = PolicyChange::default();

    // Beendet und neu freigegeben: die alte Zusage gilt nicht mehr.
    let ended = applied(phone.update(&released, release(false), None, false)?)?;
    assert!(offered()?.is_empty());
    applied(phone.update(&ended, release(true), None, true)?)?;
    assert!(is_unavailable(&phone.update(
        &reader,
        select,
        Some(old),
        true
    )?));
    assert!(phone.view(&reader.project_key)? == reader);

    let current = offered()?;
    assert_eq!(current[0].release_epoch.get(), 2);
    assert!(matches!(
        phone.update(&reader, select, Some(current.clone()), false)?,
        ProjectMemoryOutcome::ConfirmFirst
    ));
    let chosen = applied(phone.update(&reader, select, Some(current.clone()), true)?)?;
    assert!(chosen.selected == current && chosen.revision > reader.revision);
    assert!(matches!(
        phone.update(&chosen, select, Some(current), false),
        Err(HostError::Protocol(_))
    ));

    // Ein gewöhnliches Projekt wählt eine Quelle, hat aber nie einen Schalter.
    phone.folder("notes")?;
    let notes = phone.view("notes")?;
    assert!(notes.revision == 0 && notes.project_id.is_none());
    assert!(matches!(
        phone.update(&notes, release(true), None, true),
        Err(HostError::Protocol(_))
    ));
    let chosen = applied(phone.update(&notes, select, Some(offered()?), true)?)?;
    assert!(chosen.state == ProjectMemoryState::Ordinary && chosen.part_id.is_none());
    assert_eq!(
        (chosen.project_key.as_str(), chosen.selected.len()),
        ("notes", 1)
    );
    assert!(phone.view("notes")? == chosen);
    Ok(())
}

#[test]
fn a_moved_project_takes_its_sessions_along() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let old = phone.projects.join("garden");
    let new = phone.projects.join("orchard");
    let id = phone.session(&old, &view.project_key, "sess-garden")?;
    std::fs::rename(&old, &new)?;
    assert!(phone.index.workdir(&id)?.is_none());
    assert!(phone.index.resolve_project("orchard")?.is_none());

    let key = project_key(&new);
    let locked = phone.view(&key)?;
    assert!(locked.state == ProjectMemoryState::Locked);
    assert!(locked.project_id == view.project_id);
    let listed = phone
        .index
        .projects_with_isolated(&ProjectsParams::default())?;
    let shown = listed
        .projects
        .iter()
        .find(|project| project.project_key == key)
        .and_then(|project| project.memory.as_ref())
        .ok_or("locked folder is not listed")?;
    assert_eq!(shown.state, ProjectMemoryState::Locked);

    let mut params = wire::ProjectMemoryRelinkParams {
        project_key: "orchard".to_owned(),
        project_id: locked.project_id.clone().ok_or("project id missing")?,
        expected_revision: locked.revision,
        decision: ProjectFolderDecision::Moved,
        confirmation: None,
    };
    // Nur ein gelisteter gesperrter Ordner ist ein Ziel.
    assert!(is_unavailable(&phone.index.relink(&params, true, &admit)?));
    params.project_key = key.clone();
    assert!(matches!(
        phone.index.relink(&params, false, &admit)?,
        ProjectMemoryOutcome::ConfirmFirst
    ));
    let moved = applied(phone.index.relink(&params, true, &admit)?)?;
    assert!(moved.state == ProjectMemoryState::Isolated);
    assert_eq!(moved.project_key, key);
    assert_eq!(phone.index.workdir(&id)?, Some(new));
    // Der alte Schlüssel eines Clients legt keinen gewöhnlichen Ordner an.
    assert!(phone.index.resolve_project(&view.project_key)?.is_none());
    assert_eq!(phone.folders()?, 1);
    Ok(())
}

#[test]
fn a_nested_folder_joins_the_project_or_stays_apart() -> TestResult {
    for (decision, state, label) in [
        (
            ProjectFolderDecision::PartOf,
            ProjectMemoryState::Isolated,
            "Garden",
        ),
        (
            ProjectFolderDecision::Separate,
            ProjectMemoryState::Ordinary,
            "tools",
        ),
    ] {
        let phone = Phone::new()?;
        let view = phone.isolated("Garden")?;
        let nested = phone.projects.join("garden/tools");
        std::fs::create_dir_all(nested.join(harw_home::project_dir_name()))?;
        let key = project_key(&nested);
        let locked = phone.view(&key)?;
        assert!(locked.state == ProjectMemoryState::Locked);
        let params = wire::ProjectMemoryRelinkParams {
            project_key: key.clone(),
            project_id: view.project_id.clone().ok_or("project id missing")?,
            expected_revision: locked.revision,
            decision,
            confirmation: None,
        };
        let decided = applied(phone.index.relink(&params, true, &admit)?)?;
        assert_eq!((&decided.project_key, decided.state), (&key, state));
        assert_eq!(decided.label, label);
        assert_eq!(phone.folders()?, 1);
    }
    Ok(())
}

#[test]
fn deleting_needs_the_exact_name_and_keeps_unchosen_chats() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let folder = phone.projects.join("garden");
    let id = phone.session(&folder, &view.project_key, "sess-garden")?;
    let mut params = deletion(&view, false)?;
    params.name = "garden".to_owned();
    assert!(is_unavailable(&phone.index.delete(&params, true, &admit)?));
    params.name = "Garden".to_owned();
    assert!(matches!(
        phone.index.delete(&params, false, &admit)?,
        ProjectMemoryOutcome::ConfirmFirst
    ));
    assert!(phone.view(&view.project_key)? == view);

    let deleted = applied(phone.index.delete(&params, true, &admit)?)?;
    assert!(deleted.state == ProjectMemoryState::Deleted);
    assert!(deleted.revision > view.revision);
    assert!(phone.index.workdir(&id)?.is_none());
    assert!(phone.index.resolve_project("garden")?.is_none());
    assert!(folder.is_dir());
    let transcript = TranscriptStore::new(&phone.sessions).transcript_path(&id)?;
    assert!(transcript.is_file());
    Ok(())
}

#[test]
fn chosen_chats_go_with_their_project_unless_one_is_in_use() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let garden = phone.projects.join("garden");
    let gone = phone.session(&garden, &view.project_key, "sess-garden")?;
    let orchard = phone.isolated("Orchard")?;
    let other = phone.session(
        &phone.projects.join("orchard"),
        &orchard.project_key,
        "sess-orchard",
    )?;
    let notes = phone.folder("notes")?;
    let ordinary = phone.session(&notes, "notes", "sess-notes")?;
    let store = TranscriptStore::new(&phone.sessions);
    let path = store.transcript_path(&gone)?;
    let params = deletion(&view, true)?;

    let lease = SessionLease::acquire(&phone.sessions, &gone, HolderKind::Gateway)?;
    for confirmed in [false, true] {
        assert!(matches!(
            phone.index.delete(&params, confirmed, &admit),
            Err(HostError::Busy(_))
        ));
    }
    assert!(phone.view(&view.project_key)? == view);
    drop(lease);

    let deleted = applied(phone.index.delete(&params, true, &admit)?)?;
    assert!(deleted.state == ProjectMemoryState::Deleted);
    assert!(!path.exists());
    // Der Chat bleibt seinem Teil zugeordnet und wird nie zu einem gewöhnlichen.
    assert!(session_part(&phone.sessions, &gone)?.is_some());
    for kept in [&other, &ordinary] {
        assert!(store.transcript_path(kept)?.is_file());
        assert!(phone.index.workdir(kept)?.is_some());
    }
    Ok(())
}

#[test]
fn an_interrupted_deletion_is_finished_at_the_next_start() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let folder = phone.projects.join("garden");
    let id = phone.session(&folder, &view.project_key, "sess-garden")?;
    let path = TranscriptStore::new(&phone.sessions).transcript_path(&id)?;
    // Verliert die Zulassung, sobald das Löschen beschlossen ist.
    let begun = || {
        phone
            .view(&view.project_key)
            .is_ok_and(|now| now.state != ProjectMemoryState::Isolated)
    };
    let admitted = || {
        if begun() {
            Err(HostError::Revoked)
        } else {
            Ok(())
        }
    };
    assert!(matches!(
        phone
            .index
            .delete(&deletion(&view, true)?, true, &admitted)?,
        ProjectMemoryOutcome::Done(ProjectMemoryChange::Unknown)
    ));
    assert!(begun() && path.is_file());

    // Noch in Benutzung: der nächste Start lässt alles stehen.
    let lease = SessionLease::acquire(&phone.sessions, &id, HolderKind::Tui)?;
    phone.index.resume_project_memory();
    assert!(path.is_file());
    assert!(phone.view(&view.project_key)?.state != ProjectMemoryState::Deleted);
    drop(lease);

    phone.index.resume_project_memory();
    assert!(!path.exists());
    assert!(phone.view(&view.project_key)?.state == ProjectMemoryState::Deleted);
    Ok(())
}

#[test]
fn a_damaged_registry_opens_nothing_isolated() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let folder = phone.projects.join("garden");
    let id = phone.session(&folder, &view.project_key, "sess-garden")?;
    phone.folder("notes")?;
    std::fs::write(
        harw_home::project_registry_path(&phone.home),
        "not a registry",
    )?;
    let index = &phone.index;

    assert!(index.row_with_isolated(&id)?.is_none());
    assert!(index.session_badge(&id).is_err());
    assert!(index.workdir(&id)?.is_none());
    for key in ["garden", "brand-new", view.project_key.as_str()] {
        assert!(index.resolve_project(key)?.is_none());
    }
    assert!(index.resolve_existing_project("garden")?.is_none());
    assert!(index.resolve_existing_project("notes")?.is_some());
    assert_eq!(phone.folders()?, 2);
    assert!(matches!(
        phone.view(&view.project_key),
        Err(HostError::Storage(_))
    ));
    for memory in [
        wire::ProjectMemoryChoice::Isolated,
        wire::ProjectMemoryChoice::Normal,
    ] {
        assert!(is_refused(
            &phone.create(&request("r2", "Second", memory), true)?,
            ProjectCreateRefusal::Unavailable
        ));
    }
    assert_eq!(phone.folders()?, 2);
    Ok(())
}

#[test]
fn a_key_of_the_registry_never_creates_a_folder() -> TestResult {
    let phone = Phone::new()?;
    let key = "orchard-0123456789ab";
    assert!(phone.index.resolve_project(key)?.is_none());
    assert_eq!(phone.folders()?, 0);
    phone.folder(key)?;
    assert!(phone.index.resolve_project(key)?.is_some());
    assert!(phone.index.resolve_project("brand-new")?.is_some());
    assert_eq!(phone.folders()?, 2);
    Ok(())
}

#[test]
fn hosted_assistants_are_refused_everywhere() -> TestResult {
    let phone = Phone::new()?;
    let view = phone.isolated("Garden")?;
    let instance = Some(AssistantInstanceId::parse("uia-other")?);
    let foreign = wire::ProjectMemoryTarget {
        instance_id: instance.clone(),
        ..target(&view.project_key)
    };
    assert!(matches!(
        phone.index.view(&foreign),
        Err(HostError::Denied(_))
    ));
    assert!(matches!(
        phone.index.sources(&foreign),
        Err(HostError::Denied(_))
    ));
    let update = wire::ProjectMemoryUpdateParams {
        target: foreign.clone(),
        ..update_params(&view, release(true), None)
    };
    assert!(is_unavailable(&phone.index.update(&update, true, &admit)?));
    let delete = wire::ProjectMemoryDeleteParams {
        target: foreign,
        ..deletion(&view, false)?
    };
    assert!(is_unavailable(&phone.index.delete(&delete, true, &admit)?));
    let create = wire::ProjectCreateParams {
        instance_id: instance,
        ..request("r2", "Orchard", wire::ProjectMemoryChoice::Isolated)
    };
    assert!(is_refused(
        &phone.create(&create, true)?,
        ProjectCreateRefusal::Unavailable
    ));
    assert!(phone.view(&view.project_key)? == view);
    assert_eq!(phone.folders()?, 1);
    Ok(())
}

#[test]
fn folder_names_are_always_valid_project_keys() {
    let long = "x".repeat(80);
    for name in ["My  Garden!", "--A--", "\u{5ead}", "\u{c4}pfel 7", &long] {
        assert!(is_safe_slug(&folder_slug(name)), "{name}");
    }
    assert_eq!(folder_slug("My  Garden!"), "my-garden");
    assert_ne!(folder_slug("\u{5ead}"), folder_slug("\u{82b1}"));
}

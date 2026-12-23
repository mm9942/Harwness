//! Tests of the registry, its policy, the eligibility check and the journaled
//! operations. [`World`] is shared with the tests of `project_memory`.

use super::eligibility::Search;
use super::operations::{begin_create_with, begin_relink_with};
use super::policy::{policy_mut, register_ordinary_with};
use super::*;
use crate::project_memory::protection;
use crate::test_support::{TestError, TestResult, ctx};
use crate::trust::{TrustStatus, project_trust_status, trust_project};

impl From<ProjectMemoryError> for TestError {
    fn from(error: ProjectMemoryError) -> Self {
        ctx("project memory")(error)
    }
}

/// A user directory with a harw home in it. It replaces the home directory of
/// the process, so the tests do not depend on `HOME`.
pub(crate) struct World {
    _dir: tempfile::TempDir,
    pub(crate) user: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) stops: Stops,
}

impl World {
    pub(crate) fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let user = std::fs::canonicalize(dir.path())?.join("user");
        let home = user.join(HOME_DIR_NAME);
        std::fs::create_dir_all(home.join("profiles/default"))?;
        std::fs::create_dir_all(home.join("profiles/work"))?;
        Ok(Self {
            _dir: dir,
            stops: Stops {
                user_home: Some(user.clone()),
                temp: temp_dir_canonical(),
            },
            user,
            home,
        })
    }

    pub(crate) fn folder(&self, relative: &str) -> TestResult<PathBuf> {
        let path = self.user.join(relative);
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }

    pub(crate) fn part_base(&self) -> PathBuf {
        self.home.join("profiles/default")
    }

    pub(crate) fn request(&self, folder: &Path, request_id: &str) -> TestResult<CreateIsolated> {
        Ok(CreateIsolated {
            folder: folder.to_path_buf(),
            name: "Garden".to_owned(),
            request_id: request_id.to_owned(),
            principal: principal()?,
            read_general: false,
            include_unknown_origin: false,
            read_projects: false,
            released: false,
            part_base: self.part_base(),
        })
    }

    pub(crate) fn begin(
        &self,
        request: &CreateIsolated,
        sessions: Vec<SessionLocation>,
    ) -> ProjectMemoryResult<ProjectRecord> {
        begin_create_with(
            &self.home,
            request,
            &SessionInventory::complete(sessions),
            &self.stops,
            MAX_SEARCH_ENTRIES,
        )
    }

    /// An active isolated project in `folder`.
    pub(crate) fn isolate(&self, folder: &Path) -> TestResult<ProjectRecord> {
        let request = self.request(folder, &project_key(folder))?;
        let record = self.begin(&request, Vec::new())?;
        let operation = open_operation(&record)?;
        prepare_create(&self.home, &record.id, &operation)?;
        Ok(activate_create(&self.home, &record.id, &operation)?)
    }

    pub(crate) fn relink(
        &self,
        record: &ProjectRecord,
        folder: &Path,
        sessions: Vec<SessionLocation>,
    ) -> ProjectMemoryResult<RelinkWork> {
        begin_relink_with(
            &self.home,
            &record.id,
            record.revision,
            folder,
            &SessionInventory::complete(sessions),
            &self.stops,
            MAX_SEARCH_ENTRIES,
        )
    }

    pub(crate) fn finish(&self, work: &RelinkWork) -> ProjectMemoryResult<ProjectRecord> {
        confirm_relink_sessions(&self.home, &work.project, &work.operation)?;
        finish_relink(&self.home, &work.project, &work.operation)
    }

    pub(crate) fn record(&self, id: &ProjectId) -> TestResult<ProjectRecord> {
        let registry = ProjectRegistry::load(&self.home)?.into_registry(&self.home);
        Ok(registry.existing(id)?.clone())
    }

    fn settings(&self, profile: &str, root: &Path) -> PathBuf {
        self.home
            .join("profiles")
            .join(profile)
            .join("projects")
            .join(project_key(root))
    }

    fn check(
        &self,
        folder: &Path,
        sessions: &SessionInventory,
        max: usize,
    ) -> ProjectMemoryResult<EligibleFolder> {
        let registry = ProjectRegistry::load(&self.home)?.into_registry(&self.home);
        Search {
            home: &self.home,
            stops: &self.stops,
            registry: &registry,
            sessions,
            own: None,
        }
        .check(folder, Some(max))
    }

    fn eligible(&self, folder: &Path) -> ProjectMemoryResult<EligibleFolder> {
        self.check(
            folder,
            &SessionInventory::complete(Vec::new()),
            MAX_SEARCH_ENTRIES,
        )
    }
}

pub(crate) fn principal() -> TestResult<UiaPrincipal> {
    Ok(UiaPrincipal::profile_root("default")?)
}

pub(crate) fn open_operation(record: &ProjectRecord) -> TestResult<OperationId> {
    match &record.pending {
        Some(
            PendingOperation::Create { operation, .. } | PendingOperation::Relink { operation, .. },
        ) => Ok(operation.clone()),
        None => Err(TestError::Missing("open operation")),
    }
}

pub(crate) fn failure<T>(result: ProjectMemoryResult<T>) -> TestResult<ProjectMemoryError> {
    match result {
        Ok(_) => Err(TestError::Missing("an error")),
        Err(error) => Ok(error),
    }
}

/// A repository that this module accepts, without running Git.
pub(crate) fn git_init(root: &Path) -> TestResult {
    let git = root.join(".git");
    for directory in ["objects", "refs"] {
        std::fs::create_dir_all(git.join(directory))?;
    }
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n")?;
    Ok(())
}

pub(crate) fn git_worktree(main: &Path, worktree: &Path, name: &str) -> TestResult {
    let data = main.join(".git/worktrees").join(name);
    std::fs::create_dir_all(&data)?;
    std::fs::create_dir_all(worktree)?;
    std::fs::write(data.join("commondir"), "../..\n")?;
    std::fs::write(
        data.join("gitdir"),
        format!("{}\n", worktree.join(".git").display()),
    )?;
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", data.display()),
    )?;
    Ok(())
}

pub(crate) fn session_in(folder: &Path) -> SessionLocation {
    SessionLocation {
        cwd: Some(folder.to_path_buf()),
        project_root: Some(folder.to_path_buf()),
        project_key: Some(project_key(folder)),
    }
}

/// A valid record whose folder does not exist.
fn synthetic(number: usize, released: bool) -> TestResult<ProjectRecord> {
    Ok(ProjectRecord {
        id: ProjectId::random()?,
        name: format!("Project {number}"),
        memory: ProjectMemoryMode::Isolated,
        canonical_root: PathBuf::from(format!("/synthetic/{number}")),
        owner_uid: u32::MAX,
        device: "1f".to_owned(),
        inode: "ffffffffffffffff".to_owned(),
        git_common_dir: None,
        included_roots: Vec::new(),
        former_roots: Vec::new(),
        revision: 1,
        created_by_request: None,
        request_digest: None,
        completed: None,
        pending: None,
        policies: vec![UiaPolicy {
            released,
            ..UiaPolicy::new(principal()?)
        }],
    })
}

fn store(world: &World, records: Vec<ProjectRecord>) -> TestResult {
    ProjectRegistry {
        path: project_registry_path(&world.home),
        records,
    }
    .save()?;
    Ok(())
}

fn known(error: &ProjectMemoryError, evidence: KnownEvidence, relation: KnownRelation) -> bool {
    matches!(
        error,
        ProjectMemoryError::IsolationRefused(IsolationRefusal::Known {
            evidence: found,
            relation: place,
            ..
        }) if *found == evidence && *place == relation
    )
}

// --- Store -----------------------------------------------------------------

#[test]
fn registry_round_trips_every_field_and_is_private() -> TestResult {
    let world = World::new()?;
    let source = synthetic(1, true)?;
    let mut full = synthetic(2, false)?;
    full.git_common_dir = Some(PathBuf::from("/synthetic/2/.git"));
    full.included_roots = vec![PathBuf::from("/synthetic/2/nested")];
    full.former_roots = vec![PathBuf::from("/synthetic/old")];
    full.created_by_request = Some("request-1".to_owned());
    full.request_digest = Some("d".repeat(64));
    full.completed = Some(OperationId::random()?);
    full.pending = Some(PendingOperation::Relink {
        operation: OperationId::random()?,
        sessions_done: true,
        settings_done: false,
        moved: vec![MovedRoot {
            from: PathBuf::from("/synthetic/old"),
            to: full.canonical_root.clone(),
        }],
    });
    full.policies = vec![
        UiaPolicy {
            read_general: true,
            include_unknown_origin: true,
            read_projects: true,
            release_epoch: 3,
            selected: vec![SelectedSource {
                project: source.id.clone(),
                epoch: 0,
            }],
            ..UiaPolicy::new(UiaPrincipal::local_definition("default", "mia")?)
        },
        UiaPolicy {
            part_state: PartState::Deleting,
            deletion: Some(PendingDelete {
                operation: OperationId::random()?,
                include_chats: true,
                teardown_done: false,
            }),
            ..UiaPolicy::new(UiaPrincipal::hosted("instance")?)
        },
    ];
    let records = vec![source, full];
    store(&world, records.clone())?;

    let RegistryState::Present(loaded) = ProjectRegistry::load(&world.home)? else {
        return Err(TestError::Missing("registry"));
    };
    assert_eq!(loaded.records(), records);
    let mode = std::fs::metadata(project_registry_path(&world.home))?
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let debug = format!("{loaded:?}");
    assert!(!debug.contains("request-1"));
    assert!(!debug.contains(records[0].id.as_str()));
    Ok(())
}

#[test]
fn registry_rejects_unsafe_and_malformed_files() -> TestResult {
    let world = World::new()?;
    let path = project_registry_path(&world.home);
    let damaged = |home: &Path| {
        matches!(
            ProjectRegistry::load(home),
            Err(ProjectMemoryError::RegistryDamaged { .. })
        )
    };
    assert_eq!(ProjectRegistry::load(&world.home)?, RegistryState::Missing);
    assert_eq!(
        ProjectRegistry::load(&world.home.join("missing"))?,
        RegistryState::Missing
    );

    store(&world, vec![synthetic(1, false)?])?;
    let good = std::fs::read_to_string(&path)?;
    assert!(!damaged(&world.home));

    std::fs::set_permissions(&path, Permissions::from_mode(0o640))?;
    assert!(damaged(&world.home), "group-readable");
    std::fs::set_permissions(&path, Permissions::from_mode(0o600))?;

    for (label, text) in [
        ("version", good.replace("version = 1", "version = 2")),
        ("unknown field", format!("extra = 1\n{good}")),
        ("no TOML", "version = ".to_owned()),
        ("relative root", good.replace("/synthetic/1", "synthetic/1")),
        ("parent component", good.replace("/synthetic/1", "/a/../b")),
        ("inode", good.replace("ffffffffffffffff", "FF")),
    ] {
        assert_ne!(text, good, "{label}");
        std::fs::write(&path, text)?;
        assert!(damaged(&world.home), "{label}");
    }

    std::fs::remove_file(&path)?;
    let target = world.user.join("elsewhere");
    std::fs::write(&target, &good)?;
    std::fs::set_permissions(&target, Permissions::from_mode(0o600))?;
    std::os::unix::fs::symlink(&target, &path)?;
    assert!(damaged(&world.home), "symbolic link");
    Ok(())
}

#[test]
fn a_damaged_registry_error_quotes_no_content() -> TestResult {
    let world = World::new()?;
    store(&world, vec![synthetic(1, false)?])?;
    let path = project_registry_path(&world.home);
    let text = std::fs::read_to_string(&path)?.replace("id = \"", "id = \"private-");
    std::fs::write(&path, text)?;
    let error = failure(ProjectRegistry::load(&world.home))?.to_string();
    assert!(!error.contains("private-"), "{error}");
    Ok(())
}

#[test]
fn a_missing_registry_with_part_directories_is_damaged() -> TestResult {
    let world = World::new()?;
    let parts = project_parts_dir(&world.home.join("profiles/work"));
    std::fs::create_dir_all(parts.join("not-a-part"))?;
    assert_eq!(ProjectRegistry::load(&world.home)?, RegistryState::Missing);
    std::fs::create_dir_all(parts.join("a".repeat(64)))?;
    assert!(matches!(
        failure(ProjectRegistry::load(&world.home))?,
        ProjectMemoryError::RegistryDamaged { .. }
    ));

    let hosted = World::new()?;
    let instance = hosted.folder("instance")?;
    std::fs::create_dir_all(project_parts_dir(&instance).join("b".repeat(64)))?;
    assert_eq!(ProjectRegistry::load(&hosted.home)?, RegistryState::Missing);
    assert!(ProjectRegistry::load_with_part_bases(&hosted.home, &[instance]).is_err());
    Ok(())
}

#[test]
fn limits_are_visible_errors() -> TestResult {
    let world = World::new()?;
    let mut registry = RegistryState::Missing.into_registry(&world.home);
    let isolated = synthetic(1, false)?;
    let mut ordinary = isolated.clone();
    ordinary.memory = ProjectMemoryMode::Ordinary;
    for _ in 0..MAX_ISOLATED {
        registry.insert(isolated.clone())?;
    }
    assert!(matches!(
        failure(registry.insert(isolated.clone()))?,
        ProjectMemoryError::LimitReached {
            limit: RegistryLimit::IsolatedProjects,
            max: MAX_ISOLATED
        }
    ));
    for _ in MAX_ISOLATED..MAX_RECORDS {
        registry.insert(ordinary.clone())?;
    }
    assert!(matches!(
        failure(registry.insert(ordinary))?,
        ProjectMemoryError::LimitReached {
            limit: RegistryLimit::Projects,
            ..
        }
    ));

    let mut record = isolated;
    for number in 1..MAX_POLICIES {
        policy_mut(&mut record, &UiaPrincipal::hosted(number.to_string())?)?;
    }
    assert!(matches!(
        failure(policy_mut(&mut record, &UiaPrincipal::hosted("last")?))?,
        ProjectMemoryError::LimitReached {
            limit: RegistryLimit::Policies,
            ..
        }
    ));
    record.revision = u64::try_from(i64::MAX).unwrap_or(u64::MAX);
    assert!(record.bump().is_err());
    Ok(())
}

#[test]
fn a_held_lock_is_reported_and_released() -> TestResult {
    let world = World::new()?;
    let held = lock(&world.home, LOCK_TIMEOUT)?;
    assert!(matches!(
        failure(lock(&world.home, Duration::from_millis(1)))?,
        ProjectMemoryError::RegistryBusy
    ));
    drop(held);
    lock(&world.home, Duration::from_millis(1))?;
    Ok(())
}

// --- Policy ----------------------------------------------------------------

#[test]
fn switches_start_off_and_change_only_at_the_seen_revision() -> TestResult {
    let world = World::new()?;
    let record = world.isolate(&world.folder("garden")?)?;
    let me = principal()?;
    let policy = record.effective_policy(&me);
    assert_eq!(policy, UiaPolicy::new(me.clone()));

    let general = PolicyChange {
        read_general: Some(true),
        include_unknown_origin: Some(true),
        ..PolicyChange::default()
    };
    assert!(general.widens(&policy));
    let changed = update_policy(&world.home, &record.id, &me, record.revision, general)?;
    assert_eq!(changed.revision, record.revision + 1);
    assert!(!general.widens(&changed.effective_policy(&me)));
    assert!(matches!(
        failure(update_policy(
            &world.home,
            &record.id,
            &me,
            record.revision,
            general
        ))?,
        ProjectMemoryError::RevisionConflict { .. }
    ));

    let off = PolicyChange {
        read_general: Some(false),
        ..PolicyChange::default()
    };
    assert!(!off.widens(&changed.effective_policy(&me)));
    let changed = update_policy(&world.home, &record.id, &me, changed.revision, off)?;
    assert!(!changed.effective_policy(&me).include_unknown_origin);
    let unknown_only = PolicyChange {
        include_unknown_origin: Some(true),
        ..PolicyChange::default()
    };
    assert!(matches!(
        failure(update_policy(
            &world.home,
            &record.id,
            &me,
            changed.revision,
            unknown_only
        ))?,
        ProjectMemoryError::InvalidPolicy
    ));

    // Another assistant has its own policy with everything off.
    let other = UiaPrincipal::profile_root("work")?;
    assert_eq!(changed.effective_policy(&other), UiaPolicy::new(other));
    Ok(())
}

#[test]
fn a_selection_belongs_to_one_release_of_one_assistant() -> TestResult {
    let world = World::new()?;
    let me = principal()?;
    let source = world.isolate(&world.folder("source")?)?;
    let reader = world.isolate(&world.folder("reader")?)?;
    let release = |released, revision| {
        update_policy(
            &world.home,
            &source.id,
            &me,
            revision,
            PolicyChange {
                released: Some(released),
                ..PolicyChange::default()
            },
        )
    };
    let select = |who: &UiaPrincipal, revision, project: &ProjectId| {
        select_source(&world.home, &reader.id, who, revision, project)
    };

    let unavailable = [
        failure(select(&me, reader.revision, &source.id))?,
        failure(select(&me, reader.revision, &ProjectId::random()?))?,
        failure(select(&me, reader.revision, &reader.id))?,
    ];
    let open = release(true, source.revision)?;
    let foreign = failure(select(
        &UiaPrincipal::profile_root("work")?,
        reader.revision,
        &source.id,
    ))?;
    for error in unavailable.iter().chain([&foreign]) {
        assert!(matches!(error, ProjectMemoryError::SourceUnavailable));
    }

    assert_eq!(released_sources(&world.home, &me)?.len(), 1);
    let selected = select(&me, reader.revision, &source.id)?;
    assert_eq!(selected.effective_policy(&me).selected[0].epoch, 0);
    let again = select(&me, selected.revision, &source.id)?;
    assert_eq!(again.revision, selected.revision, "nothing changed");

    let closed = release(false, open.revision)?;
    assert_eq!(closed.effective_policy(&me).release_epoch, 1);
    assert!(released_sources(&world.home, &me)?.is_empty());
    release(true, closed.revision)?;
    assert_eq!(
        world.record(&reader.id)?.effective_policy(&me).selected[0].epoch,
        0,
        "a new release does not revive the selection"
    );
    let refreshed = select(&me, selected.revision, &source.id)?;
    assert_eq!(refreshed.effective_policy(&me).selected[0].epoch, 1);
    let cleared = deselect_source(&world.home, &reader.id, &me, refreshed.revision, &source.id)?;
    assert!(cleared.effective_policy(&me).selected.is_empty());
    Ok(())
}

#[test]
fn a_project_selects_at_most_the_allowed_number_of_sources() -> TestResult {
    let world = World::new()?;
    let me = principal()?;
    let mut records = Vec::new();
    for number in 0..=MAX_SELECTED + 1 {
        records.push(synthetic(number, true)?);
    }
    store(&world, records.clone())?;
    let mut revision = records[0].revision;
    for source in &records[1..=MAX_SELECTED] {
        revision = select_source(&world.home, &records[0].id, &me, revision, &source.id)?.revision;
    }
    let last = &records[MAX_SELECTED + 1];
    assert!(matches!(
        failure(select_source(
            &world.home,
            &records[0].id,
            &me,
            revision,
            &last.id
        ))?,
        ProjectMemoryError::LimitReached {
            limit: RegistryLimit::SelectedSources,
            max: MAX_SELECTED
        }
    ));
    Ok(())
}

#[test]
fn ordinary_projects_are_registered_once_and_have_no_switches() -> TestResult {
    let world = World::new()?;
    let me = principal()?;
    let main = world.folder("main")?;
    git_init(&main)?;
    let worktree = world.user.join("worktree");
    git_worktree(&main, &worktree, "one")?;

    let record = register_ordinary(&world.home, &main, "Main")?;
    assert!(!record.is_isolated());
    assert_eq!(record, register_ordinary(&world.home, &main, "Other")?);
    assert_eq!(record, register_ordinary(&world.home, &worktree, "Tree")?);
    assert!(matches!(
        failure(update_policy(
            &world.home,
            &record.id,
            &me,
            record.revision,
            PolicyChange {
                read_projects: Some(true),
                ..PolicyChange::default()
            }
        ))?,
        ProjectMemoryError::NotIsolated
    ));
    assert!(matches!(
        failure(begin_delete(
            &world.home,
            &record.id,
            &me,
            record.revision,
            "Main",
            false
        ))?,
        ProjectMemoryError::NotIsolated
    ));

    let garden = world.folder("garden")?;
    let isolated = world.isolate(&garden)?;
    for folder in [garden.clone(), world.folder("garden/sub")?] {
        assert!(matches!(
            failure(register_ordinary(&world.home, &folder, "Garden"))?,
            ProjectMemoryError::FolderRefused { .. }
        ));
    }
    assert_eq!(world.record(&isolated.id)?, isolated);

    // An ordinary project may select a released one.
    let open = update_policy(
        &world.home,
        &isolated.id,
        &me,
        isolated.revision,
        PolicyChange {
            released: Some(true),
            ..PolicyChange::default()
        },
    )?;
    select_source(&world.home, &record.id, &me, record.revision, &open.id)?;
    Ok(())
}

#[test]
fn folders_of_an_isolated_project_never_get_an_ordinary_record() -> TestResult {
    let world = World::new()?;
    let garden = world.folder("garden")?;
    git_init(&garden)?;
    world.isolate(&garden)?;
    let worktree = world.user.join("worktree");
    git_worktree(&garden, &worktree, "later")?;

    let old = world.folder("old")?;
    let moved = world.isolate(&old)?;
    let new = world.user.join("new");
    std::fs::rename(&old, &new)?;

    let foreign = world.folder("foreign")?;
    marker::write(&foreign, &ProjectId::random()?)?;
    let broken = world.folder("broken")?;
    std::fs::write(broken.join(".git"), "no pointer\n")?;

    let register =
        |folder: &Path| register_ordinary_with(&world.home, folder, "Folder", &world.stops);
    let before = ProjectRegistry::load(&world.home)?;
    for folder in [&garden, &worktree, &new, &foreign, &broken] {
        let sub = folder.join("sub");
        std::fs::create_dir_all(&sub)?;
        for refused in [folder, &sub] {
            assert!(
                matches!(
                    failure(register(refused))?,
                    ProjectMemoryError::FolderRefused { .. }
                ),
                "{refused:?}"
            );
        }
    }
    assert_eq!(ProjectRegistry::load(&world.home)?, before);

    // The moved project can still be linked again.
    world.finish(&world.relink(&moved, &new, Vec::new())?)?;
    assert!(!register(&world.folder("plain/sub")?)?.is_isolated());
    Ok(())
}

// --- Eligibility -----------------------------------------------------------

#[test]
fn a_new_folder_and_a_fresh_clone_are_eligible() -> TestResult {
    let world = World::new()?;
    let plain = world.folder("plain/with/content")?;
    std::fs::write(plain.join("notes.txt"), "x")?;
    assert_eq!(world.eligible(&plain)?.root(), plain);

    let clone = world.folder("clone")?;
    git_init(&clone)?;
    let eligible = world.eligible(&clone)?;
    assert_eq!(eligible.git_common_dir, Some(clone.join(".git")));
    assert_eq!(eligible.project_key(), project_key(&clone));

    // A subfolder does not stand for the whole repository.
    let part = world.folder("clone/part")?;
    assert_eq!(world.eligible(&part)?.git_common_dir, None);
    // The phone keeps its projects inside the harw home.
    let phone = world.home.join("projects/phone");
    std::fs::create_dir_all(&phone)?;
    world.eligible(&phone)?;
    Ok(())
}

#[test]
fn shared_and_internal_folders_are_refused() -> TestResult {
    let world = World::new()?;
    for folder in [
        PathBuf::from("/"),
        world.user.clone(),
        world.home.clone(),
        world.home.join("profiles"),
        world.part_base(),
    ] {
        assert!(
            matches!(
                failure(world.eligible(&folder))?,
                ProjectMemoryError::FolderRefused { .. }
            ),
            "{folder:?}"
        );
    }
    let file = world.user.join("file");
    std::fs::write(&file, "x")?;
    assert!(world.eligible(&file).is_err());
    assert!(world.eligible(&world.user.join("missing")).is_err());
    Ok(())
}

#[test]
fn every_kind_of_trace_refuses_the_folder() -> TestResult {
    let world = World::new()?;
    let none = SessionInventory::complete(Vec::new());
    let check = |folder: &Path, sessions: &SessionInventory| {
        failure(world.check(folder, sessions, MAX_SEARCH_ENTRIES))
    };

    let registered = world.folder("registered")?;
    register_ordinary(&world.home, &registered, "Registered")?;
    assert!(known(
        &check(&registered, &none)?,
        KnownEvidence::Registry,
        KnownRelation::Folder
    ));

    let used = world.folder("used")?;
    std::fs::create_dir_all(used.join(HOME_DIR_NAME))?;
    assert!(known(
        &check(&used, &none)?,
        KnownEvidence::HarwnessDirectory,
        KnownRelation::Folder
    ));

    let session = world.folder("session")?;
    let sessions = SessionInventory::complete(vec![session_in(&session)]);
    assert!(known(
        &check(&session, &sessions)?,
        KnownEvidence::Session,
        KnownRelation::Folder
    ));
    let only_key = SessionInventory::complete(vec![SessionLocation {
        project_key: Some(project_key(&session)),
        ..SessionLocation::default()
    }]);
    assert!(known(
        &check(&session, &only_key)?,
        KnownEvidence::Session,
        KnownRelation::Folder
    ));

    let configured = world.folder("configured")?;
    std::fs::create_dir_all(world.settings("work", &configured))?;
    assert!(known(
        &check(&configured, &none)?,
        KnownEvidence::Settings,
        KnownRelation::Folder
    ));

    let trusted = world.folder("trusted")?;
    trust_project(&world.home, &trusted)?;
    assert!(known(
        &check(&trusted, &none)?,
        KnownEvidence::Trust,
        KnownRelation::Folder
    ));
    Ok(())
}

#[test]
fn traces_in_the_repository_below_and_above_refuse_the_folder() -> TestResult {
    let world = World::new()?;
    let main = world.folder("main")?;
    git_init(&main)?;
    let worktree = world.user.join("worktree");
    git_worktree(&main, &worktree, "one")?;
    world.eligible(&worktree)?;
    let sessions = SessionInventory::complete(vec![session_in(&main)]);
    assert!(known(
        &failure(world.check(&worktree, &sessions, MAX_SEARCH_ENTRIES))?,
        KnownEvidence::Session,
        KnownRelation::Repository
    ));

    let parent = world.folder("parent")?;
    let child = world.folder("parent/deep/child")?;
    std::fs::create_dir_all(child.join(HOME_DIR_NAME))?;
    assert!(known(
        &failure(world.eligible(&parent))?,
        KnownEvidence::HarwnessDirectory,
        KnownRelation::Below
    ));
    let inner = world.folder("parent/deep/child/inner")?;
    assert!(known(
        &failure(world.eligible(&inner))?,
        KnownEvidence::HarwnessDirectory,
        KnownRelation::Above
    ));
    // Neither project was changed.
    assert_eq!(ProjectRegistry::load(&world.home)?, RegistryState::Missing);
    Ok(())
}

#[test]
fn what_cannot_be_examined_refuses_the_folder() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("folder")?;
    for sessions in [
        SessionInventory::incomplete(),
        SessionInventory::complete(vec![SessionLocation {
            cwd: Some(PathBuf::from("relative")),
            ..SessionLocation::default()
        }]),
    ] {
        assert!(matches!(
            failure(world.check(&folder, &sessions, MAX_SEARCH_ENTRIES))?,
            ProjectMemoryError::IsolationRefused(IsolationRefusal::SessionsUnverified)
        ));
    }

    for name in ["a", "b", "c"] {
        std::fs::write(folder.join(name), "x")?;
    }
    let none = SessionInventory::complete(Vec::new());
    world.check(&folder, &none, 3)?;
    assert!(matches!(
        failure(world.check(&folder, &none, 2))?,
        ProjectMemoryError::IsolationRefused(IsolationRefusal::SearchLimit { max: 2 })
    ));

    let broken = world.folder("broken")?;
    std::fs::write(broken.join(".git"), "no pointer\n")?;
    assert!(matches!(
        failure(world.eligible(&broken))?,
        ProjectMemoryError::IsolationRefused(IsolationRefusal::RepositoryUnverified { .. })
    ));
    Ok(())
}

#[test]
fn links_and_sessions_in_shared_folders_do_not_count() -> TestResult {
    let world = World::new()?;
    let used = world.folder("used")?;
    std::fs::create_dir_all(used.join(HOME_DIR_NAME))?;
    let folder = world.folder("folder")?;
    std::os::unix::fs::symlink(&used, folder.join("link"))?;
    let sessions = SessionInventory::complete(vec![
        session_in(&world.user),
        session_in(&world.home),
        session_in(Path::new("/")),
    ]);
    world.check(&folder, &sessions, MAX_SEARCH_ENTRIES)?;
    Ok(())
}

// --- Create ----------------------------------------------------------------

#[test]
fn create_is_idempotent_and_locked_until_activated() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let mut request = world.request(&folder, "request-1")?;
    let record = world.begin(&request, Vec::new())?;
    assert_eq!(record, world.begin(&request, Vec::new())?);
    let operation = open_operation(&record)?;
    assert!(matches!(
        failure(activate_create(&world.home, &record.id, &operation))?,
        ProjectMemoryError::OperationPending
    ));
    assert!(matches!(
        failure(prepare_create(
            &world.home,
            &record.id,
            &OperationId::random()?
        ))?,
        ProjectMemoryError::OperationMismatch
    ));
    assert_eq!(pending_operations(&world.home)?.len(), 1);

    let layout = prepare_create(&world.home, &record.id, &operation)?;
    assert_eq!(layout, prepare_create(&world.home, &record.id, &operation)?);
    let part = record.part_id(&request.principal);
    assert_eq!(
        layout.root,
        project_parts_dir(&world.part_base()).join(part.as_str())
    );
    // Content before `part.v1` would count as a damaged part.
    assert_eq!(std::fs::read_dir(&layout.root)?.count(), 0);
    assert_eq!(marker::read(&folder), MarkerState::Names(record.id.clone()));
    assert_eq!(
        std::fs::read_to_string(folder.join(".gitignore"))?,
        ".harw/\n"
    );
    for profile in ["default", "work"] {
        assert_eq!(
            protection::named_project(&world.settings(profile, &folder)),
            Some(record.id.clone())
        );
    }

    let active = activate_create(&world.home, &record.id, &operation)?;
    assert_eq!(active.pending, None);
    assert_eq!(
        active,
        activate_create(&world.home, &record.id, &operation)?
    );
    assert!(pending_operations(&world.home)?.is_empty());

    // A late repetition finds the project even after its rights changed.
    let changed = update_policy(
        &world.home,
        &record.id,
        &request.principal,
        active.revision,
        PolicyChange {
            read_projects: Some(true),
            ..PolicyChange::default()
        },
    )?;
    assert_eq!(changed, world.begin(&request, Vec::new())?);
    request.released = true;
    assert!(matches!(
        failure(world.begin(&request, Vec::new()))?,
        ProjectMemoryError::RequestConflict
    ));
    assert!(matches!(
        failure(abort_create(&world.home, &record.id, &operation))?,
        ProjectMemoryError::OperationMismatch
    ));
    Ok(())
}

#[test]
fn an_aborted_create_leaves_a_new_folder() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    for prepared in [false, true] {
        let record = world.begin(&world.request(&folder, "request-1")?, Vec::new())?;
        let operation = open_operation(&record)?;
        if prepared {
            prepare_create(&world.home, &record.id, &operation)?;
        }
        abort_create(&world.home, &record.id, &operation)?;
        assert!(!folder.join(HOME_DIR_NAME).exists());
        assert!(!world.settings("work", &folder).exists());
        assert!(!project_parts_dir(&world.part_base()).exists());
        world.eligible(&folder)?;
    }
    Ok(())
}

#[test]
fn create_refuses_invalid_values_and_a_foreign_part_directory() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let base = world.request(&folder, "request-1")?;
    let refused = |request: CreateIsolated| world.begin(&request, Vec::new()).is_err();
    assert!(refused(CreateIsolated {
        name: String::new(),
        ..base.clone()
    }));
    assert!(refused(CreateIsolated {
        request_id: "with space".to_owned(),
        ..base.clone()
    }));
    assert!(refused(CreateIsolated {
        include_unknown_origin: true,
        ..base.clone()
    }));
    assert!(refused(CreateIsolated {
        part_base: world.home.join("profiles/work"),
        ..base
    }));
    assert_eq!(ProjectRegistry::load(&world.home)?, RegistryState::Missing);
    Ok(())
}

// --- Relink ----------------------------------------------------------------

#[test]
fn relink_moves_settings_removes_trust_and_can_resume() -> TestResult {
    let world = World::new()?;
    let old = world.folder("old")?;
    git_init(&old)?;
    let record = world.isolate(&old)?;
    let settings = world.settings("default", &old).join("settings.toml");
    let text = format!("# mine\n{}", std::fs::read_to_string(&settings)?);
    std::fs::write(&settings, &text)?;
    trust_project(&world.home, &old)?;

    let new = world.user.join("new");
    std::fs::rename(&old, &new)?;
    let sessions = vec![session_in(&old), session_in(&old.join("sub"))];
    let work = world.relink(&record, &new, sessions)?;
    assert_eq!(work.roots.len(), 1);
    assert_eq!(work.roots[0].old_key, project_key(&old));
    assert_eq!(work.roots[0].new_key, project_key(&new));
    let moved = work.rebase(&old.join("sub/file"));
    assert_eq!(moved, Some(new.join("sub/file")));
    assert_eq!(work.rebase(&new.join("sub")), None);
    assert_eq!(work.rebase(&world.user.join("older")), None);

    assert_eq!(
        pending_relink(&world.home, &record.id)?.as_ref(),
        Some(&work)
    );
    assert!(matches!(
        failure(finish_relink(&world.home, &record.id, &work.operation))?,
        ProjectMemoryError::OperationPending
    ));
    // A profile opened meanwhile must not create settings under the new key.
    assert!(protection::protect_profile(&world.home, "default")?.is_empty());
    assert!(!world.settings("default", &new).exists());

    let done = world.finish(&work)?;
    assert_eq!(done, world.finish(&work)?, "the last step can be repeated");
    assert_eq!(done.canonical_root, new);
    assert_eq!(done.git_common_dir, Some(new.join(".git")));
    assert_eq!(done.pending, None);
    assert!(!world.settings("default", &old).exists());
    assert_eq!(
        std::fs::read_to_string(world.settings("default", &new).join("settings.toml"))?,
        text
    );
    assert_eq!(
        project_trust_status(&world.home, &new)?,
        TrustStatus::Untrusted
    );
    assert!(
        crate::trust::TrustStore::load(&world.home)?
            .records()
            .is_empty()
    );
    assert_eq!(marker::read(&new), MarkerState::Names(record.id));
    Ok(())
}

#[test]
fn a_vanished_relink_target_can_be_replaced() -> TestResult {
    let world = World::new()?;
    let old = world.folder("old")?;
    let record = world.isolate(&old)?;
    let first = world.user.join("first");
    std::fs::rename(&old, &first)?;
    let stale = world.relink(&record, &first, Vec::new())?;
    let last = world.user.join("last");
    std::fs::rename(&first, &last)?;

    let current = world.record(&record.id)?;
    assert_eq!(current.revision, stale.revision);
    let work = world.relink(&current, &last, Vec::new())?;
    assert!(matches!(
        failure(confirm_relink_sessions(
            &world.home,
            &record.id,
            &stale.operation
        ))?,
        ProjectMemoryError::OperationMismatch
    ));
    // Sessions may have been rewritten for the first target or not at all.
    assert_eq!(work.rebase(&old.join("a")), Some(last.join("a")));
    assert_eq!(work.rebase(&first.join("a")), Some(last.join("a")));
    assert_eq!(world.finish(&work)?.canonical_root, last);
    assert!(world.settings("work", &last).exists());
    Ok(())
}

#[test]
fn relink_refuses_other_projects_and_overlapping_folders() -> TestResult {
    let world = World::new()?;
    let old = world.folder("area/old")?;
    let record = world.isolate(&old)?;
    let other = world.folder("other")?;
    world.isolate(&other)?;
    let used = world.folder("used")?;

    assert!(known(
        &failure(world.relink(&record, &other, Vec::new()))?,
        KnownEvidence::Registry,
        KnownRelation::Folder
    ));
    assert!(known(
        &failure(world.relink(&record, &used, vec![session_in(&used)]))?,
        KnownEvidence::Session,
        KnownRelation::Folder
    ));
    for folder in [world.folder("area/old/inner")?, world.folder("area")?] {
        assert!(matches!(
            failure(world.relink(&record, &folder, Vec::new()))?,
            ProjectMemoryError::FolderRefused { .. }
        ));
    }
    assert_eq!(world.record(&record.id)?, record);

    // A directory that was replaced in place is linked again as it is.
    std::fs::rename(&old, world.user.join("aside"))?;
    std::fs::create_dir(&old)?;
    let work = world.relink(&record, &old, Vec::new())?;
    assert!(work.roots.is_empty());
    let done = world.finish(&work)?;
    assert!(done.root_matches());
    Ok(())
}

#[test]
fn relink_keeps_assigned_folders_and_reports_conflicting_settings() -> TestResult {
    let world = World::new()?;
    let old = world.folder("old")?;
    let record = world.isolate(&old)?;
    let nested = world.folder("old/nested")?;
    std::fs::create_dir(nested.join(HOME_DIR_NAME))?;
    let record = resolve_nested(
        &world.home,
        &record.id,
        record.revision,
        &nested,
        NestedChoice::Belongs,
    )?;
    let new = world.user.join("new");
    std::fs::rename(&old, &new)?;
    let work = world.relink(&record, &new, Vec::new())?;
    assert_eq!(work.roots.len(), 2);

    let conflict = world.settings("work", &new);
    std::fs::create_dir_all(&conflict)?;
    std::fs::write(conflict.join("settings.toml"), "[memory]\nenabled = true\n")?;
    std::fs::write(
        world.settings("work", &old).join("notes"),
        "kept by the owner",
    )?;
    assert!(matches!(
        failure(world.finish(&work))?,
        ProjectMemoryError::SettingsConflict { .. }
    ));
    std::fs::remove_dir_all(&conflict)?;
    let done = world.finish(&work)?;
    assert_eq!(done.included_roots, vec![new.join("nested")]);
    assert!(world.settings("work", &new.join("nested")).exists());
    assert!(conflict.join("notes").exists());
    Ok(())
}

#[test]
fn a_nested_ordinary_project_does_not_block_a_relink() -> TestResult {
    let world = World::new()?;
    let garden = world.folder("garden")?;
    let record = world.isolate(&garden)?;
    let separate = world.folder("garden/separate")?;
    std::fs::create_dir(separate.join(HOME_DIR_NAME))?;
    let deep = world.folder("garden/separate/deep")?;
    let ordinary = resolve_nested(
        &world.home,
        &record.id,
        record.revision,
        &separate,
        NestedChoice::Ordinary,
    )?;
    std::fs::create_dir_all(world.settings("work", &separate))?;
    trust_project(&world.home, &separate)?;
    let sessions = || vec![session_in(&separate), session_in(&deep)];

    // Replaced in place.
    let aside = world.user.join("aside");
    std::fs::rename(&garden, &aside)?;
    std::fs::create_dir(&garden)?;
    std::fs::rename(aside.join("separate"), &separate)?;
    let done = world.finish(&world.relink(&record, &garden, sessions())?)?;
    assert!(done.root_matches());
    assert!(done.former_roots.is_empty());

    // Moved away and back.
    let away = world.user.join("away");
    std::fs::rename(&garden, &away)?;
    let done = world.finish(&world.relink(&done, &away, sessions())?)?;
    assert_eq!(done.former_roots, [garden.clone()]);
    std::fs::rename(&away, &garden)?;
    let done = world.finish(&world.relink(&done, &garden, sessions())?)?;
    assert_eq!(done.canonical_root, garden);
    assert_eq!(done.former_roots, [away]);

    assert_eq!(world.record(&ordinary.id)?, ordinary);
    assert!(world.settings("work", &separate).exists());
    assert_eq!(
        project_trust_status(&world.home, &separate)?,
        TrustStatus::Trusted
    );
    Ok(())
}

#[test]
fn other_projects_in_a_former_folder_still_block_the_return() -> TestResult {
    let world = World::new()?;
    let garden = world.folder("garden")?;
    let record = world.isolate(&garden)?;
    let away = world.user.join("away");
    std::fs::rename(&garden, &away)?;
    let done = world.finish(&world.relink(&record, &away, Vec::new())?)?;

    let used = world.folder("garden")?;
    assert!(known(
        &failure(world.relink(&done, &used, vec![session_in(&used)]))?,
        KnownEvidence::Session,
        KnownRelation::Folder
    ));
    world.isolate(&world.folder("garden/other")?)?;
    assert!(known(
        &failure(world.relink(&done, &garden, Vec::new()))?,
        KnownEvidence::Registry,
        KnownRelation::Below
    ));
    Ok(())
}

// --- Delete ----------------------------------------------------------------

#[test]
fn delete_empties_one_part_and_keeps_the_project_isolated() -> TestResult {
    let world = World::new()?;
    let me = principal()?;
    let record = world.isolate(&world.folder("garden")?)?;
    let part = project_parts_dir(&world.part_base()).join(record.part_id(&me).as_str());
    std::fs::create_dir(part.join("memories"))?;
    std::fs::write(part.join("memories/fact.md"), "x")?;
    std::fs::write(part.join("part.v1"), "state")?;
    std::fs::write(part.join("part.lock"), "")?;
    std::fs::write(part.join("input_history"), "x")?;
    let outside = world.folder("outside")?;
    std::fs::write(outside.join("keep"), "x")?;
    std::os::unix::fs::symlink(&outside, part.join("link"))?;

    let begin =
        |revision, name: &str| begin_delete(&world.home, &record.id, &me, revision, name, false);
    assert!(matches!(
        failure(begin(record.revision, "garden"))?,
        ProjectMemoryError::NameMismatch
    ));
    let operation = begin(record.revision, "Garden")?;
    let closing = world.record(&record.id)?;
    let policy = closing.effective_policy(&me);
    assert_eq!(policy.part_state, PartState::Deleting);
    assert_eq!(policy.release_epoch, 1);
    assert!(matches!(
        failure(begin(closing.revision, "Garden"))?,
        ProjectMemoryError::PartNotActive
    ));
    assert_eq!(pending_operations(&world.home)?.len(), 1);

    let finish = |base: &Path| finish_delete(&world.home, &record.id, &me, &operation, base);
    assert!(matches!(
        failure(finish(&world.part_base()))?,
        ProjectMemoryError::OperationPending
    ));
    confirm_part_teardown(&world.home, &record.id, &me, &operation)?;
    confirm_part_teardown(&world.home, &record.id, &me, &operation)?;
    assert!(finish(&world.home.join("profiles/work")).is_err());
    let deleted = finish(&world.part_base())?;
    assert_eq!(deleted, finish(&world.part_base())?);
    assert!(deleted.is_isolated());
    assert_eq!(deleted.effective_policy(&me).part_state, PartState::Deleted);
    let mut left: Vec<_> = std::fs::read_dir(&part)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    left.sort();
    assert_eq!(left, ["part.lock", "part.v1"]);
    assert!(outside.join("keep").exists());
    // Another assistant is not affected.
    let other = UiaPrincipal::profile_root("work")?;
    assert_eq!(
        deleted.effective_policy(&other).part_state,
        PartState::Active
    );

    let fresh = start_empty_part(&world.home, &record.id, &me, deleted.revision)?;
    let policy = fresh.effective_policy(&me);
    assert_eq!(policy.part_state, PartState::Active);
    assert_eq!(policy.release_epoch, 1);
    assert_eq!(policy.deletion, None);

    // A late repetition of the finished delete does not touch the new part.
    std::fs::write(part.join("fact.md"), "new")?;
    assert!(matches!(
        failure(finish(&world.part_base()))?,
        ProjectMemoryError::OperationMismatch
    ));
    assert!(part.join("fact.md").exists());
    Ok(())
}

#[test]
fn a_hosted_part_is_not_reported_deleted_from_another_directory() -> TestResult {
    let world = World::new()?;
    let hosted = UiaPrincipal::hosted("instance")?;
    let record = world.isolate(&world.folder("garden")?)?;
    let instance = world.folder("instance")?;
    let part = project_parts_dir(&instance).join(record.part_id(&hosted).as_str());
    std::fs::create_dir_all(part.join("memories"))?;
    let other = world.folder("other-instance")?;
    std::fs::create_dir(project_parts_dir(&other))?;

    let operation = begin_delete(
        &world.home,
        &record.id,
        &hosted,
        record.revision,
        "Garden",
        false,
    )?;
    confirm_part_teardown(&world.home, &record.id, &hosted, &operation)?;
    let finish = |base: &Path| finish_delete(&world.home, &record.id, &hosted, &operation, base);
    assert!(matches!(
        failure(finish(&other))?,
        ProjectMemoryError::FolderRefused { .. }
    ));
    assert_eq!(
        world
            .record(&record.id)?
            .effective_policy(&hosted)
            .part_state,
        PartState::Deleting
    );
    let deleted = finish(&instance)?;
    assert_eq!(
        deleted.effective_policy(&hosted).part_state,
        PartState::Deleted
    );
    assert!(!part.join("memories").exists());
    Ok(())
}

#[test]
fn the_delete_of_an_unused_hosted_part_ends_once_the_part_exists() -> TestResult {
    let world = World::new()?;
    let hosted = UiaPrincipal::hosted("instance")?;
    let record = world.isolate(&world.folder("garden")?)?;
    let instance = world.folder("instance")?;
    let operation = begin_delete(
        &world.home,
        &record.id,
        &hosted,
        record.revision,
        "Garden",
        false,
    )?;
    confirm_part_teardown(&world.home, &record.id, &hosted, &operation)?;
    let finish = || finish_delete(&world.home, &record.id, &hosted, &operation, &instance);
    assert!(matches!(
        failure(finish())?,
        ProjectMemoryError::FolderRefused { .. }
    ));
    assert_eq!(pending_operations(&world.home)?.len(), 1);

    let part = project_parts_dir(&instance).join(record.part_id(&hosted).as_str());
    std::fs::create_dir_all(part)?;
    let deleted = finish()?;
    assert_eq!(
        deleted.effective_policy(&hosted).part_state,
        PartState::Deleted
    );
    assert!(pending_operations(&world.home)?.is_empty());
    Ok(())
}

// --- Protection ------------------------------------------------------------

#[test]
fn protection_keeps_existing_settings() -> TestResult {
    let world = World::new()?;
    let id = ProjectId::random()?;
    let line = format!("isolated_project = \"{id}\"\n");
    for (name, before, after) in [
        ("empty", "", format!("[memory]\n{line}")),
        (
            "other section",
            "# note\n[a]\nb = 1",
            format!("# note\n[a]\nb = 1\n\n[memory]\n{line}"),
        ),
        (
            "section",
            "[memory] # mine\nenabled = false\n",
            format!("[memory] # mine\n{line}enabled = false\n"),
        ),
        (
            "text that looks like a section",
            "a = \"\"\"\n[memory]\n\"\"\"\n",
            format!("a = \"\"\"\n[memory]\n\"\"\"\n\n[memory]\n{line}"),
        ),
    ] {
        let root = world.folder(name)?;
        let directory = world.settings("default", &root);
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("settings.toml");
        std::fs::write(&path, before)?;
        protection::protect_root(&world.home, &root, &id)?;
        assert_eq!(std::fs::read_to_string(&path)?, after, "{name}");
        protection::protect_root(&world.home, &root, &id)?;
        assert_eq!(std::fs::read_to_string(&path)?, after, "{name} again");
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // An inline table can only be extended by writing the file anew.
    let inline = world.folder("inline")?;
    let directory = world.settings("default", &inline);
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("settings.toml");
    std::fs::write(&path, "memory = { enabled = false }\n")?;
    protection::protect_root(&world.home, &inline, &id)?;
    let table: toml::Table =
        toml::from_str(&std::fs::read_to_string(&path)?).map_err(ctx("settings stay valid"))?;
    let memory = table.get("memory").ok_or(TestError::Missing("memory"))?;
    assert_eq!(
        memory.get("enabled").and_then(toml::Value::as_bool),
        Some(false)
    );
    assert_eq!(protection::named_project(&directory), Some(id.clone()));

    for text in [
        "not toml".to_owned(),
        "memory = 1\n".to_owned(),
        format!("[memory]\nisolated_project = \"{}\"\n", "f".repeat(32)),
    ] {
        std::fs::write(&path, &text)?;
        assert!(matches!(
            failure(protection::protect_root(&world.home, &inline, &id))?,
            ProjectMemoryError::SettingsConflict { .. }
        ));
        assert_eq!(std::fs::read_to_string(&path)?, text);
    }
    Ok(())
}

#[test]
fn a_later_profile_and_a_later_worktree_are_protected() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    git_init(&folder)?;
    let record = world.isolate(&folder)?;
    let worktree = world.user.join("later");
    git_worktree(&folder, &worktree, "later")?;
    std::fs::create_dir_all(world.home.join("profiles/later"))?;

    let written = protection::protect_profile(&world.home, "later")?;
    assert_eq!(written.len(), 2);
    for root in [&folder, &worktree] {
        assert_eq!(
            protection::named_project(&world.settings("later", root)),
            Some(record.id.clone())
        );
    }
    assert!(protection::protect_profile(&world.home, "later")?.is_empty());
    Ok(())
}

#[test]
fn protecting_a_profile_without_isolated_projects_takes_no_lock() -> TestResult {
    let world = World::new()?;
    assert!(protection::protect_profile(&world.home, "default")?.is_empty());
    assert!(!world.home.join(LOCK_FILE).exists());

    std::fs::write(project_registry_path(&world.home), "damaged")?;
    assert!(protection::protect_profile(&world.home, "default")?.is_empty());
    assert!(!world.home.join(LOCK_FILE).exists());
    Ok(())
}

//! Tests of the resolution and of the context.

use super::*;
use crate::project::discover_project_with_home_stop;
use crate::project_registry::tests::{
    World, failure, git_init, git_worktree, open_operation, principal,
};
use crate::project_registry::{
    NestedChoice, PolicyChange, begin_delete, confirm_part_teardown, finish_delete, prepare_create,
    register_ordinary, resolve_nested, select_source, update_policy,
};
use crate::test_support::{TestError, TestResult};
use crate::trust::trust_project;

const NEW: SessionBinding = SessionBinding::New;

fn request(world: &World, cwd: &Path, session: SessionBinding) -> TestResult<MemoryRequest> {
    Ok(MemoryRequest {
        home: world.home.clone(),
        principal: principal()?,
        part_base: world.part_base(),
        cwd: cwd.to_path_buf(),
        project: discover_project_with_home_stop(cwd, &[], world.stops.user_home.as_deref())?,
        session,
    })
}

fn resolve(world: &World, cwd: &Path, session: SessionBinding) -> TestResult<ProjectMemoryContext> {
    Ok(resolve_with(&request(world, cwd, session)?, &world.stops)?)
}

fn state(world: &World, cwd: &Path) -> TestResult<ProjectMemoryState> {
    Ok(resolve(world, cwd, NEW)?.state())
}

fn own_directory(folder: &Path) -> TestResult {
    std::fs::create_dir_all(folder.join(crate::paths::HOME_DIR_NAME))?;
    Ok(())
}

fn change(
    world: &World,
    record: &ProjectRecord,
    change: PolicyChange,
) -> TestResult<ProjectRecord> {
    Ok(update_policy(
        &world.home,
        &record.id,
        &principal()?,
        record.revision,
        change,
    )?)
}

const RELEASE: PolicyChange = PolicyChange {
    read_general: None,
    include_unknown_origin: None,
    read_projects: None,
    released: Some(true),
};

#[test]
fn without_a_registry_a_folder_is_ordinary_unless_marked() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("plain")?;
    for session in [NEW, SessionBinding::Ordinary] {
        let context = resolve(&world, &folder, session)?;
        assert_eq!(context.state(), ProjectMemoryState::Ordinary);
        assert_eq!(context.write_root(), Some(folder.join(".harw").as_path()));
        assert_eq!(context.project(), None);
        assert_eq!(context.policy_revision(), None);
        assert_eq!(context.part_layout(), None);
        for origin in [
            EntryOrigin::General,
            EntryOrigin::Project(ProjectId::random()?),
            EntryOrigin::Unknown,
        ] {
            assert!(context.allows_origin(&origin));
        }
        context.recheck_with(&world.stops)?;
    }
    assert_eq!(
        resolve(&world, &folder, SessionBinding::Unverifiable)?.state(),
        ProjectMemoryState::Unavailable(UnavailableReason::SessionUnverifiable)
    );
    let part = PartId::derive(&ProjectId::random()?, &principal()?);
    assert_eq!(
        resolve(&world, &folder, SessionBinding::Part(part))?.state(),
        ProjectMemoryState::Unavailable(UnavailableReason::RegistryDamaged { marked: true })
    );

    // A marker without its registry, here also seen from a subfolder.
    marker::write(&folder, &ProjectId::random()?)?;
    let sub = world.folder("plain/sub")?;
    for cwd in [&folder, &sub] {
        let context = resolve(&world, cwd, NEW)?;
        assert_eq!(
            context.state(),
            ProjectMemoryState::Locked(LockReason::MarkerUnknown)
        );
        assert!(!context.allows_turn());
        assert_eq!(context.write_root(), None);
        assert!(!context.allows_origin(&EntryOrigin::General));
    }
    Ok(())
}

#[test]
fn an_isolated_project_writes_only_to_its_part() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let record = world.isolate(&folder)?;
    let part = record.part_id(&principal()?);
    let root = project_parts_dir(&world.part_base()).join(part.as_str());

    for session in [NEW, SessionBinding::Part(part.clone())] {
        let context = resolve(&world, &world.folder("garden/sub")?, session)?;
        assert_eq!(context.state(), ProjectMemoryState::Isolated);
        assert_eq!(context.project(), Some(&record.id));
        assert_eq!(context.project_root(), folder);
        assert_eq!(context.part(), Some(&part));
        assert_eq!(context.policy_revision(), Some(record.revision));
        assert_eq!(context.write_root(), Some(root.as_path()));
        assert_eq!(context.reads(), &ReadGrant::default());
        assert_eq!(context.project_home(), ProjectHome::for_part(root.clone()));
        let layout = context.part_layout().ok_or(TestError::Missing("layout"))?;
        assert_eq!(layout.root, root);
        assert_eq!(layout.state_file, root.join("part.v1"));
    }

    // Another assistant gets its own part without any rights.
    let mut other = request(&world, &folder, NEW)?;
    other.principal = UiaPrincipal::profile_root("work")?;
    assert!(
        resolve_with(&other, &world.stops).is_err(),
        "the directory of another profile is no storage for its parts"
    );
    other.part_base = world.home.join("profiles/work");
    let context = resolve_with(&other, &world.stops)?;
    assert_eq!(context.state(), ProjectMemoryState::Isolated);
    assert_ne!(context.part(), Some(&part));
    Ok(())
}

#[test]
fn exact_policy_pin_rejects_even_a_non_narrowing_revision_change() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("pinned")?;
    let record = world.isolate(&folder)?;
    let before = resolve(&world, &folder, NEW)?;
    before.recheck_pinned_policy_with(&world.stops)?;
    let narrowed = before.narrowed(&ReadGrant::default());
    narrowed.recheck_pinned_policy_with(&world.stops)?;
    // Publishing the part does not change this owner's old read rights, but
    // is a different policy revision. A prior literal/evidence grant dies.
    let changed = change(&world, &record, RELEASE)?;
    assert_ne!(record.revision, changed.revision);
    before.recheck_with(&world.stops)?;
    assert!(matches!(before.recheck_pinned_policy_with(&world.stops),
        Err(ProjectMemoryError::ContextChanged)));
    assert!(matches!(narrowed.recheck_pinned_policy_with(&world.stops),
        Err(ProjectMemoryError::ContextChanged)));
    let fresh = resolve(&world, &folder, NEW)?;
    assert_eq!(fresh.policy_revision(), Some(changed.revision));
    fresh.recheck_pinned_policy_with(&world.stops)?;
    let ordinary = world.folder("ordinary")?;
    assert!(matches!(resolve(&world, &ordinary, NEW)?.recheck_pinned_policy_with(&world.stops),
        Err(ProjectMemoryError::ContextChanged)));
    Ok(())
}

#[test]
fn a_new_home_context_uses_the_part_or_refuses() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let project = request(&world, &folder, NEW)?.project;
    let new =
        || crate::ResolvedHomeContext::new(&world.home, "default".to_owned(), project.clone());
    let pending = world.begin(&world.request(&folder, "request-1")?, Vec::new())?;
    let Err(error) = new() else {
        return Err(TestError::Missing("refusal while the project is created"));
    };
    let text = error.to_string();
    assert!(text.contains(&folder.display().to_string()), "{text}");
    assert!(!text.contains(pending.id.as_str()), "{text}");

    let operation = open_operation(&pending)?;
    prepare_create(&world.home, &pending.id, &operation)?;
    crate::project_registry::activate_create(&world.home, &pending.id, &operation)?;
    let context = new()?;
    assert_eq!(
        Some(context.project_home.dir.as_path()),
        context.memory.write_root()
    );
    context.project_home.ensure()?;
    assert!(!context.project_home.dir.join(".gitignore").exists());

    // Resolved for another project than the one that is bound.
    let other = request(&world, &world.folder("other")?, NEW)?.project;
    assert!(
        crate::ResolvedHomeContext::new_bound(
            &world.home,
            "default".to_owned(),
            other,
            context.memory
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn session_and_folder_must_agree_in_both_directions() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let record = world.isolate(&folder)?;
    let plain = world.folder("plain")?;
    let second = world.folder("second")?;
    world.isolate(&second)?;
    let bound = SessionBinding::Part(record.part_id(&principal()?));
    let mismatch = ProjectMemoryState::Unavailable(UnavailableReason::SessionFolderMismatch);

    for elsewhere in [&plain, &second] {
        let context = resolve(&world, elsewhere, bound.clone())?;
        assert_eq!(context.state(), mismatch);
        assert_eq!(context.project_root(), folder, "names the right folder");
        assert!(!context.allows_turn());
    }
    assert_eq!(
        resolve(&world, &folder, SessionBinding::Ordinary)?.state(),
        mismatch
    );
    let unknown = PartId::derive(&ProjectId::random()?, &principal()?);
    assert_eq!(
        resolve(&world, &folder, SessionBinding::Part(unknown))?.state(),
        ProjectMemoryState::Unavailable(UnavailableReason::BindingUnknown)
    );

    let mut gone = request(&world, &folder, bound)?;
    std::fs::rename(&folder, world.user.join("aside"))?;
    let context = resolve_with(&gone, &world.stops)?;
    assert_eq!(
        context.state(),
        ProjectMemoryState::Unavailable(UnavailableReason::FolderMissing)
    );
    assert_eq!(context.project_root(), folder);
    gone.session = NEW;
    assert!(!resolve_with(&gone, &world.stops)?.allows_turn());
    Ok(())
}

#[test]
fn moved_copied_and_replaced_folders_are_locked() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let record = world.isolate(&folder)?;
    let locked = ProjectMemoryState::Locked;

    // Copied: the copy is locked, the original keeps working.
    let copy = world.folder("copy")?;
    marker::write(&copy, &record.id)?;
    assert_eq!(state(&world, &copy)?, locked(LockReason::MarkerMismatch));
    assert_eq!(state(&world, &folder)?, ProjectMemoryState::Isolated);

    // `git clean` removes the marker. That proves nothing.
    std::fs::remove_dir_all(folder.join(".harw"))?;
    assert_eq!(state(&world, &folder)?, ProjectMemoryState::Isolated);
    marker::write(&folder, &ProjectId::random()?)?;
    assert_eq!(state(&world, &folder)?, locked(LockReason::MarkerMismatch));
    let file = folder.join(".harw/state/project-id");
    std::fs::write(&file, "damaged")?;
    assert_eq!(state(&world, &folder)?, locked(LockReason::MarkerUnknown));
    std::fs::remove_file(&file)?;
    marker::write(&folder, &record.id)?;

    // Moved: locked at the new place until it is linked, then the old copy is.
    let moved = world.user.join("moved");
    std::fs::rename(&folder, &moved)?;
    assert_eq!(state(&world, &moved)?, locked(LockReason::MarkerMismatch));
    std::fs::create_dir(&folder)?;
    assert_eq!(state(&world, &folder)?, locked(LockReason::RootReplaced));
    marker::write(&folder, &record.id)?;
    let work = world.relink(&record, &moved, Vec::new())?;
    assert_eq!(state(&world, &moved)?, locked(LockReason::OperationPending));
    world.finish(&work)?;
    assert_eq!(state(&world, &moved)?, ProjectMemoryState::Isolated);
    assert_eq!(state(&world, &folder)?, locked(LockReason::MarkerMismatch));
    Ok(())
}

#[test]
fn a_nested_folder_with_its_own_directory_waits_for_the_owner() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let record = world.isolate(&folder)?;
    let repository = world.folder("garden/repository")?;
    git_init(&repository)?;
    assert_eq!(state(&world, &repository)?, ProjectMemoryState::Isolated);

    let belongs = world.folder("garden/belongs")?;
    let separate = world.folder("garden/separate")?;
    let nested = ProjectMemoryState::Locked(LockReason::NestedRoot);
    for path in [&belongs, &separate] {
        own_directory(path)?;
        assert_eq!(state(&world, path)?, nested);
    }
    assert!(
        resolve_nested(
            &world.home,
            &record.id,
            record.revision,
            &repository,
            NestedChoice::Ordinary
        )
        .is_err(),
        "nothing to decide without a Harwness directory"
    );

    let record = resolve_nested(
        &world.home,
        &record.id,
        record.revision,
        &belongs,
        NestedChoice::Belongs,
    )?;
    assert_eq!(state(&world, &belongs)?, ProjectMemoryState::Isolated);
    let ordinary = resolve_nested(
        &world.home,
        &record.id,
        record.revision,
        &separate,
        NestedChoice::Ordinary,
    )?;
    assert!(!ordinary.is_isolated());

    // Discovery climbs to the project around it if there is no repository; the
    // nested project still writes to its own folder.
    let context = resolve(&world, &separate, NEW)?;
    assert_eq!(context.state(), ProjectMemoryState::Ordinary);
    assert_eq!(context.project(), Some(&ordinary.id));
    let mut from_above = request(&world, &separate, NEW)?;
    from_above.project.root.clone_from(&folder);
    let context = resolve_with(&from_above, &world.stops)?;
    assert_eq!(context.state(), ProjectMemoryState::Ordinary);
    assert_eq!(context.write_root(), Some(separate.join(".harw").as_path()));
    assert_eq!(context.project_home().dir, separate.join(".harw"));
    Ok(())
}

#[test]
fn later_worktrees_share_the_project_and_broken_git_data_locks() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    git_init(&folder)?;
    world.isolate(&folder)?;
    let worktree = world.user.join("worktree");
    git_worktree(&folder, &worktree, "later")?;
    let context = resolve(&world, &worktree, NEW)?;
    assert_eq!(context.state(), ProjectMemoryState::Isolated);
    assert_eq!(context.project_root(), folder);

    // Another repository, a submodule of it, and a plain folder stay ordinary.
    let other = world.folder("other")?;
    git_init(&other)?;
    let module = world.folder("other/module")?;
    let module_data = other.join(".git/modules/module");
    std::fs::create_dir_all(&module_data)?;
    std::fs::write(module.join(".git"), "gitdir: ../.git/modules/module\n")?;
    assert_eq!(common_dir(&module), Ok(Some(module_data)));
    for path in [&other, &module, &world.folder("plain")?] {
        assert_eq!(state(&world, path)?, ProjectMemoryState::Ordinary);
    }

    std::fs::write(worktree.join(".git"), "gitdir: missing\n")?;
    assert_eq!(
        state(&world, &worktree)?,
        ProjectMemoryState::Locked(LockReason::GitUnverifiable)
    );
    Ok(())
}

#[test]
fn broken_git_data_does_not_matter_without_isolated_repositories() -> TestResult {
    let world = World::new()?;
    world.isolate(&world.folder("garden")?)?;
    let broken = world.folder("broken")?;
    std::fs::write(broken.join(".git"), "gitdir: missing\n")?;
    assert_eq!(state(&world, &broken)?, ProjectMemoryState::Ordinary);
    Ok(())
}

#[test]
fn a_registered_ordinary_project_only_gains_an_identity() -> TestResult {
    let world = World::new()?;
    let main = world.folder("main")?;
    git_init(&main)?;
    let record = register_ordinary(&world.home, &main, "Main")?;
    let worktree = world.user.join("worktree");
    git_worktree(&main, &worktree, "one")?;
    for folder in [&main, &worktree] {
        let context = resolve(&world, folder, SessionBinding::Ordinary)?;
        assert_eq!(context.state(), ProjectMemoryState::Ordinary);
        assert_eq!(context.project(), Some(&record.id));
        assert_eq!(context.write_root(), Some(folder.join(".harw").as_path()));
    }
    // A project below a registered folder is a project of its own.
    let module = world.folder("main/module")?;
    git_init(&module)?;
    assert_eq!(resolve(&world, &module, NEW)?.project(), None);
    Ok(())
}

#[test]
fn a_damaged_registry_only_allows_unmarked_folders_without_memory() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let record = world.isolate(&folder)?;
    let plain = world.folder("plain")?;
    std::fs::write(crate::paths::project_registry_path(&world.home), "damaged")?;

    let context = resolve(&world, &plain, SessionBinding::Ordinary)?;
    assert_eq!(
        context.state(),
        ProjectMemoryState::Unavailable(UnavailableReason::RegistryDamaged { marked: false })
    );
    assert!(context.allows_turn());
    assert_eq!(context.write_root(), None);
    assert_eq!(context.reads(), &ReadGrant::default());
    assert_eq!(context.project_home().dir, plain.join(".harw"));

    let marked =
        ProjectMemoryState::Unavailable(UnavailableReason::RegistryDamaged { marked: true });
    assert_eq!(state(&world, &folder)?, marked);
    let bound = SessionBinding::Part(record.part_id(&principal()?));
    assert_eq!(resolve(&world, &plain, bound)?.state(), marked);
    assert!(trusted_ordinary_roots_with(&world.home, &world.stops).is_err());

    // Removing the file does not turn isolated projects into ordinary ones.
    std::fs::remove_file(crate::paths::project_registry_path(&world.home))?;
    assert_eq!(state(&world, &folder)?, marked);
    Ok(())
}

#[test]
fn sources_need_the_switch_the_selection_and_the_current_release() -> TestResult {
    let world = World::new()?;
    let me = principal()?;
    let folder = world.folder("reader")?;
    let reader = world.isolate(&folder)?;
    let source = change(&world, &world.isolate(&world.folder("source")?)?, RELEASE)?;
    let reader = select_source(&world.home, &reader.id, &me, reader.revision, &source.id)?;
    let context = resolve(&world, &folder, NEW)?;
    assert!(context.reads().sources.is_empty(), "the switch is off");
    assert!(context.unavailable_sources().is_empty());

    change(
        &world,
        &reader,
        PolicyChange {
            read_projects: Some(true),
            ..PolicyChange::default()
        },
    )?;
    let open = resolve(&world, &folder, NEW)?;
    let [released] = open.reads().sources.as_slice() else {
        return Err(TestError::Missing("one source"));
    };
    assert_eq!(released.project, source.id);
    assert_eq!(released.part, source.part_id(&me));
    assert!(released.root.is_dir());
    open.recheck_with(&world.stops)?;

    // Ending and repeating the release must not revive the selection.
    let ended = change(
        &world,
        &source,
        PolicyChange {
            released: Some(false),
            ..PolicyChange::default()
        },
    )?;
    assert!(matches!(
        failure(open.recheck_with(&world.stops))?,
        ProjectMemoryError::ContextChanged
    ));
    change(&world, &ended, RELEASE)?;
    let context = resolve(&world, &folder, NEW)?;
    assert!(context.reads().sources.is_empty());
    assert_eq!(context.unavailable_sources(), [source.id]);

    // A child that never got the source is not affected.
    open.narrowed(&ReadGrant {
        project_entries: true,
        ..ReadGrant::default()
    })
    .recheck_with(&world.stops)?;
    Ok(())
}

#[test]
fn origins_follow_the_switches_and_narrowing_never_widens() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let mut record = world.isolate(&folder)?;
    let project = EntryOrigin::Project(ProjectId::random()?);
    let mut allowed = Vec::new();
    for step in [
        PolicyChange::default(),
        PolicyChange {
            read_general: Some(true),
            ..PolicyChange::default()
        },
        PolicyChange {
            include_unknown_origin: Some(true),
            ..PolicyChange::default()
        },
        PolicyChange {
            read_general: Some(false),
            read_projects: Some(true),
            ..PolicyChange::default()
        },
    ] {
        record = change(&world, &record, step)?;
        let context = resolve(&world, &folder, NEW)?;
        allowed.push([
            context.allows_origin(&EntryOrigin::General),
            context.allows_origin(&EntryOrigin::Unknown),
            context.allows_origin(&project),
        ]);
        let everything = ReadGrant {
            general: true,
            include_unknown_origin: true,
            project_entries: true,
            sources: vec![ReleasedSource {
                project: record.id.clone(),
                part: record.part_id(&principal()?),
                epoch: 0,
                root: folder.clone(),
            }],
        };
        assert_eq!(context.narrowed(&everything).reads(), context.reads());
        assert_eq!(
            context.narrowed(&ReadGrant::default()).reads(),
            &ReadGrant::default()
        );
    }
    assert_eq!(
        allowed,
        [
            [false, false, false],
            [true, false, false],
            [true, true, false],
            [false, false, true],
        ]
    );
    Ok(())
}

#[test]
fn a_deleted_part_is_unavailable_but_stays_isolated() -> TestResult {
    let world = World::new()?;
    let me = principal()?;
    let folder = world.folder("garden")?;
    let record = world.isolate(&folder)?;
    let before = resolve(&world, &folder, NEW)?;
    let operation = begin_delete(
        &world.home,
        &record.id,
        &me,
        record.revision,
        &record.name,
        true,
    )?;
    assert_eq!(
        state(&world, &folder)?,
        ProjectMemoryState::Unavailable(UnavailableReason::PartDeleting)
    );
    assert!(before.recheck_with(&world.stops).is_err());
    confirm_part_teardown(&world.home, &record.id, &me, &operation)?;
    finish_delete(&world.home, &record.id, &me, &operation, &world.part_base())?;
    assert_eq!(
        state(&world, &folder)?,
        ProjectMemoryState::Unavailable(UnavailableReason::PartDeleted)
    );
    Ok(())
}

#[test]
fn only_trusted_ordinary_folders_are_listed() -> TestResult {
    let world = World::new()?;
    let isolated = world.folder("garden")?;
    world.isolate(&isolated)?;
    let trusted = world.folder("trusted")?;
    let changed = world.folder("changed")?;
    world.folder("untrusted")?;
    for folder in [&isolated, &trusted, &changed] {
        trust_project(&world.home, folder)?;
    }
    own_directory(&changed)?;
    std::fs::write(changed.join(".harw/config.toml"), "# new\n")?;
    assert_eq!(
        trusted_ordinary_roots_with(&world.home, &world.stops)?,
        [trusted]
    );
    Ok(())
}

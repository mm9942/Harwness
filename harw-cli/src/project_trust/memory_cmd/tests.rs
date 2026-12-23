//! Tests für `harw project new` und `harw project memory`. Rückfragen kommen als
//! Funktion herein; [`never`] macht eine unerwartete Frage zum Fehler.

use clap::Parser as _;
use harw_home::project_registry::{
    CreateIsolated, begin_create, begin_delete, begin_relink, pending_relink,
};
use harw_memory::{Fact, FactScope, FactStore, FactType};
use harw_session_store::{
    HolderKind, RecordKind, SessionLease, TranscriptRecord, TranscriptStore, meta,
};
use harw_types::{SessionId, ThreadRef};

use super::texts::SOURCE_UNAVAILABLE;
use super::*;
use crate::cli::values::OnOff;
use crate::cli::{Cli, Command, ProjectAction, ProjectFolderChoice};
use crate::runtime_entry::memory_fixture::{World, part_name, tree};
use crate::test_support::{TestError, TestResult, ctx, some_or};

fn never(question: &str) -> Result<String, String> {
    Err(format!("unerwartete Frage: {question}"))
}

fn yes(_: &str) -> Result<String, String> {
    Ok("ja".to_owned())
}

fn no(_: &str) -> Result<String, String> {
    Ok(String::new())
}

fn unavailable(_: &str) -> Result<String, String> {
    Err(NO_TERMINAL.to_owned())
}

fn garden(_: &str) -> Result<String, String> {
    Ok("garden".to_owned())
}

fn request(folder: &Path, own_memory: bool) -> NewProject {
    NewProject {
        path: Some(folder.to_path_buf()),
        name: None,
        own_memory,
        read_general: false,
        read_projects: false,
        release: false,
    }
}

fn ok(result: Result<String, String>) -> TestResult<String> {
    result.map_err(TestError::Unexpected)
}

fn refused(result: Result<String, String>) -> TestResult<String> {
    match result {
        Ok(text) => Err(TestError::Unexpected(format!("nicht abgelehnt: {text}"))),
        Err(text) => Ok(text),
    }
}

/// Ein neues Projekt mit eigenem Gedächtnis, wie es der Befehl anlegt.
fn isolated(world: &World, name: &str) -> TestResult<PathBuf> {
    let folder = world.folder(name)?;
    ok(create(&world.home, request(&folder, true), &mut never))?;
    Ok(folder)
}

fn named(folder: &Path) -> Option<String> {
    Some(folder.display().to_string())
}

fn show(world: &World, folder: &Path) -> TestResult<String> {
    let project = named(folder);
    ok(run(
        &world.home,
        ProjectMemoryAction::Show { project },
        &mut never,
    ))
}

fn release_action(folder: &Path, state: OnOff) -> ProjectMemoryAction {
    ProjectMemoryAction::Release {
        state,
        project: named(folder),
    }
}

fn select_action(folder: &Path, source: &str) -> ProjectMemoryAction {
    ProjectMemoryAction::Select {
        source: Some(source.to_owned()),
        remove: false,
        project: named(folder),
    }
}

fn relink_action(folder: &Path) -> ProjectMemoryAction {
    ProjectMemoryAction::Relink {
        path: Some(folder.to_path_buf()),
        project: None,
        folder_is: ProjectFolderChoice::Moved,
    }
}

fn delete_action(folder: &Path, with_chats: bool) -> ProjectMemoryAction {
    ProjectMemoryAction::Delete {
        project: named(folder),
        with_chats,
    }
}

fn general_action(folder: &Path, state: OnOff) -> ProjectMemoryAction {
    ProjectMemoryAction::Set {
        project: named(folder),
        read_general: Some(state),
        include_unknown_origin: None,
        read_projects: None,
    }
}

fn registry_bytes(world: &World) -> TestResult<Vec<u8>> {
    std::fs::read(harw_home::project_registry_path(&world.home)).map_err(ctx("read registry"))
}

fn record(world: &World, folder: &Path) -> TestResult<ProjectRecord> {
    let registry = load_registry(&world.home).map_err(TestError::Unexpected)?;
    let registry = some_or(registry, "registry")?;
    let found = registry
        .records()
        .iter()
        .find(|record| record.canonical_root == folder)
        .cloned();
    some_or(found, "project record")
}

fn state_of(world: &World, folder: &Path) -> TestResult<ProjectMemoryState> {
    let place = Place::open(&world.home, folder).map_err(TestError::Unexpected)?;
    let context = place.resolve(folder).map_err(TestError::Unexpected)?;
    Ok(context.state())
}

fn part_dir(world: &World, folder: &Path) -> TestResult<PathBuf> {
    let place = Place::open(&world.home, folder).map_err(TestError::Unexpected)?;
    let part = record(world, folder)?.part_id(&place.principal);
    Ok(harw_home::project_parts_dir(&place.part_base).join(part.as_str()))
}

fn transcript(world: &World, id: &SessionId) -> TestResult<PathBuf> {
    TranscriptStore::new(&world.sessions()?)
        .transcript_path(id)
        .map_err(ctx("transcript path"))
}

#[test]
fn the_grammar_covers_every_action() -> TestResult {
    for line in [
        "harw project new",
        "harw project new garden --name Garten --own-memory --read-general --read-projects --release",
        "harw project memory show",
        "harw project memory show --project Garten",
        "harw project memory set --read-general on --include-unknown-origin off --read-projects on",
        "harw project memory select",
        "harw project memory select Garten --remove",
        "harw project memory release on",
        "harw project memory relink garden --project Garten --as part-of",
        "harw project memory relink --as separate",
        "harw project memory delete --with-chats",
    ] {
        Cli::try_parse_from(line.split(' ')).map_err(ctx("known command"))?;
    }
    for line in [
        "harw project new --read-general",
        "harw project new --release",
        "harw project memory release",
        "harw project memory select --remove",
        "harw project memory delete --yes",
    ] {
        assert!(Cli::try_parse_from(line.split(' ')).is_err(), "{line}");
    }
    let cli = Cli::try_parse_from(["harw", "project", "memory", "relink"])
        .map_err(ctx("relink parses"))?;
    let Some(Command::Project {
        action:
            ProjectAction::Memory {
                action: ProjectMemoryAction::Relink { folder_is, .. },
            },
    }) = cli.command
    else {
        return Err(TestError::Missing("relink action"));
    };
    assert_eq!(folder_is, ProjectFolderChoice::Moved);
    Ok(())
}

#[test]
fn a_new_project_uses_the_normal_memory_by_default() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;

    let text = ok(create(&world.home, request(&folder, false), &mut never))?;

    assert!(text.contains("normale Gedächtnis"), "{text}");
    assert!(!record(&world, &folder)?.is_isolated());
    assert!(!harw_home::project_parts_dir(&world.profile_dir()).exists());
    let before = registry_bytes(&world)?;
    let mut again = request(&folder, false);
    again.name = Some("Anders".to_owned());
    let text = ok(create(&world.home, again, &mut never))?;
    assert!(text.contains("„garden“ ist bereits bekannt"), "{text}");
    assert_eq!(registry_bytes(&world)?, before);
    Ok(())
}

#[test]
fn own_memory_starts_empty_with_every_switch_off() -> TestResult {
    let world = World::new()?;
    let folder = isolated(&world, "garden")?;

    let part = part_dir(&world, &folder)?;
    assert!(part.join("part.v1").is_file());
    assert_eq!(state_of(&world, &folder)?, ProjectMemoryState::Isolated);
    // Der Teil gehört der UIA, die auch der Chat benutzt.
    let memory = world.memory(&folder)?;
    assert!(memory.is_isolated());
    assert!(part.ends_with(part_name(&memory)?));
    let text = show(&world, &folder)?;
    assert_eq!(text.matches(": nein").count(), 4, "{text}");
    assert!(!text.contains(&part_name(&memory)?), "{text}");
    Ok(())
}

#[test]
fn own_memory_is_refused_around_and_inside_known_projects() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("outer/inner")?;
    world.session(&folder, "inner-1")?;
    let before = registry_bytes(&world)?;

    for candidate in [
        folder.clone(),
        world.folder("outer")?,
        world.folder("outer/inner/below")?,
    ] {
        let text = refused(create(&world.home, request(&candidate, true), &mut never))?;
        assert!(text.contains(&folder.display().to_string()), "{text}");
        assert!(text.contains("ohne --own-memory"), "{text}");
    }
    // Ein nur dafür angelegter Ordner verschwindet wieder.
    let missing = folder.join("new");
    refused(create(&world.home, request(&missing, true), &mut never))?;
    assert!(!missing.exists());
    assert_eq!(registry_bytes(&world)?, before);
    Ok(())
}

#[test]
fn an_unreadable_chat_prevents_isolation() -> TestResult {
    let world = World::new()?;
    let id = world.session(&world.folder("used")?, "used-1")?;
    std::fs::write(meta::meta_path(&world.sessions()?, &id), "{ broken")
        .map_err(ctx("break sidecar"))?;
    let folder = world.folder("garden")?;

    let text = refused(create(&world.home, request(&folder, true), &mut never))?;

    assert!(text.contains("nicht alle gespeicherten Chats"), "{text}");
    assert_eq!(state_of(&world, &folder)?, ProjectMemoryState::Ordinary);
    Ok(())
}

#[test]
fn widening_needs_consent_and_narrowing_does_not() -> TestResult {
    let world = World::new()?;
    let folder = isolated(&world, "garden")?;
    let before = registry_bytes(&world)?;
    let other = world.folder("orchard")?;

    for mut ask in [no, unavailable] {
        let mut wide = request(&other, true);
        wide.release = true;
        refused(create(&world.home, wide, &mut ask))?;
        refused(run(
            &world.home,
            general_action(&folder, OnOff::On),
            &mut ask,
        ))?;
        refused(run(
            &world.home,
            release_action(&folder, OnOff::On),
            &mut ask,
        ))?;
    }
    assert_eq!(registry_bytes(&world)?, before);

    ok(run(
        &world.home,
        release_action(&folder, OnOff::On),
        &mut yes,
    ))?;
    ok(run(
        &world.home,
        release_action(&folder, OnOff::Off),
        &mut never,
    ))?;
    ok(run(
        &world.home,
        general_action(&folder, OnOff::Off),
        &mut never,
    ))?;
    Ok(())
}

#[test]
fn entries_of_unknown_origin_need_an_answer_of_their_own() -> TestResult {
    let world = World::new()?;
    let folder = isolated(&world, "garden")?;
    let count = |world: &World| {
        some_or(
            settings::unknown_entries(&world.profile_dir()),
            "number of entries",
        )
    };
    let before = count(&world)?;
    FactStore::open(world.profile_dir().join("memories"), FactScope::Global)
        .and_then(|store| {
            store.write(&Fact {
                name: "old-note".to_owned(),
                description: "tomato".to_owned(),
                fact_type: FactType::Decision,
                scope: FactScope::Global,
                created: time::OffsetDateTime::UNIX_EPOCH,
                updated: time::OffsetDateTime::UNIX_EPOCH,
                confidence: 1.0,
                sources: Vec::new(),
                tags: Vec::new(),
                body: "Tomaten gießen".to_owned(),
            })
        })
        .map_err(ctx("write old fact"))?;
    assert_eq!(count(&world)?, before + 1);

    let mut questions = Vec::new();
    ok(run(
        &world.home,
        general_action(&folder, OnOff::On),
        &mut |question: &str| {
            questions.push(question.to_owned());
            Ok(if questions.len() == 1 { "ja" } else { "nein" }.to_owned())
        },
    ))?;

    assert_eq!(questions.len(), 2);
    let stated = format!("unbekannter Herkunft: {}", before + 1);
    assert!(questions[0].contains(&stated), "{}", questions[0]);
    let text = show(&world, &folder)?;
    assert!(
        text.contains("Darf allgemeines Gedächtnis lesen: ja"),
        "{text}"
    );
    assert!(
        text.contains("Ältere Einträge unbekannter Herkunft: nein"),
        "{text}"
    );
    Ok(())
}

#[test]
fn an_ordinary_project_shows_neither_switches_nor_release() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("notes")?;

    let text = show(&world, &folder)?;

    assert!(text.contains("noch nicht registriert"), "{text}");
    assert!(text.contains("Gedächtnis: normales"), "{text}");
    assert!(!text.contains("Darf "), "{text}");
    assert!(!text.contains("Freigabe"), "{text}");
    assert!(!harw_home::project_registry_path(&world.home).exists());
    refused(run(
        &world.home,
        release_action(&folder, OnOff::On),
        &mut yes,
    ))?;
    Ok(())
}

#[test]
fn an_unavailable_source_is_never_explained() -> TestResult {
    let world = World::new()?;
    let garden = isolated(&world, "garden")?;
    let reader = world.folder("notes")?;
    ok(create(&world.home, request(&reader, false), &mut never))?;

    for source in ["garden", "gibt-es-nicht"] {
        let text = refused(run(&world.home, select_action(&reader, source), &mut never))?;
        assert_eq!(text, SOURCE_UNAVAILABLE);
    }
    ok(run(
        &world.home,
        release_action(&garden, OnOff::On),
        &mut yes,
    ))?;
    ok(run(&world.home, select_action(&reader, "garden"), &mut yes))?;
    assert!(show(&world, &reader)?.contains("garden ("));

    ok(run(
        &world.home,
        release_action(&garden, OnOff::Off),
        &mut never,
    ))?;
    let text = show(&world, &reader)?;
    assert!(text.contains(": nicht verfügbar"), "{text}");
    assert!(!text.contains("garden"), "{text}");
    Ok(())
}

#[test]
fn a_moved_project_keeps_its_memory_and_chats() -> TestResult {
    let world = World::new()?;
    let old = isolated(&world, "garden")?;
    let id = world.session(&old, "garden-1")?;
    let sessions = world.sessions()?;
    let key = harw_home::project_key(&old);
    meta::set_project(
        &sessions,
        &id,
        Some(&old.join("src")),
        Some(&old),
        Some(&key),
    )
    .map_err(ctx("tag session"))?;
    let new = old.with_file_name("orchard");
    std::fs::rename(&old, &new).map_err(ctx("move project"))?;

    refused(run(&world.home, relink_action(&new), &mut no))?;
    ok(run(&world.home, relink_action(&new), &mut yes))?;

    assert_eq!(state_of(&world, &new)?, ProjectMemoryState::Isolated);
    let found = meta::load(&sessions, &id).map_err(ctx("load sidecar"))?;
    let found = some_or(found, "sidecar")?;
    assert_eq!(found.project_root, Some(new.clone()));
    assert_eq!(found.cwd, Some(new.join("src")));
    assert_eq!(found.project_key, Some(harw_home::project_key(&new)));
    let text = ok(run(&world.home, relink_action(&new), &mut never))?;
    assert!(text.contains("nichts zu tun"), "{text}");
    Ok(())
}

#[test]
fn a_moved_project_leaves_the_chats_of_a_hosted_uia_alone() -> TestResult {
    let world = World::new()?;
    let old = isolated(&world, "garden")?;
    let project = record(&world, &old)?;
    let base = crate::session_serve_remote::remote_state_dir(&world.home)
        .map_err(TestError::Unexpected)?
        .join("personal-uia/instances/x");
    std::fs::create_dir_all(&base).map_err(ctx("instance directory"))?;
    let uia = harw_home::UiaPrincipal::hosted("assistant-x").map_err(ctx("hosted principal"))?;
    let part = project.part_id(&uia);
    harw_memory::ProjectPartStore::new(harw_home::project_parts_dir(&base))
        .create(
            &harw_memory::PartId::parse(part.as_str()).map_err(ctx("part id"))?,
            &harw_memory::ProjectId::parse(project.id.as_str()).map_err(ctx("project id"))?,
        )
        .map_err(ctx("create hosted part"))?;
    let transcripts = base.join("transcripts");
    let chat = SessionId::from_str("hosted-1");
    let route = harw_session_store::PartId::parse(part.as_str()).map_err(ctx("session part"))?;
    harw_session_store::bind_session(&transcripts, &chat, &route).map_err(ctx("bind chat"))?;
    TranscriptStore::new(&transcripts)
        .append(&TranscriptRecord::new(
            chat,
            ThreadRef::from_str("root"),
            0,
            jiff::Timestamp::now(),
            RecordKind::Turn,
            serde_json::json!({}),
        ))
        .map_err(ctx("append record"))?;
    let before = tree(&transcripts)?;
    let new = old.with_file_name("orchard");
    std::fs::rename(&old, &new).map_err(ctx("move project"))?;

    ok(run(&world.home, relink_action(&new), &mut yes))?;

    assert_eq!(state_of(&world, &new)?, ProjectMemoryState::Isolated);
    assert_eq!(tree(&transcripts)?, before);
    Ok(())
}

#[test]
fn an_interrupted_relink_is_completed_by_the_same_command() -> TestResult {
    let world = World::new()?;
    let old = isolated(&world, "garden")?;
    let id = world.session(&old, "garden-1")?;
    let new = old.with_file_name("orchard");
    std::fs::rename(&old, &new).map_err(ctx("move project"))?;
    let before = record(&world, &old)?;
    let (inventory, _) = sessions::inventory(&world.home);
    begin_relink(&world.home, &before.id, before.revision, &new, &inventory)
        .map_err(ctx("begin relink"))?;

    let text = refused(run(&world.home, delete_action(&new, false), &mut never))?;
    assert!(text.contains("`harw project memory relink"), "{text}");

    ok(run(&world.home, relink_action(&new), &mut yes))?;

    assert_eq!(state_of(&world, &new)?, ProjectMemoryState::Isolated);
    assert_eq!(
        pending_relink(&world.home, &before.id).map_err(ctx("pending relink"))?,
        None
    );
    let found = meta::load(&world.sessions()?, &id).map_err(ctx("load sidecar"))?;
    assert_eq!(some_or(found, "sidecar")?.project_root, Some(new));
    Ok(())
}

#[test]
fn a_delete_needs_the_exact_name_and_keeps_the_chats() -> TestResult {
    let world = World::new()?;
    let folder = isolated(&world, "garden")?;
    let id = world.session(&folder, "garden-1")?;
    let part = part_dir(&world, &folder)?;
    let memories = part.join("memories");
    std::fs::create_dir_all(&memories).map_err(ctx("memories"))?;
    std::fs::write(memories.join("note.md"), "Tomaten").map_err(ctx("note"))?;
    let before = registry_bytes(&world)?;

    refused(run(&world.home, delete_action(&folder, false), &mut yes))?;
    let lease = SessionLease::acquire(&world.sessions()?, &id, HolderKind::Tui)
        .map_err(ctx("open chat"))?;
    refused(run(&world.home, delete_action(&folder, false), &mut garden))?;
    drop(lease);
    assert_eq!(registry_bytes(&world)?, before);
    assert!(memories.join("note.md").is_file());

    ok(run(&world.home, delete_action(&folder, false), &mut garden))?;

    assert!(!memories.exists());
    assert!(part.join("part.v1").is_file());
    assert!(transcript(&world, &id)?.is_file());
    assert_eq!(
        state_of(&world, &folder)?,
        ProjectMemoryState::Unavailable(UnavailableReason::PartDeleted)
    );
    let mut wide = request(&folder, true);
    wide.read_general = true;
    refused(create(&world.home, wide, &mut never))?;
    ok(create(&world.home, request(&folder, true), &mut never))?;
    assert_eq!(state_of(&world, &folder)?, ProjectMemoryState::Isolated);
    assert_eq!(show(&world, &folder)?.matches(": nein").count(), 4);
    Ok(())
}

#[test]
fn an_interrupted_delete_is_completed_without_a_question() -> TestResult {
    let world = World::new()?;
    let folder = isolated(&world, "garden")?;
    let id = world.session(&folder, "garden-1")?;
    let place = Place::open(&world.home, &folder).map_err(TestError::Unexpected)?;
    let started = record(&world, &folder)?;
    begin_delete(
        &world.home,
        &started.id,
        &place.principal,
        started.revision,
        "garden",
        true,
    )
    .map_err(ctx("begin delete"))?;

    ok(run(&world.home, delete_action(&folder, false), &mut never))?;

    // Es gilt die Wahl beim Beginn: mit Chats.
    assert!(!transcript(&world, &id)?.exists());
    assert_eq!(
        state_of(&world, &folder)?,
        ProjectMemoryState::Unavailable(UnavailableReason::PartDeleted)
    );
    let part = part_dir(&world, &folder)?;
    let kept = tree(&part)?;
    assert!(kept.contains(&part.join("part.v1")), "{kept:?}");
    Ok(())
}

#[test]
fn an_unfinished_creation_is_discarded_only_with_consent() -> TestResult {
    let world = World::new()?;
    let folder = world.folder("garden")?;
    let place = Place::open(&world.home, &folder).map_err(TestError::Unexpected)?;
    let (inventory, _) = sessions::inventory(&world.home);
    let open = begin_create(
        &world.home,
        &CreateIsolated {
            folder: folder.clone(),
            name: "Früher".to_owned(),
            request_id: "earlier".to_owned(),
            principal: place.principal.clone(),
            read_general: true,
            include_unknown_origin: false,
            read_projects: false,
            released: false,
            part_base: place.part_base.clone(),
        },
        &inventory,
    )
    .map_err(ctx("begin create"))?;
    let before = registry_bytes(&world)?;

    let text = refused(run(&world.home, delete_action(&folder, false), &mut never))?;
    assert!(text.contains("`harw project new --own-memory`"), "{text}");
    refused(create(&world.home, request(&folder, true), &mut no))?;
    assert_eq!(registry_bytes(&world)?, before);

    ok(create(&world.home, request(&folder, true), &mut yes))?;
    let created = record(&world, &folder)?;
    assert_ne!(created.id, open.id);
    assert_eq!(created.name, "garden");
    assert_eq!(state_of(&world, &folder)?, ProjectMemoryState::Isolated);
    assert_eq!(show(&world, &folder)?.matches(": nein").count(), 4);
    Ok(())
}

use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

use super::*;
use crate::test_support::{TestError, TestResult, ctx};

fn project_id(digit: char) -> TestResult<ProjectId> {
    ProjectId::parse(&digit.to_string().repeat(32)).map_err(ctx("project id"))
}

fn part_id(digit: char) -> TestResult<PartId> {
    PartId::parse(&digit.to_string().repeat(64)).map_err(ctx("part id"))
}

fn sources(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_owned()).collect()
}

fn store() -> TestResult<(tempfile::TempDir, ProjectPartStore)> {
    let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let store = ProjectPartStore::new(dir.path().join("project-parts"));
    Ok((dir, store))
}

fn mode(path: &Path) -> TestResult<u32> {
    let metadata = fs::symlink_metadata(path).map_err(ctx("metadata"))?;
    Ok(metadata.permissions().mode() & 0o777)
}

fn private_dir(path: &Path) -> TestResult {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(ctx("create directory"))
}

fn is_damaged<T>(result: &Result<T, ProjectPartError>) -> bool {
    matches!(result, Err(ProjectPartError::Damaged { .. }))
}

// -- Kennungen ----------------------------------------------------------

#[test]
fn ids_accept_only_exact_lower_case_hex() {
    let hex = "0123456789abcdef";
    assert!(ProjectId::parse(&hex.repeat(2)).is_ok());
    assert!(PartId::parse(&hex.repeat(4)).is_ok());
    for bad in [
        String::new(),
        hex.to_owned(),
        hex.repeat(4),
        hex.repeat(2).to_uppercase(),
        format!("{}g", "0".repeat(31)),
        format!("{}/", "0".repeat(31)),
    ] {
        assert!(matches!(
            ProjectId::parse(&bad),
            Err(ProjectPartError::InvalidId { kind: "project" })
        ));
    }
    for bad in [
        hex.repeat(2),
        hex.repeat(4).to_uppercase(),
        format!("{}g", "0".repeat(63)),
    ] {
        assert!(matches!(
            PartId::parse(&bad),
            Err(ProjectPartError::InvalidId { kind: "part" })
        ));
    }
}

#[test]
fn rejected_ids_are_not_echoed() -> TestResult {
    let Err(error) = serde_json::from_str::<ProjectId>("\"secret-value\"") else {
        return Err(TestError::Unexpected("Err erwartet".into()));
    };
    assert!(!error.to_string().contains("secret-value"));
    Ok(())
}

// -- Herkunft -----------------------------------------------------------

#[test]
fn origin_is_derived_from_sources() -> TestResult {
    let a = project_id('a')?;
    let label_a = OriginLabel::Project(a.clone()).as_source();
    let label_b = OriginLabel::Project(project_id('b')?).as_source();
    let known = Origin::Project(Some(a));
    for (entries, expected) in [
        (vec![], Origin::Unknown),
        (vec!["file:x"], Origin::Unknown),
        (vec!["file:x", "project:none"], Origin::General),
        (vec!["project:none", "project:none"], Origin::General),
        (vec![label_a.as_str()], known.clone()),
        (vec![label_a.as_str(), "promoted_from:p/f"], known.clone()),
        (vec![label_a.as_str(), label_b.as_str()], Origin::Unknown),
        (vec![label_a.as_str(), "project:none"], Origin::Unknown),
        (vec!["project:none", "promoted_from:p/f"], Origin::Unknown),
        (vec!["project:none", "project:NONE"], Origin::Unknown),
        (vec![" project:none"], Origin::Unknown),
        (vec!["project:short"], Origin::Unknown),
        (vec!["promoted_from:p/f"], Origin::Project(None)),
        (vec!["session:in"], Origin::Project(None)),
        (vec!["session:in", "file:x"], Origin::Project(None)),
        (vec!["session:in", "session:out"], Origin::Unknown),
        (vec!["session:out"], Origin::Unknown),
    ] {
        assert_eq!(
            Origin::from_sources(&sources(&entries), |session| session == "in"),
            expected,
            "{entries:?}"
        );
    }
    Ok(())
}

#[test]
fn combining_origins_is_symmetric_and_never_guesses() -> TestResult {
    let a = Origin::Project(Some(project_id('a')?));
    let b = Origin::Project(Some(project_id('b')?));
    let some_project = Origin::Project(None);
    for (left, right, expected) in [
        (&a, &a, a.clone()),
        (&Origin::General, &Origin::General, Origin::General),
        (&a, &some_project, some_project.clone()),
        (&a, &b, Origin::Unknown),
        (&a, &Origin::General, Origin::Unknown),
        (&some_project, &Origin::General, Origin::Unknown),
        (&Origin::Unknown, &Origin::General, Origin::Unknown),
        (&Origin::Unknown, &a, Origin::Unknown),
    ] {
        assert_eq!(left.combine(right), expected);
        assert_eq!(right.combine(left), expected);
    }
    Ok(())
}

#[test]
fn labelled_sources_replaces_labels_and_drops_unprovable_notes() {
    let input = sources(&["promoted_from:p/f", "project:none", "file:x"]);
    assert_eq!(
        labelled_sources(&input, &Origin::Unknown),
        sources(&["file:x"])
    );
    assert_eq!(
        labelled_sources(&input, &Origin::Project(None)),
        sources(&["promoted_from:p/f", "file:x"])
    );
    assert_eq!(
        labelled_sources(&sources(&["file:x"]), &Origin::General),
        sources(&["file:x", "project:none"])
    );
}

// -- Anteile ------------------------------------------------------------

#[test]
fn create_load_and_list_round_trip_with_private_modes() -> TestResult {
    let (_dir, store) = store()?;
    let (first, second) = (part_id('1')?, part_id('2')?);
    let project = project_id('a')?;
    assert!(store.load(&first).map_err(ctx("load missing"))?.is_none());
    assert!(store.list().map_err(ctx("list missing root"))?.is_empty());
    assert!(matches!(
        store.bind_session(&first, "s1"),
        Err(ProjectPartError::NotFound)
    ));

    let created = store.create(&second, &project).map_err(ctx("create 2"))?;
    assert_eq!(created.state(), PartState::Active);
    assert_eq!(created.revision(), 1);
    assert_eq!(
        store.create(&second, &project).map_err(ctx("again"))?,
        created
    );
    let other = store.create(&first, &project).map_err(ctx("create 1"))?;
    assert_eq!(
        store.load(&second).map_err(ctx("load"))?.as_ref(),
        Some(&created)
    );

    // Fremde Namen gehören nicht zum Speicher.
    private_dir(&store.root.join("not-a-part"))?;
    assert_eq!(store.list().map_err(ctx("list"))?, vec![other, created]);

    assert_eq!(mode(&store.root)?, 0o700);
    assert_eq!(mode(&store.part_dir(&first))?, 0o700);
    for file in [RECORD_FILE, LOCK_FILE] {
        assert_eq!(mode(&store.part_dir(&first).join(file))?, 0o600);
    }
    Ok(())
}

#[test]
fn interrupted_create_reads_as_missing_and_can_be_repeated() -> TestResult {
    let (_dir, store) = store()?;
    let part = part_id('1')?;
    private_dir(&store.part_dir(&part))?;
    for residue in [LOCK_FILE, ".part.v1.1f.0.0123456789abcdef.tmp"] {
        let path = store.part_dir(&part).join(residue);
        fs::write(&path, b"").map_err(ctx("residue"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(ctx("mode"))?;
    }
    assert!(store.load(&part).map_err(ctx("load"))?.is_none());
    assert!(store.list().map_err(ctx("list"))?.is_empty());
    let record = store
        .create(&part, &project_id('a')?)
        .map_err(ctx("create"))?;
    assert_eq!(record.revision(), 1);
    Ok(())
}

#[test]
fn binding_is_idempotent_and_excludes_reading() -> TestResult {
    let (_dir, store) = store()?;
    let (part, own, reading) = (part_id('1')?, project_id('a')?, project_id('b')?);
    store.create(&part, &own).map_err(ctx("create"))?;
    let bound = store
        .bind_session(&part, "local-tui:s1")
        .map_err(ctx("bind"))?;
    assert_eq!(bound.revision(), 2);
    let again = store
        .bind_session(&part, "local-tui:s1")
        .map_err(ctx("bind again"))?;
    assert_eq!(again, bound);

    assert!(matches!(
        store.record_reader(&part, "local-tui:s1", &reading),
        Err(ProjectPartError::SessionConflict)
    ));
    store
        .record_reader(&part, "s2", &reading)
        .map_err(ctx("reader"))?;
    assert!(matches!(
        store.bind_session(&part, "s2"),
        Err(ProjectPartError::SessionConflict)
    ));
    for bad in ["", "a/b", "a b", "ä", "x".repeat(129).as_str()] {
        assert!(matches!(
            store.bind_session(&part, bad),
            Err(ProjectPartError::InvalidId { kind: "session" })
        ));
    }
    Ok(())
}

#[test]
fn reader_area_needs_a_recorded_reader_of_that_project() -> TestResult {
    let (_dir, store) = store()?;
    let (part, own, reading) = (part_id('1')?, project_id('a')?, project_id('b')?);
    store.create(&part, &own).map_err(ctx("create"))?;
    assert!(matches!(
        store.reader_area(&part, &reading),
        Err(ProjectPartError::NotAReader)
    ));
    assert!(!store.part_dir(&part).join(READERS_DIR).exists());
    assert!(matches!(
        store.record_reader(&part, "s1", &own),
        Err(ProjectPartError::ProjectMismatch)
    ));

    let record = store
        .record_reader(&part, "s1", &reading)
        .map_err(ctx("reader"))?;
    let again = store
        .record_reader(&part, "s1", &reading)
        .map_err(ctx("reader again"))?;
    assert_eq!(again, record);
    let area = store
        .reader_area(&part, &reading)
        .map_err(ctx("reader area"))?;
    assert_eq!(
        area,
        store
            .part_dir(&part)
            .join(READERS_DIR)
            .join(reading.as_str())
    );
    assert_eq!(mode(&area)?, 0o700);
    assert!(matches!(
        store.reader_area(&part, &project_id('c')?),
        Err(ProjectPartError::NotAReader)
    ));

    // Dieselbe Sitzung darf für mehrere Projekte gelesen haben.
    let more = store
        .record_reader(&part, "s1", &project_id('c')?)
        .map_err(ctx("second project"))?;
    assert_eq!(more.readers().len(), 2);
    Ok(())
}

#[test]
fn interrupted_delete_is_resumed_and_keeps_the_sessions() -> TestResult {
    let (_dir, store) = store()?;
    let (part, own, reading) = (part_id('1')?, project_id('a')?, project_id('b')?);
    store.create(&part, &own).map_err(ctx("create"))?;
    store.bind_session(&part, "s1").map_err(ctx("bind"))?;
    store
        .record_reader(&part, "s2", &reading)
        .map_err(ctx("reader"))?;
    let area = store.reader_area(&part, &reading).map_err(ctx("area"))?;
    fs::write(area.join("note.md"), "x").map_err(ctx("note"))?;
    private_dir(&store.part_dir(&part).join("memories/facts"))?;

    assert!(matches!(
        store.finish_delete(&part),
        Err(ProjectPartError::NotActive {
            state: PartState::Active
        })
    ));
    assert!(area.join("note.md").exists());
    assert!(matches!(
        store.begin_delete(&part, &reading),
        Err(ProjectPartError::ProjectMismatch)
    ));
    let deleting = store.begin_delete(&part, &own).map_err(ctx("begin"))?;
    assert_eq!(deleting.state(), PartState::Deleting);
    assert_eq!(
        store.begin_delete(&part, &own).map_err(ctx("again"))?,
        deleting
    );
    // Während des Löschens ist der Anteil für niemanden benutzbar.
    for result in [
        store.create(&part, &own),
        store.bind_session(&part, "s3"),
        store.record_reader(&part, "s3", &reading),
    ] {
        assert!(matches!(
            result,
            Err(ProjectPartError::NotActive {
                state: PartState::Deleting
            })
        ));
    }

    let finished = store.resume_deletes().map_err(ctx("resume"))?;
    assert_eq!(finished.len(), 1);
    let record = finished.first().ok_or(TestError::Missing("record"))?;
    assert_eq!(record.state(), PartState::Deleted);
    assert!(record.bound_sessions().contains("s1"));
    assert!(
        record
            .readers()
            .iter()
            .any(|reader| reader.session() == "s2")
    );
    let mut left: Vec<std::ffi::OsString> = fs::read_dir(store.part_dir(&part))
        .map_err(ctx("read part"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(ctx("entries"))?;
    left.sort();
    assert_eq!(left, [LOCK_FILE, RECORD_FILE]);
    assert!(store.resume_deletes().map_err(ctx("idle"))?.is_empty());
    assert_eq!(store.finish_delete(&part).map_err(ctx("no-op"))?, *record);

    let revived = store.create(&part, &own).map_err(ctx("revive"))?;
    assert_eq!(revived.state(), PartState::Active);
    assert_eq!(revived.revision(), record.revision() + 1);
    assert_eq!(revived.bound_sessions(), record.bound_sessions());
    assert_eq!(revived.readers(), record.readers());
    Ok(())
}

#[test]
fn a_full_record_refuses_sessions_but_can_still_be_deleted() -> TestResult {
    let (_dir, store) = store()?;
    let (part, own, reading) = (part_id('1')?, project_id('a')?, project_id('b')?);
    let mut record = store.create(&part, &own).map_err(ctx("create"))?;
    let size = |record: &PartRecord| {
        serde_json::to_vec(record)
            .map(|bytes| bytes.len())
            .map_err(ctx("encode"))
    };

    // Je Sitzung zwei Anführungszeichen und ein Komma; das erste Komma entfällt.
    let room = MAX_SESSION_RECORD_BYTES - size(&record)? + 1;
    let full = MAX_SESSION_BYTES + 3;
    let count = room / full - 1;
    record.bound_sessions = (0..count).map(|index| format!("{index:0128}")).collect();
    let rest = room - count * full - 6;
    record.bound_sessions.insert("a".repeat(rest / 2));
    record.bound_sessions.insert("b".repeat(rest - rest / 2));
    assert_eq!(size(&record)?, MAX_SESSION_RECORD_BYTES);
    let write = |record: &PartRecord| {
        store
            .lock_part(&part)
            .and_then(|locked| locked.write(record, MAX_RECORD_BYTES))
            .map_err(ctx("write full record"))
    };
    write(&record)?;
    for result in [
        store.bind_session(&part, "s"),
        store.record_reader(&part, "s", &reading),
    ] {
        assert!(matches!(
            result,
            Err(ProjectPartError::LimitExceeded {
                max: MAX_SESSION_RECORD_BYTES,
                ..
            })
        ));
    }
    assert_eq!(
        store.load(&part).map_err(ctx("load"))?.as_ref(),
        Some(&record)
    );

    // Auch mit der längsten Revision passt jeder Zustandswechsel.
    record.revision = u64::MAX - 3;
    write(&record)?;
    store.begin_delete(&part, &own).map_err(ctx("begin"))?;
    store.finish_delete(&part).map_err(ctx("finish"))?;
    let revived = store.create(&part, &own).map_err(ctx("revive"))?;
    assert_eq!(revived.revision(), u64::MAX);
    assert_eq!(revived.bound_sessions(), &record.bound_sessions);
    Ok(())
}

#[test]
fn delete_removes_symlinks_but_not_their_targets() -> TestResult {
    let (dir, store) = store()?;
    let (part, own) = (part_id('1')?, project_id('a')?);
    store.create(&part, &own).map_err(ctx("create"))?;
    let outside = dir.path().join("outside");
    private_dir(&outside)?;
    fs::write(outside.join("kept.md"), "kept").map_err(ctx("outside file"))?;
    let inside = store.part_dir(&part);
    private_dir(&inside.join("memories"))?;
    symlink(&outside, inside.join("linked")).map_err(ctx("top-level link"))?;
    symlink(&outside, inside.join("memories/linked")).map_err(ctx("nested link"))?;

    store.begin_delete(&part, &own).map_err(ctx("begin"))?;
    store.finish_delete(&part).map_err(ctx("finish"))?;
    assert!(fs::symlink_metadata(inside.join("linked")).is_err());
    assert!(!inside.join("memories").exists());
    assert_eq!(
        fs::read_to_string(outside.join("kept.md")).map_err(ctx("read outside"))?,
        "kept"
    );
    Ok(())
}

#[test]
fn damaged_parts_fail_closed() -> TestResult {
    let (_dir, store) = store()?;
    let (part, own) = (part_id('1')?, project_id('a')?);
    store.create(&part, &own).map_err(ctx("create"))?;
    assert!(matches!(
        store.create(&part, &project_id('b')?),
        Err(ProjectPartError::ProjectMismatch)
    ));
    let path = store.part_dir(&part).join(RECORD_FILE);
    let valid = fs::read_to_string(&path).map_err(ctx("read record"))?;
    let reader_of_own = format!(
        "\"readers\":[{{\"session\":\"s1\",\"project\":\"{}\"}}]",
        own.as_str()
    );
    for broken in [
        String::new(),
        valid.replacen('{', "{\"extra\":1,", 1),
        valid.replace("\"version\":1", "\"version\":2"),
        valid.replace("\"revision\":1", "\"revision\":0"),
        valid.replace("\"bound_sessions\":[]", "\"bound_sessions\":[\"a/b\"]"),
        valid.replace("\"readers\":[]", &reader_of_own),
        valid.replace(part.as_str(), part_id('2')?.as_str()),
    ] {
        assert_ne!(broken, valid);
        fs::write(&path, &broken).map_err(ctx("write broken record"))?;
        assert!(is_damaged(&store.load(&part)), "{broken}");
        assert!(is_damaged(&store.list()));
        assert!(is_damaged(&store.bind_session(&part, "s1")));
    }

    // Inhalte ohne Datensatz sind kein leerer Anteil.
    fs::remove_file(&path).map_err(ctx("remove record"))?;
    private_dir(&store.part_dir(&part).join("memories"))?;
    assert!(is_damaged(&store.load(&part)));
    assert!(is_damaged(&store.create(&part, &own)));
    Ok(())
}

#[test]
fn a_linked_part_directory_fails_the_whole_list() -> TestResult {
    let (dir, store) = store()?;
    store
        .create(&part_id('1')?, &project_id('a')?)
        .map_err(ctx("create"))?;
    let outside = dir.path().join("outside");
    private_dir(&outside)?;
    symlink(&outside, store.part_dir(&part_id('2')?)).map_err(ctx("link"))?;
    assert!(matches!(store.list(), Err(ProjectPartError::Io { .. })));
    assert!(matches!(
        store.load(&part_id('2')?),
        Err(ProjectPartError::Io { .. })
    ));
    Ok(())
}

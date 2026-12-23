use std::fs;

use harw_types::{ApprovalActor, ItemId, ReviewDecision, SystemClock, ThreadRef, ToolCallId};
use jiff::Timestamp;

use super::*;
use crate::approval::{ApprovalRecord, ApprovalStore};
use crate::lease::{HolderKind, SessionLease, head, lease_path, peek_holder};
use crate::meta;
use crate::record::{RecordKind, TranscriptRecord};
use crate::store::TranscriptStore;
use crate::test_support::{TestError, TestResult, ctx};
use crate::title_seed::initialize_title_seed;

fn part(digit: &str) -> TestResult<PartId> {
    PartId::parse(&digit.repeat(PART_ID_LEN)).map_err(ctx("part id"))
}

fn session(id: &str) -> SessionId {
    SessionId::from_str(id)
}

fn record(id: &SessionId, sequence: u64) -> TranscriptRecord {
    TranscriptRecord::new(
        id.clone(),
        ThreadRef::from_str("root"),
        sequence,
        Timestamp::now(),
        RecordKind::Turn,
        serde_json::json!({ "sequence": sequence }),
    )
}

fn approval(id: &SessionId, request: &str) -> ApprovalRecord {
    ApprovalRecord {
        request: ItemId::from_str(request),
        session: id.clone(),
        call_id: ToolCallId::from_str("call-1"),
        actor: ApprovalActor::Operator {
            id: "alice".to_owned(),
        },
        issued_at: Timestamp::now(),
        tenant: None,
    }
}

fn part_dir(root: &Path, part: &PartId) -> PathBuf {
    root.join(ISOLATED_DIR).join(part.as_str())
}

fn route_path(root: &Path, id: &SessionId) -> PathBuf {
    root.join(ISOLATED_DIR)
        .join(ROUTES_DIR)
        .join(format!("{}{ROUTE_SUFFIX}", id.as_str()))
}

fn exists(path: &Path) -> TestResult<bool> {
    Ok(present(path)?)
}

/// Names of the entries in `dir` and `dir/approvals` that belong to `id`.
fn entries_of(dir: &Path, id: &SessionId) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for dir in [dir.to_path_buf(), dir.join(APPROVALS_DIR)] {
        if !exists(&dir)? {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(id.as_str()) {
                names.push(name);
            }
        }
    }
    names.sort();
    Ok(names)
}

/// One use of every store that keeps files for a session.
fn use_all_stores(root: &Path, id: &SessionId) -> TestResult {
    initialize_title_seed(root, id)?;
    TranscriptStore::new(root).append(&record(id, 0))?;
    meta::touch_opened(root, id, Timestamp::now())?;
    let lease = SessionLease::acquire(root, id, HolderKind::Tui)?;
    assert_eq!(peek_holder(root, id)?.as_ref(), Some(lease.holder()));
    let approvals = ApprovalStore::new(root);
    let request = approval(id, "request-1");
    approvals.issue(&request)?;
    assert_eq!(approvals.pending(id, &request.request)?, request);
    approvals.resolve(
        id,
        &request.request,
        ReviewDecision::Approved,
        None,
        &request.actor,
        &SystemClock,
    )?;
    assert!(approvals.resolution(id, &request.request)?.is_some());
    Ok(())
}

fn is_route_fault(error: &SessionStoreError) -> bool {
    matches!(
        error,
        SessionStoreError::Io(error)
            if error.kind() == ErrorKind::InvalidData
                && error.get_ref().is_some_and(|inner| inner.is::<SessionRouteError>())
    )
}

fn expect_route_fault<T>(what: &str, result: SessionStoreResult<T>) -> TestResult {
    match result {
        Err(error) if is_route_fault(&error) => Ok(()),
        Err(error) => Err(TestError::Unexpected(format!("{what}: {error}"))),
        Ok(_) => Err(TestError::Unexpected(format!("{what}: accepted"))),
    }
}

fn expect_all_refused(root: &Path, id: &SessionId) -> TestResult {
    let store = TranscriptStore::new(root);
    expect_route_fault("append", store.append(&record(id, 1)))?;
    expect_route_fault("reader", store.reader(id))?;
    expect_route_fault("head", head(&store, id))?;
    expect_route_fault("load", meta::load(root, id))?;
    expect_route_fault("touch", meta::touch_opened(root, id, Timestamp::UNIX_EPOCH))?;
    expect_route_fault("lease path", lease_path(root, id))?;
    expect_route_fault(
        "acquire",
        SessionLease::acquire(root, id, HolderKind::Gateway),
    )?;
    assert!(SessionLease::held_here(root, id).is_none());
    expect_route_fault("peek", peek_holder(root, id))?;
    expect_route_fault("title seed", initialize_title_seed(root, id))?;
    let approvals = ApprovalStore::new(root);
    let request = ItemId::from_str("request-1");
    expect_route_fault("pending", approvals.pending(id, &request))?;
    expect_route_fault(
        "pending for session",
        approvals.pending_for_session(id, &SystemClock),
    )?;
    expect_route_fault("issue", approvals.issue(&approval(id, "request-2")))?;
    for path in [meta::meta_path(root, id), meta::meta_lock_path(root, id)] {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {}
            other => {
                return Err(TestError::Unexpected(format!(
                    "infallible path: {:?}",
                    other.map(|_| ())
                )));
            }
        }
    }
    Ok(())
}

#[test]
fn part_id_accepts_only_a_lower_case_digest_and_hides_its_value() -> TestResult {
    let valid = "0123456789abcdef".repeat(4);
    let part = PartId::parse(&valid).map_err(ctx("valid part id"))?;
    assert_eq!(part.as_str(), valid);
    assert_eq!(format!("{part:?}"), "PartId(..)");
    let json = serde_json::to_string(&part)?;
    assert_eq!(serde_json::from_str::<PartId>(&json)?, part);

    for invalid in [
        String::new(),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
        format!("../{}", "a".repeat(61)),
        ROUTES_DIR.to_owned(),
    ] {
        assert!(PartId::parse(&invalid).is_err());
        assert!(serde_json::from_str::<PartId>(&serde_json::to_string(&invalid)?).is_err());
    }
    Ok(())
}

#[test]
fn an_unbound_session_keeps_its_paths_and_creates_no_isolation_directory() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let id = session("ordinary");
    let store = TranscriptStore::new(root);
    assert_eq!(store.transcript_path(&id)?, root.join("ordinary.jsonl"));
    assert_eq!(meta::meta_path(root, &id), root.join("ordinary.meta.json"));
    assert_eq!(
        meta::meta_lock_path(root, &id),
        root.join("ordinary.meta.lock")
    );
    assert_eq!(lease_path(root, &id)?, root.join("ordinary.lease"));

    use_all_stores(root, &id)?;

    assert!(!exists(&root.join(ISOLATED_DIR))?);
    let names = entries_of(root, &id)?;
    for name in [
        "ordinary",
        "ordinary.jsonl",
        "ordinary.lease",
        "ordinary.meta.json",
        "ordinary.title-seed-v1.json",
    ] {
        assert!(names.iter().any(|entry| entry == name), "{name}: {names:?}");
    }
    Ok(())
}

#[test]
fn a_root_that_is_missing_or_a_file_still_resolves_to_ordinary_paths() -> TestResult {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("file");
    fs::write(&file, b"")?;
    let id = session("ordinary");
    for root in [temp.path().join("missing"), file] {
        assert_eq!(session_part(&root, &id)?, None);
        assert_eq!(
            TranscriptStore::new(&root).transcript_path(&id)?,
            root.join("ordinary.jsonl")
        );
    }
    Ok(())
}

#[test]
fn a_bound_session_keeps_every_file_in_its_part() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let bound = part("a")?;
    // The second form is a historical TUI id; approvals refuse it as before.
    let id = session("isolated");
    let legacy = session("local-tui:0123456789abcdef");
    bind_session(root, &id, &bound)?;
    bind_session(root, &legacy, &bound)?;

    use_all_stores(root, &id)?;
    TranscriptStore::new(root).append(&record(&legacy, 0))?;

    assert_eq!(entries_of(root, &id)?, Vec::<String>::new());
    assert_eq!(entries_of(root, &legacy)?, Vec::<String>::new());
    let directory = part_dir(root, &bound);
    let names = entries_of(&directory, &id)?;
    for name in [
        "isolated",
        "isolated.jsonl",
        "isolated.lease",
        "isolated.meta.json",
        "isolated.title-seed-v1.json",
    ] {
        assert!(names.iter().any(|entry| entry == name), "{name}: {names:?}");
    }

    let store = TranscriptStore::new(root);
    assert_eq!(store.reader(&id)?.count(), 1);
    assert_eq!(head(&store, &id)?.next_sequence, 1);
    assert!(meta::load(root, &id)?.is_some());
    assert!(exists(&meta::meta_path(root, &id))?);
    assert_eq!(part_sessions_root(root, &bound)?, Some(directory));
    assert_eq!(part_sessions_root(root, &part("b")?)?, None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn isolation_directories_and_routes_are_private() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let bound = part("a")?;
    let id = session("isolated");
    bind_session(root, &id, &bound)?;
    let mode = |path: &Path| -> TestResult<u32> {
        Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o777)
    };
    let isolated = root.join(ISOLATED_DIR);
    for directory in [
        isolated.clone(),
        isolated.join(ROUTES_DIR),
        part_dir(root, &bound),
    ] {
        assert_eq!(mode(&directory)?, 0o700);
    }
    assert_eq!(mode(&route_path(root, &id))?, 0o600);
    Ok(())
}

#[test]
fn a_binding_is_repeatable_but_never_changes() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let id = session("isolated");
    bind_session(root, &id, &part("a")?)?;
    bind_session(root, &id, &part("a")?)?;
    expect_route_fault("other part", bind_session(root, &id, &part("b")?))?;
    assert_eq!(session_part(root, &id)?, Some(part("a")?));

    assert!(matches!(
        bind_session(root, &session("../escape"), &part("a")?),
        Err(SessionStoreError::UnsafeTranscriptPath(_))
    ));
    Ok(())
}

#[test]
fn only_one_of_two_concurrent_binders_wins() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let id = &session("isolated");
    let parts = [part("a")?, part("b")?];
    let results = std::thread::scope(|scope| {
        let handles: Vec<_> = parts
            .iter()
            .map(|part| scope.spawn(move || bind_session(root, id, part)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| TestError::Unexpected("binder thread panicked".to_owned()))
            })
            .collect::<TestResult<Vec<_>>>()
    })?;
    let winner = session_part(root, id)?.ok_or(TestError::Missing("winner"))?;
    for (part, result) in parts.iter().zip(results) {
        if *part == winner {
            result?;
        } else {
            expect_route_fault("loser", result)?;
        }
    }
    Ok(())
}

#[test]
fn a_session_with_records_is_never_converted() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let transcript = session("with-transcript");
    TranscriptStore::new(root).append(&record(&transcript, 0))?;
    let sidecar = session("with-sidecar");
    meta::touch_opened(root, &sidecar, Timestamp::now())?;
    for id in [&transcript, &sidecar] {
        expect_route_fault("bind", bind_session(root, id, &part("a")?))?;
        assert!(!exists(&route_path(root, id))?);
        assert_eq!(session_part(root, id)?, None);
    }
    Ok(())
}

#[test]
fn an_unverifiable_route_never_falls_back_to_the_ordinary_location() -> TestResult {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        Truncated,
        ForeignSession,
        Version,
        UnknownField,
        TooLarge,
        PartMissing,
        OrdinaryTranscript,
        RouteLost,
    }
    for fault in [
        Fault::Truncated,
        Fault::ForeignSession,
        Fault::Version,
        Fault::UnknownField,
        Fault::TooLarge,
        Fault::PartMissing,
        Fault::OrdinaryTranscript,
        Fault::RouteLost,
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let bound = part("a")?;
        let id = session("isolated");
        bind_session(root, &id, &bound)?;
        TranscriptStore::new(root).append(&record(&id, 0))?;
        let route = route_path(root, &id);
        let part = bound.as_str();
        match fault {
            Fault::Truncated => fs::write(&route, br#"{"version":1,"#)?,
            Fault::ForeignSession => fs::write(
                &route,
                format!(r#"{{"version":1,"session":"other","part":"{part}"}}"#),
            )?,
            Fault::Version => fs::write(
                &route,
                format!(r#"{{"version":2,"session":"isolated","part":"{part}"}}"#),
            )?,
            Fault::UnknownField => fs::write(
                &route,
                format!(r#"{{"version":1,"session":"isolated","part":"{part}","x":0}}"#),
            )?,
            Fault::TooLarge => fs::write(
                &route,
                format!(
                    r#"{{"version":1,"session":"isolated","part":"{part}"}}{}"#,
                    " ".repeat(4096)
                ),
            )?,
            Fault::PartMissing => fs::remove_dir_all(part_dir(root, &bound))?,
            Fault::OrdinaryTranscript => fs::write(root.join("isolated.jsonl"), b"")?,
            Fault::RouteLost => fs::remove_file(&route)?,
        }

        expect_all_refused(root, &id)
            .map_err(|error| TestError::Unexpected(format!("{fault:?}: {error}")))?;
        let ordinary = entries_of(root, &id)?;
        if fault == Fault::OrdinaryTranscript {
            assert_eq!(ordinary, ["isolated.jsonl"]);
            assert_eq!(fs::read(root.join("isolated.jsonl"))?, b"");
        } else {
            assert!(ordinary.is_empty(), "{fault:?}: {ordinary:?}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn symbolic_links_in_the_isolation_layout_are_refused() -> TestResult {
    use std::os::unix::fs::symlink;

    let id = session("isolated");
    for target in ["route", "isolated", "part"] {
        let temp = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let root = temp.path();
        bind_session(root, &id, &part("a")?)?;
        TranscriptStore::new(root).append(&record(&id, 0))?;
        let path = match target {
            "route" => route_path(root, &id),
            "isolated" => root.join(ISOLATED_DIR),
            _ => part_dir(root, &part("a")?),
        };
        let moved = outside.path().join("moved");
        fs::rename(&path, &moved)?;
        symlink(&moved, &path)?;

        expect_all_refused(root, &id)
            .map_err(|error| TestError::Unexpected(format!("{target}: {error}")))?;
        assert!(entries_of(root, &id)?.is_empty(), "{target}");
    }
    Ok(())
}

#[test]
fn listing_returns_ordinary_sessions_unless_a_part_is_requested() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    assert!(list_sessions(&root.join("missing"), None)?.is_empty());
    let (first, second) = (part("a")?, part("b")?);
    bind_session(root, &session("in-a"), &first)?;
    bind_session(root, &session("in-b"), &second)?;
    let store = TranscriptStore::new(root);
    for id in ["z-ordinary", "a-ordinary", "in-a", "in-b"] {
        store.append(&record(&session(id), 0))?;
    }
    fs::create_dir(root.join("directory.jsonl"))?;
    fs::write(root.join("not an id.jsonl"), b"")?;

    assert_eq!(
        list_sessions(root, None)?,
        [session("a-ordinary"), session("z-ordinary")]
    );
    assert_eq!(list_sessions(root, Some(&first))?, [session("in-a")]);
    assert_eq!(list_sessions(root, Some(&second))?, [session("in-b")]);
    assert!(list_sessions(root, Some(&part("c")?))?.is_empty());

    fs::remove_file(route_path(root, &session("in-a")))?;
    expect_route_fault("lost route", list_sessions(root, Some(&first)))?;
    assert_eq!(list_sessions(root, None)?.len(), 2);
    Ok(())
}

#[test]
fn approvals_are_listed_per_part_and_found_by_exact_request() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (first, second) = (part("a")?, part("b")?);
    bind_session(root, &session("in-a"), &first)?;
    bind_session(root, &session("in-b"), &second)?;
    let store = ApprovalStore::new(root);
    let ordinary = approval(&session("ordinary"), "request-ordinary");
    let in_a = approval(&session("in-a"), "request-a");
    let in_b = approval(&session("in-b"), "request-b");
    for request in [&ordinary, &in_a, &in_b] {
        store.issue(request)?;
    }

    assert_eq!(store.pending_all(10, &SystemClock)?, [ordinary.clone()]);
    assert_eq!(
        store.pending_all_in_part(&first, 10, &SystemClock)?,
        [in_a.clone()]
    );
    assert!(
        store
            .pending_all_in_part(&part("c")?, 10, &SystemClock)?
            .is_empty()
    );
    for request in [&ordinary, &in_a, &in_b] {
        assert_eq!(
            store.find_session(&request.request)?.as_ref(),
            Some(&request.session)
        );
    }
    assert_eq!(store.find_session(&ItemId::from_str("unknown"))?, None);

    store.issue(&approval(&session("in-b"), "request-a"))?;
    assert!(store.find_session(&in_a.request).is_err());
    Ok(())
}

#[test]
fn a_lease_is_the_same_through_the_root_and_the_part_directory() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let bound = part("a")?;
    let id = session("isolated");
    bind_session(root, &id, &bound)?;
    let directory = part_dir(root, &bound);

    let lease = SessionLease::acquire(root, &id, HolderKind::Tui)?;
    assert!(SessionLease::held_here(root, &id).is_some());
    assert!(SessionLease::held_here(&directory, &id).is_some());
    assert_eq!(peek_holder(&directory, &id)?.as_ref(), Some(lease.holder()));
    // Would fail with `LeaseHeld` if the append took a second lease.
    TranscriptStore::new(root).append(&record(&id, 0))?;

    drop(lease);
    assert!(SessionLease::held_here(root, &id).is_none());
    assert_eq!(peek_holder(root, &id)?, None);
    Ok(())
}

#[test]
fn shown_paths_leave_out_the_part() -> TestResult {
    let root = Path::new("/sessions");
    let bound = part("a")?;
    let inside = part_dir(root, &bound).join("isolated.jsonl");
    assert_eq!(shown_path(&inside).to_string(), "isolated.jsonl");
    let ordinary = root.join("ordinary.jsonl");
    assert_eq!(
        shown_path(&ordinary).to_string(),
        "/sessions/ordinary.jsonl"
    );
    Ok(())
}

#[test]
fn temp_file_errors_leave_out_the_part() -> TestResult {
    let temp = tempfile::tempdir()?;
    let bound = part("a")?;
    let Err(error) = temp_file_in(&part_dir(temp.path(), &bound)) else {
        return Err(TestError::Unexpected("missing directory accepted".into()));
    };
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert!(!format!("{error} {error:?}").contains(bound.as_str()));
    Ok(())
}

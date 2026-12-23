use std::fs;

use harw_types::{ApprovalActor, ItemId, ReviewDecision, ThreadRef, ToolCallId};

use super::*;
use crate::approval::ApprovalRecord;
use crate::meta;
use crate::record::{RecordKind, TranscriptRecord};
use crate::session_route::{bind_session, list_sessions};
use crate::store::TranscriptStore;
use crate::test_support::{TestError, TestResult, ctx};
use crate::title_seed::initialize_title_seed;

fn part(digit: &str) -> TestResult<PartId> {
    PartId::parse(&digit.repeat(64)).map_err(ctx("part id"))
}

fn approval(id: &SessionId) -> ApprovalRecord {
    ApprovalRecord {
        request: ItemId::from_str("request-1"),
        session: id.clone(),
        call_id: ToolCallId::from_str("call-1"),
        actor: ApprovalActor::Operator {
            id: "alice".to_owned(),
        },
        issued_at: Timestamp::now(),
        tenant: None,
    }
}

/// A chat with a file of every kind and a resolved approval.
fn chat(root: &Path, id: &str, part: Option<&PartId>) -> TestResult<SessionId> {
    let id = SessionId::from_str(id);
    if let Some(part) = part {
        bind_session(root, &id, part)?;
    }
    initialize_title_seed(root, &id)?;
    TranscriptStore::new(root).append(&TranscriptRecord::new(
        id.clone(),
        ThreadRef::from_str("root"),
        0,
        Timestamp::now(),
        RecordKind::Turn,
        serde_json::json!({}),
    ))?;
    meta::touch_opened(root, &id, Timestamp::now())?;
    drop(SessionLease::acquire(root, &id, HolderKind::Tui)?);
    let approvals = ApprovalStore::new(root);
    let request = approval(&id);
    approvals.issue(&request)?;
    approvals.resolve(
        &id,
        &request.request,
        ReviewDecision::Approved,
        None,
        &request.actor,
        &SystemClock,
    )?;
    Ok(id)
}

fn directory(root: &Path, part: &PartId) -> TestResult<PathBuf> {
    part_sessions_root(root, part)?.ok_or(TestError::Missing("part directory"))
}

/// Every file below `root` with its content, sorted.
fn files(root: &Path) -> TestResult<Vec<(PathBuf, Vec<u8>)>> {
    let mut found = Vec::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                open.push(entry.path());
            } else if kind.is_file() {
                found.push((entry.path(), fs::read(entry.path())?));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn refused<T>(result: SessionStoreResult<T>) -> bool {
    matches!(
        result,
        Err(SessionStoreError::Io(error)) if error.kind() == ErrorKind::InvalidData
    )
}

fn in_use<T>(result: SessionStoreResult<T>) -> bool {
    matches!(result, Err(SessionStoreError::LeaseHeld { .. }))
}

#[test]
fn exactly_one_part_is_emptied_and_its_routes_stay() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (gone, kept) = (part("1")?, part("2")?);
    let first = chat(root, "first", Some(&gone))?;
    let second = chat(root, "second", Some(&gone))?;
    chat(root, "ordinary", None)?;
    let other = chat(root, "other", Some(&kept))?;
    let gone_directory = directory(root, &gone)?;
    fs::write(gone_directory.join("first.jsonl.corrupt-1"), "x")?;
    fs::write(gone_directory.join("first.meta.json.corrupt-1-2"), "x")?;
    fs::write(gone_directory.join(".tmpAbC123"), "x")?;
    fs::write(gone_directory.join(".first.meta.json.1.2.3.tmp"), "x")?;
    let outside = |root: &Path| -> TestResult<Vec<(PathBuf, Vec<u8>)>> {
        let mut all = files(root)?;
        all.retain(|(path, _)| !path.starts_with(&gone_directory));
        Ok(all)
    };
    let before = outside(root)?;

    check_part_chats_idle(root, &gone)?;
    assert_eq!(delete_part_chats(root, &gone)?, 2);

    assert_eq!(outside(root)?, before);
    assert!(list_sessions(root, Some(&gone))?.is_empty());
    for id in [&first, &second] {
        assert_eq!(session_part(root, id)?.as_ref(), Some(&gone));
    }
    assert_eq!(session_part(root, &other)?.as_ref(), Some(&kept));
    for (_, content) in files(&gone_directory)? {
        assert!(content.is_empty(), "only empty locks may stay");
    }

    // Nothing is left for a second call, and the part can be named again.
    assert_eq!(delete_part_chats(root, &gone)?, 0);
    check_part_chats_idle(root, &gone)?;
    assert_eq!(delete_part_chats(root, &part("3")?)?, 0);
    Ok(())
}

#[test]
fn an_unknown_entry_keeps_every_chat() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let part = part("1")?;
    chat(root, "first", Some(&part))?;
    let directory = directory(root, &part)?;
    let outside = temp.path().join("outside");
    fs::write(&outside, "outside")?;

    let link = directory.join("second.jsonl");
    std::os::unix::fs::symlink(&outside, &link)?;
    let linked_approvals = directory.join("approvals/second");
    let names = [
        (directory.join("notes.txt"), false),
        (directory.join("first.other"), false),
        (directory.join("nested"), true),
        // No route leads here.
        (directory.join("stray.jsonl"), false),
    ];
    let before = files(root)?;
    let expect_refusal = || -> TestResult {
        assert!(refused(check_part_chats_idle(root, &part)));
        assert!(refused(delete_part_chats(root, &part)));
        Ok(())
    };
    expect_refusal()?;
    assert_eq!(files(root)?, before);
    fs::remove_file(&link)?;

    std::os::unix::fs::symlink(temp.path(), &linked_approvals)?;
    assert!(delete_part_chats(root, &part).is_err());
    assert_eq!(files(root)?, before);
    fs::remove_file(&linked_approvals)?;

    for (path, is_directory) in names {
        if is_directory {
            fs::create_dir(&path)?;
        } else {
            fs::write(&path, "x")?;
        }
        let before = files(root)?;
        expect_refusal()?;
        assert_eq!(files(root)?, before);
        if is_directory {
            fs::remove_dir(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    assert_eq!(delete_part_chats(root, &part)?, 1);
    assert_eq!(fs::read_to_string(&outside)?, "outside");
    Ok(())
}

#[test]
fn a_chat_in_use_or_waiting_keeps_the_part() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let part = part("1")?;
    let first = chat(root, "first", Some(&part))?;
    let second = chat(root, "second", Some(&part))?;

    let lease = SessionLease::acquire(root, &second, HolderKind::Gateway)?;
    let before = files(root)?;
    assert!(in_use(check_part_chats_idle(root, &part)));
    assert!(in_use(delete_part_chats(root, &part)));
    assert_eq!(files(root)?, before);
    drop(lease);

    let mut request = approval(&first);
    request.request = ItemId::from_str("request-2");
    // Older than the usual lifetime of an approval, but still open.
    request.issued_at = Timestamp::now()
        .checked_sub(SignedDuration::from_hours(24 * 90))
        .map_err(ctx("time"))?;
    ApprovalStore::new(root).issue(&request)?;
    assert!(in_use(check_part_chats_idle(root, &part)));
    Ok(())
}

#[test]
fn a_second_call_completes_an_interrupted_deletion() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let part = part("1")?;
    chat(root, "first", Some(&part))?;
    chat(root, "second", Some(&part))?;
    let directory = directory(root, &part)?;
    // The first chat is gone, the second one lost only its sidecar.
    for name in [
        "first.jsonl",
        "first.meta.json",
        "first.title-seed-v1.json",
        "second.meta.json",
    ] {
        fs::remove_file(directory.join(name))?;
    }
    fs::remove_dir_all(directory.join("approvals/first"))?;

    // The transcript lock of a writer without a lease stops the call.
    let lock = lock_transcript(
        &directory.join("second.jsonl"),
        &SessionId::from_str("second"),
    )?;
    assert!(matches!(
        delete_part_chats(root, &part),
        Err(SessionStoreError::LockContended { .. })
    ));
    assert!(directory.join("second.jsonl").exists());
    drop(lock);

    assert_eq!(delete_part_chats(root, &part)?, 1);
    assert_eq!(delete_part_chats(root, &part)?, 0);
    assert!(list_sessions(root, Some(&part))?.is_empty());
    Ok(())
}

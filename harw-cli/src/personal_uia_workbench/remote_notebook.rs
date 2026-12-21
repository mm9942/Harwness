//! Interleave real local commands with separately enrolled remote CAS reads.
use super::*;
use crate::personal_uia_workbench::setup::workbench_fixture as visit;
use harw_protocol::uia::{AssistantWorkbenchAction as Request, AssistantWorkbenchResult as Reply};
use std::cell::Cell;

fn share(owner: &OwnerFixture, target: &Target, access: &str) -> TestResult<Value> {
    let args = ["share", "--access", access];
    let preview = invoke(owner, target, &args, b"")?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing share review")?;
    invoke(
        owner,
        target,
        &[args.as_slice(), &["--confirm", token]].concat(),
        b"",
    )
}

fn list() -> Request {
    Request::List {
        query: String::new(),
        archived: false,
        offset: 0,
    }
}

fn save(expected: u64, text: &str) -> Request {
    Request::Save {
        id: "shared".into(),
        expected,
        text: text.into(),
    }
}

#[test]
fn independent_share_stale_grant_delayed_write_conflict_and_deleted_replay() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, other, _, _) = enroll(root.path())?;
    let enabled = invoke(&owner, &other, &["enable"], b"")?;
    invoke(
        &owner,
        &other,
        &[
            "enable",
            "--confirm",
            enabled["confirmation"].as_str().ok_or("no enrollment")?,
        ],
        b"",
    )?;
    assert!(visit(&owner.home, &origin, list(), None, &|| true).is_err());
    let review = invoke(&owner, &origin, &["share", "--access", "edit"], b"")?;
    let token = review["confirmation"].as_str().ok_or("missing review")?;
    assert!(
        invoke(
            &owner,
            &other,
            &["share", "--access", "edit", "--confirm", token],
            b""
        )
        .is_err()
    );
    assert!(
        invoke(
            &owner,
            &origin,
            &["share", "--access", "read", "--confirm", token],
            b""
        )
        .is_err()
    );
    share(&owner, &origin, "read")?;
    let read = visit(&owner.home, &origin, list(), None, &|| true)?;
    assert!(!read.writable);
    assert!(
        visit(
            &owner.home,
            &origin,
            save(0, "denied"),
            Some(read.sharing_revision),
            &|| true
        )
        .is_err()
    );
    share(&owner, &origin, "edit")?;
    assert!(read.witness.while_current(&mut || Ok(())).is_err());
    let revision = visit(&owner.home, &origin, list(), None, &|| true)?.sharing_revision;
    assert_ne!(revision, read.sharing_revision);
    assert!(
        visit(
            &owner.home,
            &origin,
            save(0, "stale"),
            Some(read.sharing_revision),
            &|| true
        )
        .is_err()
    );
    assert!(visit(&owner.home, &other, list(), None, &|| true).is_err());
    let attached = Cell::new(true);
    assert!(
        visit(
            &owner.home,
            &origin,
            save(0, "revoked at commit"),
            Some(revision),
            &|| attached.replace(false)
        )
        .is_err()
    );
    let call = |action| visit(&owner.home, &origin, action, Some(revision), &|| true);
    assert!(matches!(call(list())?.result, Reply::Notes { rows, .. } if rows.is_empty()));
    let answer = call(save(0, "private marker"))?;
    assert!(matches!(
        answer.result,
        Reply::Saved {
            revision: 1,
            replay: false,
            ..
        }
    ));
    assert!(matches!(
        call(save(0, "private marker"))?.result,
        Reply::Saved { replay: true, .. }
    ));
    let get = || Request::Get {
        id: "shared".into(),
    };
    let snapshot = call(get())?;
    assert!(matches!(snapshot.result, Reply::Note { text, .. } if text == "private marker"));
    assert!(
        !fs::read(origin.instance_dir().join("personal-notebook.v1"))?
            .windows(b"private marker".len())
            .any(|bytes| bytes == b"private marker")
    );
    invoke(
        &owner,
        &other,
        &["edit", "--id", "shared", "--revision", "1"],
        b"concurrent edit",
    )?;
    assert!(snapshot.witness.while_current(&mut || Ok(())).is_err());
    assert!(matches!(
        call(save(1, "stale overwrite"))?.result,
        Reply::Conflict {
            current_revision: Some(2),
            ..
        }
    ));
    assert!(matches!(call(get())?.result, Reply::Note { text, .. } if text == "concurrent edit"));
    let delete = || Request::Delete {
        id: "shared".into(),
        expected: 2,
    };
    assert!(matches!(
        call(delete())?.result,
        Reply::Saved {
            deleted: true,
            replay: false,
            ..
        }
    ));
    assert!(matches!(
        call(delete())?.result,
        Reply::Saved {
            deleted: true,
            replay: true,
            ..
        }
    ));
    assert!(matches!(
        call(save(0, "private marker"))?.result,
        Reply::Saved {
            revision: 1,
            current_revision: 3,
            deleted: true,
            replay: true,
            ..
        }
    ));
    assert!(call(get()).is_err());
    share(&owner, &origin, "off")?;
    assert!(call(list()).is_err());
    share(&owner, &origin, "edit")?;
    assert!(call(list()).is_err());
    Ok(())
}

#[test]
fn schedule_and_setup_authority_do_not_travel_with_notebook_edit() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, expiry, _) = enroll(root.path())?;
    share(&owner, &origin, "edit")?;
    let revision = visit(&owner.home, &origin, list(), None, &|| true)?.sharing_revision;
    let call = |action| visit(&owner.home, &origin, action, Some(revision), &|| true);
    let source = ContentDigest::of(b"bootstrap");
    let proof = setup_handoff(&owner.home, &origin, source, None, || true)?;
    setup_handoff(&owner.home, &origin, source, Some((proof, expiry)), || true)?;
    assert!(matches!(call(list())?.result, Reply::Notes { rows, .. } if rows.is_empty()));
    assert!(
        call(Request::Get {
            id: format!("setup-{source}")
        })
        .is_err()
    );
    call(save(0, "approved reminder"))?;
    let due = Timestamp::now()
        .checked_add(SignedDuration::from_secs(60))?
        .to_string();
    let deadline = expiry.to_string();
    let args = [
        "remind",
        "--id",
        "private",
        "--note",
        "shared",
        "--revision",
        "1",
        "--due-at",
        &due,
        "--expires-at",
        &deadline,
    ];
    let preview = invoke(&owner, &origin, &args, b"")?;
    let token = preview["confirmation"].as_str().ok_or("no confirmation")?;
    invoke(
        &owner,
        &origin,
        &[args.as_slice(), &["--confirm", token]].concat(),
        b"",
    )?;
    assert!(matches!(call(Request::Scheduled { offset: 0 })?.result,
        Reply::Scheduled { rows, .. } if rows.len() == 1 && rows[0].id == "private"));
    assert!(matches!(
        call(save(1, "must not redirect existing reminder"))?.result,
        Reply::Protected { .. }
    ));
    assert!(matches!(
        call(Request::Delete {
            id: "shared".into(),
            expected: 1
        })?
        .result,
        Reply::Protected { .. }
    ));
    assert!(matches!(call(Request::Get { id: "shared".into() })?.result,
        Reply::Note { note, text } if note.protected && text == "approved reminder"));
    Ok(())
}

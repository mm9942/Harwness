//! Exercise the real project trust registry and mounted files. Approval for
//! an exact project fact must never become permission to explore a project.

use std::{fs, path::PathBuf};

use clap::Parser;
use harw_memory::{Fact, FactScope, FactStore, FactType};

use super::super::super::tests::selector;
use super::*;

const TEXT: &str = "The project color is cobalt.";

pub(super) fn project_fixture() -> TestResult<(Fixture, PathBuf)> {
    #[derive(Parser)]
    struct Mount {
        #[command(flatten)]
        options: mounts::Mount,
    }

    let f = fixture()?;
    let home = f.context(true).home;
    let repo = home.join("fixture-repository");
    let source = FactStore::open(repo.join(".harw/memories"), FactScope::Project)?;
    let now = time::OffsetDateTime::now_utc();
    let key = harw_home::project_key(&repo);
    for (name, body) in [("label", TEXT), ("sibling", HIDDEN)] {
        source.write(&Fact {
            name: name.into(),
            description: "project fixture".into(),
            fact_type: FactType::Fact,
            scope: FactScope::Project,
            created: now,
            updated: now,
            confidence: 1.0,
            sources: Vec::new(),
            tags: Vec::new(),
            body: body.into(),
        })?;
    }
    harw_home::trust_project(home, &repo)?;
    for name in ["label", "sibling"] {
        let mount = Mount::try_parse_from([
            "mount",
            "--project-key",
            &key,
            "--space",
            "repo",
            "--fact",
            name,
            "--expected-revision",
            "0",
        ])?;
        f.change(&format!("mount-{name}"), Action::Mount(mount.options), None)?;
    }
    f.select(&["repo", "a"], "a", 1)?;
    for name in ["label", "sibling"] {
        let scope = GrantScope::record(
            Right::Read,
            &RecordSelector {
                space: "repo".into(),
                fact: name.into(),
            },
        );
        f.change(&format!("read-{name}"), f.grant(scope), None)?;
    }
    Ok((f, repo))
}

pub(super) fn share(f: &Fixture, mixed: bool) -> TestResult<Action> {
    let spaces: &[&str] = if mixed { &["a"] } else { &[] };
    let mut action = policy(f, spaces, true, mixed)?;
    let Action::Clients(Command::Share {
        project_records, ..
    }) = &mut action
    else {
        return Err("wrong command".into());
    };
    project_records.push("repo:label".into());
    Ok(action)
}

pub(super) fn project_get() -> Request {
    Request::Get {
        space: "repo".into(),
        fact: "label".into(),
    }
}

#[test]
fn single_record_opt_in_enforces_exact_membership_and_independent_local_withdrawal() -> TestResult {
    let (f, _) = project_fixture()?;
    assert!(
        f.prepare(policy(&f, &["repo"], true, false)?, None)
            .is_err()
    );
    let mut bad = share(&f, false)?;
    if let Action::Clients(Command::Share { view, .. }) = &mut bad {
        *view = false;
    }
    assert!(f.prepare(bad, None).is_err());
    let mut direct = share(&f, true)?;
    if let Action::Clients(Command::Share {
        project_records, ..
    }) = &mut direct
    {
        *project_records = vec!["a:label".into()];
    }
    assert!(f.prepare(direct, None).is_err());
    let receipt = f.change("share-project", share(&f, true)?, None)?;
    assert!(!receipt.to_string().contains("cobalt"));
    assert!(receipt["details"]["project_records"][0]["project_key"].is_string());
    let overview = visit(&f, None, Request::Overview)?;
    let revision = Some(overview.sharing_revision);
    let ResultView::Overview {
        read,
        sources,
        can_select,
        ..
    } = overview.result
    else {
        return Err("missing overview".into());
    };
    assert!(!can_select);
    assert_eq!(read, ["repo", "a"]);
    assert!(
        sources
            .iter()
            .any(|source| source.space == "repo" && source.project && !source.writable)
    );
    let page = visit(&f, revision, search())?;
    let metadata = serde_json::to_string(&page)?;
    for excluded in [
        "cobalt",
        "sibling",
        "fixture-repository",
        "placement",
        "project_key",
        "trust",
    ] {
        assert!(!metadata.contains(excluded));
    }
    let ResultView::Records { rows, .. } = page.result else {
        return Err("missing metadata".into());
    };
    assert_eq!(rows.len(), 2);
    let ResultView::Record { row, text } = visit(&f, revision, project_get())?.result else {
        return Err("missing project fact".into());
    };
    assert_eq!(text.trim(), TEXT);
    assert!(row.project && !row.can_save);
    for denied in [
        Request::Get {
            space: "repo".into(),
            fact: "sibling".into(),
        },
        Request::Save {
            space: "repo".into(),
            fact: "label".into(),
            expected: row.revision,
            text: DIRECT.into(),
        },
        Request::Forget {
            space: "repo".into(),
            fact: "label".into(),
            expected: row.revision,
        },
        Request::Revoke {
            space: "repo".into(),
            fact: "label".into(),
            expected: row.read_revision,
            right: AssistantMemoryRight::Read,
        },
        Request::Select {
            read: vec!["a".into()],
            write: None,
            expected: 2,
        },
    ] {
        assert!(visit(&f, revision, denied).is_err());
    }
    f.change(
        "withdraw",
        Action::Clients(Command::Unproject(selector("repo"))),
        None,
    )?;
    assert!(visit(&f, revision, get()).is_err());
    let new_revision = Some(visit(&f, None, Request::Overview)?.sharing_revision);
    assert!(visit(&f, new_revision, project_get()).is_err());
    assert!(visit(&f, new_revision, get()).is_ok());
    // Unsharing this projection never modifies the mounted source or its
    // local read approval.
    assert!(f.prepare(Action::Read(selector("repo")), None).is_ok());
    Ok(())
}

#[test]
fn project_only_approval_cannot_survive_replaced_grants_or_an_intervening_trust_generation()
-> TestResult {
    let (f, repo) = project_fixture()?;
    let home = f.context(true).home;
    let mut preview = SpaceArgs {
        mode: Mode::Hosted,
        action: share(&f, false)?,
        mutation_id: Some("review-project".into()),
        confirm: None,
    };
    let token = f.call(&preview, None)?;
    preview.confirm = Some(
        token["confirmation"]
            .as_str()
            .ok_or("missing token")?
            .to_owned(),
    );
    harw_home::untrust_project(home, &repo)?;
    harw_home::trust_project(home, &repo)?;
    assert!(f.call(&preview, None).is_err());
    f.change("project-only", share(&f, false)?, None)?;
    let overview = visit(&f, None, Request::Overview)?;
    assert!(!overview.writable);
    assert!(visit(&f, Some(overview.sharing_revision), project_get()).is_ok());
    f.allow("regrant-label", Right::Read, "repo")?;
    assert!(visit(&f, None, Request::Overview).is_err());
    f.change("review-again", share(&f, false)?, None)?;
    assert!(visit(&f, None, Request::Overview).is_ok());
    f.select(&["a", "repo"], "a", 2)?;
    assert!(visit(&f, None, Request::Overview).is_err());
    f.change(
        "withdraw-last",
        Action::Clients(Command::Unproject(selector("repo"))),
        None,
    )?;
    assert!(f.state()?.clients.is_empty());
    Ok(())
}

#[test]
fn prepared_project_frame_requires_current_trust_placement_and_file_identity() -> TestResult {
    for change in ["trust", "placement", "file"] {
        let (f, repo) = project_fixture()?;
        f.change("share", share(&f, true)?, None)?;
        let revision = Some(visit(&f, None, Request::Overview)?.sharing_revision);
        let c = f.context(true);
        let req = request(&f, revision, project_get())?;
        let (reply, snapshot) = provider::review(
            &c,
            digest(c.record())?,
            c.send.ok_or("grant")?.expires_at,
            &req,
            || Ok(()),
        )?;
        let dir = repo.join(".harw");
        let file = dir.join("memories/facts/label.md");
        match change {
            "trust" => {
                harw_home::untrust_project(c.home, &repo)?;
                harw_home::trust_project(c.home, &repo)?;
            }
            "placement" => {
                let old = repo.join("old");
                fs::rename(&dir, &old)?;
                fs::create_dir(&dir)?;
                fs::rename(old.join("memories"), dir.join("memories"))?;
            }
            _ => {
                let duplicate = dir.join("duplicate");
                fs::copy(&file, &duplicate)?;
                fs::rename(duplicate, &file)?;
            }
        }
        let sent = Cell::new(false);
        let release = provider::release(
            &c,
            &f.namespace()?,
            &snapshot,
            reply.expires_at,
            || Ok(()),
            &mut || {
                sent.set(true);
                Ok(())
            },
        );
        assert!(
            release.is_err() && !sent.get(),
            "unexpected release after {change}"
        );
        assert!(visit(&f, revision, project_get()).is_err());
        assert!(!visit(&f, revision, get())?.partial);
        for request in [Request::Overview, search()] {
            let reply = visit(&f, revision, request)?;
            assert!(reply.partial);
            assert!(!serde_json::to_string(&reply)?.contains("repo"));
        }
        f.change(
            "retire-read",
            Action::Revoke(GrantScope::record(
                Right::Read,
                &selector("repo").checked()?,
            )),
            None,
        )?;
        assert!(!visit(&f, revision, search())?.partial);
    }
    Ok(())
}

#[test]
fn offline_direct_sources_leave_approved_project_rows_visible_as_partial() -> TestResult {
    let (f, _) = project_fixture()?;
    f.change("share", share(&f, true)?, None)?;
    let initial = visit(&f, None, Request::Overview)?;
    let revision = Some(initial.sharing_revision);
    assert!(!initial.partial);
    f.change(
        "offline",
        Action::Availability {
            space: "a".into(),
            online: false,
        },
        None,
    )?;
    let page = visit(&f, revision, search())?;
    assert!(page.partial);
    assert!(matches!(page.result, ResultView::Records { rows, .. }
        if rows.len() == 1 && rows[0].project && rows[0].space == "repo"));
    let exact = visit(&f, revision, project_get())?;
    assert!(!exact.partial);
    let mut invalid = exact;
    invalid.partial = true;
    assert!(
        invalid
            .validate_for(&request(&f, revision, project_get())?)
            .is_err()
    );
    Ok(())
}

#[test]
fn an_undated_project_share_is_never_shortened_to_its_read_grant() -> TestResult {
    let (f, _) = project_fixture()?;
    f.change("share", ending(share(&f, true)?, None), None)?;
    let revision = Some(visit(&f, None, Request::Overview)?.sharing_revision);
    assert!(visit(&f, revision, project_get()).is_ok());
    let soon = Timestamp::now().checked_add(jiff::SignedDuration::from_secs(300))?;
    let scope = GrantScope::record(Right::Read, &selector("repo").checked()?);
    f.change("shorter-read", f.expiring(scope, Some(soon)), None)?;
    assert!(matches!(
        f.prepare(ending(share(&f, true)?, None), None),
        Err(HostError::Denied(text)) if text == mutations::READ_ENDS_FIRST
    ));
    assert!(
        f.prepare(ending(share(&f, true)?, Some(soon)), None)
            .is_ok()
    );
    Ok(())
}

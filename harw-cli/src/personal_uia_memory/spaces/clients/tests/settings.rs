//! Settings from the client, through the real enrollment, the exact preview
//! and the release check.

use harw_protocol::uia::{
    AssistantMemoryLearning, AssistantMemorySettingsResult as View,
    AssistantMemorySettingsRow as Row, AssistantMemorySpaceSettings as Rules,
};

use super::super::super::settings::tests::{age, set};
use super::*;

fn rules(retain_days: Option<u16>, review_days: Option<u16>) -> Rules {
    Rules {
        learning: AssistantMemoryLearning::Manual,
        retain_days,
        review_days,
    }
}

fn send(f: &Fixture, action: SettingsRequest) -> TestResult<ResultView> {
    let sharing = visit(f, None, Request::Overview)?.sharing_revision;
    Ok(visit(f, Some(sharing), Request::Settings { action })?.result)
}

fn listed(f: &Fixture) -> TestResult<Vec<Row>> {
    let ResultView::Settings { result } = send(f, SettingsRequest::List)? else {
        return Err("no list".into());
    };
    match *result {
        View::List { rows } => Ok(rows),
        View::Preview { .. } => Err("no list".into()),
    }
}

fn previewed(
    f: &Fixture,
    space: &str,
    expected: u64,
    settings: Rules,
) -> TestResult<(u32, ContentDigest)> {
    let action = SettingsRequest::Preview {
        space: space.into(),
        expected,
        settings,
    };
    let ResultView::Settings { result } = send(f, action)? else {
        return Err("no preview".into());
    };
    match *result {
        View::Preview { removes, proof, .. } => Ok((removes, proof)),
        View::List { .. } => Err("no preview".into()),
    }
}

fn configure(expected: u64, settings: Rules, proof: ContentDigest) -> SettingsRequest {
    SettingsRequest::Configure {
        space: "a".into(),
        expected,
        settings,
        proof,
    }
}

/// The settings right alone, optionally with the right to forget.
fn selecting(f: &Fixture, may_forget: bool) -> TestResult<Action> {
    let mut action = policy(f, &["a"], true, false)?;
    if let Action::Clients(Command::Share { select, forget, .. }) = &mut action {
        *select = true;
        *forget = may_forget;
    }
    Ok(action)
}

fn live(f: &Fixture) -> TestResult<bool> {
    Ok(f.state()?.spaces["a"].records["label"].value.is_some())
}

#[test]
fn the_selection_right_changes_settings_but_removes_nothing_earlier() -> TestResult {
    let f = fixture()?;
    f.create("b")?;
    f.change("view", policy(&f, &["a"], true, false)?, None)?;
    assert!(listed(&f).is_err());
    f.change("select", selecting(&f, false)?, None)?;
    let rows = listed(&f)?;
    // The other space of this store is not named.
    assert!(rows.len() == 1 && rows[0].space == "a" && rows[0].revision == 0);
    assert!(rows[0].settings == Rules::default());
    assert!(previewed(&f, "b", 0, rules(None, None)).is_err());
    assert!(previewed(&f, "a", 0, Rules::default()).is_err());
    assert!(previewed(&f, "a", 0, rules(Some(30), None)).is_err());

    let before = f.state()?.revision;
    let (removes, proof) = previewed(&f, "a", 0, rules(None, Some(7)))?;
    assert_eq!((removes, f.state()?.revision), (0, before));
    for replayed in [false, true] {
        let change = configure(0, rules(None, Some(7)), proof);
        assert!(matches!(
            send(&f, change)?,
            ResultView::Changed { revision: 1, replay } if replay == replayed
        ));
        assert_eq!(f.state()?.revision, before + 1);
    }
    assert!(f.state()?.rules("a") == rules(None, Some(7)));

    // Shortening is a deletion, also with a proof of another change.
    let shorter = configure(1, rules(Some(30), Some(7)), proof);
    assert!(send(&f, shorter).is_err());
    f.change("forget", selecting(&f, true)?, None)?;
    let (_, proof) = previewed(&f, "a", 1, rules(Some(30), Some(7)))?;
    let shorter = configure(1, rules(Some(30), Some(7)), proof);
    assert!(matches!(
        send(&f, shorter)?,
        ResultView::Changed { revision: 2, .. }
    ));
    f.change("select-again", selecting(&f, false)?, None)?;
    assert!(previewed(&f, "a", 2, rules(Some(29), None)).is_err());
    assert!(previewed(&f, "a", 2, rules(Some(31), None)).is_ok());
    Ok(())
}

#[test]
fn another_revision_or_effect_is_a_conflict_without_any_change() -> TestResult {
    let f = fixture()?;
    f.change("client", selecting(&f, true)?, None)?;
    let wanted = rules(Some(7), None);
    let (removes, proof) = previewed(&f, "a", 0, wanted)?;
    assert_eq!(removes, 0);
    age(&f, "a", 8)?;
    let before = f.state()?.revision;
    // One more record is due than the owner saw.
    assert!(matches!(
        send(&f, configure(0, wanted, proof))?,
        ResultView::Conflict {
            current_revision: None
        }
    ));
    let (removes, proof) = previewed(&f, "a", 0, wanted)?;
    assert_eq!(removes, 1);
    assert!(matches!(
        send(&f, configure(3, wanted, proof))?,
        ResultView::Conflict {
            current_revision: None
        }
    ));
    assert_eq!(f.state()?.revision, before);
    assert!(live(&f)?);
    assert!(matches!(
        send(&f, configure(0, wanted, proof))?,
        ResultView::Changed {
            revision: 1,
            replay: false
        }
    ));
    assert!(!live(&f)?);
    assert_eq!(f.state()?.revision, before + 1);
    let (_, proof) = previewed(&f, "a", 1, rules(Some(3), None))?;
    assert!(matches!(
        send(&f, configure(0, rules(Some(3), None), proof))?,
        ResultView::Conflict {
            current_revision: Some(1)
        }
    ));
    Ok(())
}

#[test]
fn a_reminder_names_only_what_this_device_may_read() -> TestResult {
    let f = fixture()?;
    f.change("remind", set("a", None, Some(7), 0), None)?;
    f.change("client", selecting(&f, false)?, None)?;
    assert_eq!(listed(&f)?[0].review_due, 0);
    age(&f, "a", 8)?;
    let rows = listed(&f)?;
    assert!(rows[0].review_due == 1 && rows[0].review == ["label"]);
    f.change(
        "read-ends",
        Action::Revoke(super::super::super::tests::scope(Right::Read, "a")),
        None,
    )?;
    let rows = listed(&f)?;
    assert!(rows[0].review_due == 1 && rows[0].review.is_empty());
    Ok(())
}

/// `visit` also runs the release check of the committed state.
#[test]
fn a_change_of_the_device_removes_what_ended_in_the_same_commit() -> TestResult {
    let f = fixture()?;
    f.create("b")?;
    f.allow("write-b", Right::Write, "b")?;
    f.change("limit", set("a", Some(7), None, 0), None)?;
    f.select(&["a", "b"], "b", 1)?;
    f.change("client", policy(&f, &["a", "b"], true, true)?, None)?;
    age(&f, "a", 8)?;
    let sharing = Some(visit(&f, None, Request::Overview)?.sharing_revision);
    let before = f.state()?.revision;
    // Reading refuses it and removes nothing.
    assert!(visit(&f, sharing, get()).is_err());
    assert!(live(&f)? && f.state()?.revision == before);
    let save = || Request::Save {
        space: "b".into(),
        fact: "new".into(),
        expected: 0,
        text: DIRECT.into(),
    };
    for replayed in [false, true] {
        assert!(matches!(
            visit(&f, sharing, save())?.result,
            ResultView::Changed { revision: 1, replay } if replay == replayed
        ));
        assert!(!live(&f)?);
        assert_eq!(f.state()?.revision, before + 1);
    }
    Ok(())
}

#[test]
fn the_start_of_the_host_removes_only_what_is_due() -> TestResult {
    let empty = Fixture::new(Mode::Hosted)?;
    let context = empty.context(false);
    let run = |f: &Fixture| {
        let context = f.context(false);
        super::super::settings::expire_store(context.instance, context.record(), || Ok(()))
    };
    assert_eq!(run(&empty)?, 0);
    assert_eq!(std::fs::read_dir(context.home)?.count(), 0);

    let f = fixture()?;
    f.change("limit", set("a", Some(7), None, 0), None)?;
    let before = f.state()?.revision;
    assert_eq!(run(&f)?, 0);
    assert_eq!(f.state()?.revision, before);
    age(&f, "a", 8)?;
    assert_eq!(run(&f)?, 1);
    assert!(!live(&f)?);
    assert_eq!(f.state()?.revision, before + 2);
    assert_eq!(run(&f)?, 0);
    Ok(())
}

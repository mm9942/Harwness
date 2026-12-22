//! Profile of the canonical conversation through the real enrollment, the
//! staged change and the release check.

use harw_protocol::uia::{
    AssistantMemoryNarrowing, AssistantMemoryPreset, AssistantMemoryProfileView,
    AssistantMemoryRetention,
};

use super::super::super::shared::tests::Rig;
use super::*;
use crate::{
    personal_uia_policy::tests::store_policy, personal_uia_provision::STORE,
    session_serve_remote::remote_state_dir,
};

fn inspect() -> Request {
    Request::Profile {
        action: ProfileRequest::Inspect,
    }
}

fn choose(expected: u64, read: &[&str]) -> Request {
    Request::Profile {
        action: ProfileRequest::Select {
            expected,
            preset: AssistantMemoryPreset::CloudPersonal,
            automatic_recall: false,
            narrowed: Some(AssistantMemoryNarrowing {
                read: read.iter().map(|name| (*name).to_owned()).collect(),
                write: None,
            }),
        },
    }
}

fn view(f: &Fixture) -> TestResult<(AssistantMemoryReply, AssistantMemoryProfileView)> {
    let reply = visit(f, None, inspect())?;
    let ResultView::Profile { profile } = &reply.result else {
        return Err("no profile".into());
    };
    let profile = AssistantMemoryProfileView::clone(profile);
    Ok((reply, profile))
}

#[test]
fn a_change_is_exact_receipted_and_only_narrows() -> TestResult {
    let f = fixture()?;
    f.create("b")?;
    f.change("client", policy(&f, &["a", "b"], true, true)?, None)?;
    let (reply, first) = view(&f)?;
    let sharing = Some(reply.sharing_revision);
    assert!(!reply.partial && !first.pinned && first.can_change);
    assert_eq!((first.revision, first.selection_revision), (0, 1));
    assert_eq!(first.read, ["a"]);
    assert_eq!(first.write.as_deref(), Some("a"));
    assert_eq!(first.sources.len(), 2);
    assert!(!first.automatic_recall && !first.automatic_recall_available);
    // This host has no readable policy, which is not the same as no limit.
    assert!(first.retention == AssistantMemoryRetention::Unknown && first.capture.is_none());

    // `b` is shared with this device but not selected by it.
    let before = f.state()?.revision;
    assert!(visit(&f, sharing, choose(0, &["b"])).is_err());
    for (preset, automatic_recall) in [
        (AssistantMemoryPreset::LocalShared, false),
        (AssistantMemoryPreset::Temporary, false),
        (AssistantMemoryPreset::CloudPersonal, true),
    ] {
        let action = Request::Profile {
            action: ProfileRequest::Select {
                expected: 0,
                preset,
                automatic_recall,
                narrowed: None,
            },
        };
        assert!(visit(&f, sharing, action).is_err());
    }
    assert_eq!(f.state()?.revision, before);

    for replayed in [false, true] {
        assert!(matches!(
            visit(&f, sharing, choose(0, &[]))?.result,
            ResultView::Changed { revision: 1, replay } if replay == replayed
        ));
        assert_eq!(f.state()?.revision, before + 1);
    }
    assert!(matches!(
        visit(&f, sharing, choose(0, &["a"]))?.result,
        ResultView::Conflict {
            current_revision: Some(1)
        }
    ));
    let (_, pinned) = view(&f)?;
    assert!(pinned.pinned && pinned.revision == 1 && pinned.selection_revision == 1);
    assert!(pinned.read.is_empty() && pinned.write.is_none());
    // The second change answers with the revision of the pin, not the store.
    assert!(matches!(
        visit(&f, sharing, choose(1, &["a"]))?.result,
        ResultView::Changed {
            revision: 2,
            replay: false
        }
    ));
    assert_eq!(view(&f)?.1.read, ["a"]);
    Ok(())
}

#[test]
fn a_selection_outside_the_approval_is_neither_named_nor_changed() -> TestResult {
    let f = fixture()?;
    f.create("c")?;
    f.select(&["a", "c"], "c", 1)?;
    f.change("only-c", policy(&f, &["c"], true, true)?, None)?;
    let (reply, profile) = view(&f)?;
    assert!(reply.partial && !profile.can_change);
    assert_eq!(profile.read, ["c"]);
    assert!(profile.sources.iter().all(|source| source.space == "c"));
    assert!(visit(&f, Some(reply.sharing_revision), choose(0, &["c"])).is_err());
    assert!(f.state()?.pins.is_empty());
    Ok(())
}

#[test]
fn an_approval_without_selection_right_only_reads() -> TestResult {
    let f = fixture()?;
    f.change("read-only", policy(&f, &["a"], true, false)?, None)?;
    let (reply, profile) = view(&f)?;
    assert!(!profile.can_change);
    assert!(visit(&f, Some(reply.sharing_revision), choose(0, &[])).is_err());
    Ok(())
}

#[test]
fn the_view_names_the_real_retention_or_says_unknown() -> TestResult {
    let f = fixture()?;
    f.change("client", policy(&f, &["a"], true, false)?, None)?;
    let rig = Rig::new(f)?;
    let terms = || -> TestResult<_> {
        let profile = view(&rig.f)?.1;
        Ok((profile.retention, profile.capture))
    };
    assert!(terms()? == (AssistantMemoryRetention::UntilDeleted, Some(true)));

    let remote = remote_state_dir(rig.f.context(false).home)?;
    store_policy(&remote, &rig.first, |policy| {
        policy.settings.retention.memory_days = Some(30);
        policy.settings.memory_capture = false;
    })?;
    assert!(terms()? == (AssistantMemoryRetention::Days { days: 30 }, Some(false)));

    let mut broken = 0;
    for entry in std::fs::read_dir(remote.join(STORE).join("catalog"))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".policy-") && !name.ends_with(".lock") {
            std::fs::write(entry.path(), b"{")?;
            broken += 1;
        }
    }
    assert_eq!(broken, 1);
    assert!(terms()? == (AssistantMemoryRetention::Unknown, None));
    Ok(())
}

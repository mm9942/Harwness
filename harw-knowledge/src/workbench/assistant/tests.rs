use super::*;
use crate::{
    test_support::{TestError, TestResult},
    workbench::WorkbenchScope,
};

fn fixture(owner: &[u8]) -> Notebook {
    Notebook::new(AssistantScope::from_catalog_digest(ContentDigest::of(
        owner,
    )))
}

fn create() -> NoteChange {
    NoteChange::Create {
        author: Author::Owner,
        content: NoteContent {
            title: Some("Trip".into()),
            text: "Meet at the station".into(),
            tags: vec!["holiday".into()],
            checklist: vec![ChecklistItem {
                text: "Ticket".into(),
                done: false,
            }],
        },
    }
}

#[test]
fn scoped_notes_have_no_legacy_path_or_shared_receipt() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let id = WorkId::from_str("trip");
    let mut left = fixture(b"one");
    let mut right = fixture(b"two");
    let source = left.apply(&id, 0, create(), now)?.note;
    let other = right.apply(&id, 0, create(), now)?.note;
    assert_ne!(source, other);
    assert!(left.resolve(&other).is_none());
    assert!(WorkbenchScope::parse("assistant:one", "session").is_err());
    assert!(WorkbenchScope::from_path_component("assistant:one").is_none());
    assert!(
        left.apply(&WorkId::from_str("../trip"), 0, create(), now)
            .is_err()
    );
    Ok(())
}

#[test]
fn edits_invalidate_a_prospective_source_and_old_replays_cannot_resurrect() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let id = WorkId::from_str("trip");
    let mut store = fixture(b"one");
    let source = store.apply(&id, 0, create(), now)?.note;
    assert!(store.resolve(&source).is_some());
    assert_eq!(store.search("TICKET", false).len(), 1);
    let edit = NoteChange::Check {
        index: 0,
        done: true,
    };
    store.apply(&id, 1, edit.clone(), now)?;
    assert!(store.resolve(&source).is_none());
    assert!(
        store
            .apply(&id, 1, NoteChange::Pin { pinned: true }, now)
            .is_err()
    );
    assert!(
        store
            .apply(
                &id,
                2,
                NoteChange::Check {
                    index: 2,
                    done: false
                },
                now
            )
            .is_err()
    );
    store.apply(&id, 2, NoteChange::Archive { archived: true }, now)?;
    assert_eq!(store.search("holiday", true).len(), 1);
    assert!(store.search("holiday", false).is_empty());
    let bytes = serde_json::to_vec(&store)?;
    let mut recovered: Notebook = serde_json::from_slice(&bytes)?;
    assert!(recovered.apply(&id, 1, edit, now)?.replay);
    recovered.apply(&id, 3, NoteChange::Delete, now)?;
    let replay = recovered.apply(&id, 0, create(), now)?;
    assert!(replay.replay && replay.deleted);
    assert_eq!(replay.current_revision, 4);
    let note = recovered.get(&id).ok_or(TestError::Missing("tombstone"))?;
    assert!(note.current.content.is_none());
    assert!(note.history.iter().all(|row| row.content.is_none()));
    assert!(!serde_json::to_string(&recovered)?.contains("station"));
    assert!(recovered.apply(&id, 4, create(), now).is_err());
    assert!(recovered.search("", true).is_empty());
    Ok(())
}

#[test]
fn exact_target_precedes_pinned_hits_without_disclosing_deleted_or_archived_entries() -> TestResult
{
    let now = Timestamp::UNIX_EPOCH;
    let mut store = fixture(b"one");
    let other = WorkId::from_str("pinned");
    store.apply(&other, 0, create(), now)?;
    store.apply(&other, 1, NoteChange::Pin { pinned: true }, now)?;
    let target = WorkId::from_str("station");
    store.apply(&target, 0, create(), now)?;
    assert_eq!(
        store.search("station", false).first().map(|note| &note.id),
        Some(&target)
    );
    store.apply(&target, 1, NoteChange::Archive { archived: true }, now)?;
    assert_eq!(
        store.search("station", false).first().map(|note| &note.id),
        Some(&other)
    );
    assert_eq!(
        store.search("station", true).first().map(|note| &note.id),
        Some(&target)
    );
    store.apply(&target, 2, NoteChange::Delete, now)?;
    assert_eq!(store.search("station", true).len(), 1);
    Ok(())
}

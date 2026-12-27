//! Exercise the real sealed snapshot and recovery path with isolated data.
//! Only the old origin decoder is reproduced here. It is the field changed
//! by manual review, not a substitute for testing an older server binary.

use super::*;
use crate::personal_uia_memory::{
    custody::RecoveryKey,
    spaces::{
        backup,
        tests::{selector, write},
    },
};
use harw_protocol::uia::AssistantHistoryRole;
use harw_types::ItemId;
use std::os::unix::fs::PermissionsExt as _;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PreviousOrigin {
    Message {
        #[serde(rename = "item")]
        _item: ItemId,
        #[serde(rename = "role")]
        _role: AssistantHistoryRole,
    },
    LookBack,
}

fn previous_reader_accepts(state: &State) -> TestResult<bool> {
    let bytes = Zeroizing::new(serde_json::to_vec(state)?);
    let decoded: State = serde_json::from_slice(&bytes)?;
    for candidate in decoded.candidates.values() {
        let origin = serde_json::to_vec(&candidate.origin)?;
        if serde_json::from_slice::<PreviousOrigin>(&origin).is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn private_dir() -> TestResult<(tempfile::TempDir, File)> {
    let tmp = tempfile::tempdir()?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
    let directory = open_private(tmp.path())?;
    Ok((tmp, directory))
}

#[test]
fn previous_reader_recognizes_both_legacy_origins() -> TestResult {
    let message = learning::Origin::Message {
        item: ItemId::from_str("test-message"),
        role: AssistantHistoryRole::User,
    };
    for origin in [message, learning::Origin::LookBack] {
        let encoded = serde_json::to_vec(&origin)?;
        serde_json::from_slice::<PreviousOrigin>(&encoded)?;
    }
    Ok(())
}

#[test]
fn both_backups_restore_without_waiting_proofs_but_only_a_fresh_one_has_later_facts() -> TestResult
{
    const FACT: &str = "I prefer gardening in May.";
    const LATER: &str = "I speak Italian at home.";
    let fixture = ScanFixture::new()?;
    let f = &fixture.rig.f;
    f.select(&["a", "b"], "b", 1)?;
    f.change("before-review", write("b", 0, None), Some(FACT))?;
    f.select(&["a", "b"], "a", 2)?;
    let live = f.context(true);
    let record = live.record();
    let namespace = f.namespace()?;
    let (_keys, directory) = private_dir()?;
    let key_file = Path::new("recovery.key");
    RecoveryKey::create(&directory, key_file)?;
    let key = RecoveryKey::load(&directory, key_file)?;
    let (before, revision) =
        backup::export_whole_memory(live.instance, record, &key, Timestamp::now())?
            .ok_or("missing backup")?;
    assert_eq!(backup::check_whole_memory(record, &before, &key)?, revision);
    assert!(previous_reader_accepts(&f.state()?)?);

    publish_waiting(&fixture)?;
    f.change("after-review", write("a", 0, None), Some(LATER))?;
    let upgraded = f.state()?;
    assert!(!previous_reader_accepts(&upgraded)?);
    let known = backup::whole_memory(live.instance, record)?.ok_or("missing live store")?;
    assert!(known.revision > revision);
    let (fresh, fresh_revision) =
        backup::export_whole_memory(live.instance, record, &key, Timestamp::now())?
            .ok_or("missing fresh backup")?;
    assert_eq!(fresh_revision, known.revision);
    assert_eq!(
        backup::check_whole_memory(record, &fresh, &key)?,
        fresh_revision
    );

    // Each restore gets a separate private directory. The previous server
    // must never read or mutate a store containing the unfamiliar origin.
    for (archive, has_later_fact) in [(&before, false), (&fresh, true)] {
        let (location, staged) = private_dir()?;
        backup::restore_whole_memory(
            &staged,
            Some(live.instance),
            record,
            archive,
            &key,
            &known.forgotten,
            Timestamp::now(),
        )?;
        let restored = store::Store::existing(&staged, &namespace, false)?.read()?;
        assert!(previous_reader_accepts(&restored)?);
        assert!(restored.revision > known.revision);
        assert!(restored.candidates.is_empty() && restored.saved.is_empty());
        assert!(restored.clients.is_empty() && restored.receipts.is_empty());
        assert!(restored.grants.is_empty() && restored.instance_grants.is_empty());
        let staged_context = Context {
            home: location.path(),
            instance: &staged,
            ..f.context(false)
        };
        let text = restored.open_body(&staged_context, &selector("b").checked()?)?;
        assert_eq!(text.as_str(), FACT);
        if has_later_fact {
            let later = restored.open_body(&staged_context, &selector("a").checked()?)?;
            assert_eq!(later.as_str(), LATER);
        } else {
            assert!(restored.spaces["a"].records.is_empty());
        }
    }
    assert_eq!(digest(&f.state()?)?, digest(&upgraded)?);
    Ok(())
}

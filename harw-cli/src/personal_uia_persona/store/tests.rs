use std::{num::NonZeroU64, os::unix::fs::PermissionsExt as _};

use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
};
use harw_types::{NodeId, SessionId, TenantId};
use serde_json::{Value, json};

use super::*;
type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(in crate::personal_uia_persona) fn fixture()
-> Result<PersonalUiaRecord, Box<dyn std::error::Error>> {
    Ok(PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("persona-issuer")?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("persona-tenant")?,
                user_id: "u_10000000000000000000000000000000".to_owned(),
            },
            instance_id: AssistantInstanceId::parse("first")?,
        },
        coordinator_node: NodeId::try_from_str("persona-coordinator")?,
        coordinator_key: [2; 32],
        canonical_session: SessionId::try_from_str("persona-session")?,
        definition: DefinitionRef {
            id: "harwness.agent.fixture-uia@1".to_owned(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"compiled base"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: None,
    })
}

#[test]
fn revision_survives_reopen_and_rollback_appends_to_the_exact_instance() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let empty = current(&instance, &record)?;
    assert_eq!(empty.revision, 0);
    let mut second = record.clone();
    second.instance.instance_id = AssistantInstanceId::parse("second")?;
    let first = append(
        &instance,
        folder.path(),
        &record,
        &empty,
        PersonalPersonaOverrides::new(Some("New name".to_owned()), None, None)?,
        ContentDigest::of(b"first receipt"),
        None,
    )?;
    assert_eq!(first.revision, 1);
    assert_eq!(current(&instance, &second)?.revision, 0);
    let renamed_ir = PersonalUiaRecord {
        definition: DefinitionRef {
            digest: ContentDigest::of(b"different compiled base"),
            ..record.definition.clone()
        },
        ..record.clone()
    };
    assert_eq!(current(&instance, &renamed_ir)?.revision, 0);
    let known_path = folder.path();
    let reopened = open_private(known_path)?;
    assert_eq!(current(&reopened, &record)?.fields.name(), Some("New name"));
    assert!(matches!(
        append(
            &reopened,
            known_path,
            &record,
            &empty,
            PersonalPersonaOverrides::default(),
            ContentDigest::of(b"stale receipt"),
            None,
        ),
        Err(HostError::Busy(_))
    ));
    let base = fields_at(&reopened, &record, 0)?;
    let rolled_back = append(
        &reopened,
        known_path,
        &record,
        &first,
        base,
        ContentDigest::of(b"owner approved rollback"),
        Some(0),
    )?;
    assert_eq!(rolled_back.revision, 2);
    assert_eq!(rolled_back.fields.name(), None);
    assert_eq!(fields_at(&reopened, &record, 1)?.name(), Some("New name"));
    assert_eq!(record.config_revision, NonZeroU64::MIN);
    Ok(())
}

#[test]
fn the_current_head_rejects_a_missing_old_or_replaced_journal() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let scope = scope(&record)?;
    let first = store_name(&instance, folder.path(), &record, "first")?;
    let older = Journal::A.name(scope);
    let stale = std::fs::read(folder.path().join(older))?;
    let second = store_name(&instance, folder.path(), &record, "second")?;
    assert_eq!(first.revision, 1);
    assert_eq!(second.revision, 2);
    let active = Journal::B.name(scope);
    let current_bytes = std::fs::read(folder.path().join(&active))?;
    write_private(&instance, &active, &stale)?;
    assert!(current(&instance, &record).is_err());
    assert!(fields_at(&instance, &record, 0).is_err());

    let mut same_revision = decode_ledger(scope, &current_bytes)?;
    same_revision.entries[1].receipt = ContentDigest::of(b"replaced receipt");
    write_private(&instance, &active, &encode_ledger(&same_revision)?)?;
    assert!(current(&instance, &record).is_err());

    write_private(&instance, &active, &current_bytes)?;
    assert_eq!(current(&instance, &record)?.revision, 2);
    std::fs::remove_file(folder.path().join(&active))?;
    assert!(current(&instance, &record).is_err());
    std::fs::remove_file(folder.path().join(head_name(scope)))?;
    // The alternate is evidence of prior anchoring, never a fallback.
    assert!(current(&instance, &record).is_err());
    Ok(())
}

#[test]
fn a_durable_inactive_image_is_invisible_until_the_head_is_published() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let scope = scope(&record)?;
    let first = store_name(&instance, folder.path(), &record, "first")?;
    {
        let _lock = write_lock(&instance)?;
        let (_, mut staged) = under_write_lock(&instance, scope)?;
        staged.entries.push(Revision {
            fields: PersonalPersonaOverrides::new(Some("unpublished".to_owned()), None, None)?,
            receipt: ContentDigest::of(b"unfinished transition"),
            restored_revision: None,
            recorded_at: None,
            source: None,
            anniversary: None,
            request: None,
        });
        write_private(&instance, &Journal::B.name(scope), &encode_ledger(&staged)?)?;
    }

    let reopened = open_private(folder.path())?;
    let before = current(&reopened, &record)?;
    assert!(before == first);
    assert!(fields_at(&reopened, &record, 2).is_err());
    let committed = store_name(&reopened, folder.path(), &record, "approved")?;
    assert_eq!(committed.revision, 2);
    let reopened = open_private(folder.path())?;
    assert_eq!(current(&reopened, &record)?.fields.name(), Some("approved"));
    Ok(())
}

#[test]
fn a_valid_legacy_journal_is_adopted_once_with_its_existing_revision() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let scope = scope(&record)?;
    let mut ledger = Ledger::empty(scope);
    ledger.entries.push(Revision {
        fields: PersonalPersonaOverrides::new(Some("legacy approval".to_owned()), None, None)?,
        receipt: ContentDigest::of(b"legacy receipt"),
        restored_revision: None,
        recorded_at: None,
        source: None,
        anniversary: None,
        request: None,
    });
    let old_name = Journal::Legacy.name(scope);
    let old_bytes = encode_ledger(&ledger)?;
    write_private(&instance, &old_name, &old_bytes)?;
    let adopted = current(&instance, &record)?;
    assert_eq!(adopted.revision, 1);
    assert_eq!(adopted.fields.name(), Some("legacy approval"));
    let anchor = read_head(&instance, scope)?.ok_or("missing adopted anchor")?;
    assert_eq!(anchor.digest, ContentDigest::of(&old_bytes));
    assert_eq!(anchor.revision, 1);
    assert!(anchor.journal == Some(Journal::A));
    let head = folder.path().join(head_name(scope));
    std::fs::remove_file(&head)?;
    assert!(current(&instance, &record).is_err());
    write_head(&instance, &anchor)?;
    std::fs::remove_file(folder.path().join(Journal::A.name(scope)))?;
    assert!(current(&instance, &record).is_err());
    Ok(())
}

#[test]
fn legacy_restore_must_match_an_earlier_revision_before_adoption() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let scope = scope(&record)?;
    let legacy = Journal::Legacy.name(scope);
    let mut ledger = Ledger::empty(scope);
    for name in ["first", "second"] {
        ledger.entries.push(Revision {
            fields: PersonalPersonaOverrides::new(Some(name.to_owned()), None, None)?,
            receipt: ContentDigest::of(name.as_bytes()),
            restored_revision: None,
            recorded_at: None,
            source: None,
            anniversary: None,
            request: None,
        });
    }
    let first = ledger.entries[0].fields.clone();
    let second = ledger.entries[1].fields.clone();
    // Entry three can only restore revision zero or one, with its exact fields.
    for (source, fields) in [
        (0, &first),
        (1, &second),
        (2, &second),
        (3, &first),
        (u64::MAX, &first),
    ] {
        ledger.entries.push(Revision {
            fields: fields.clone(),
            receipt: ContentDigest::of(b"invalid restoration"),
            restored_revision: Some(source),
            recorded_at: None,
            source: None,
            anniversary: None,
            request: None,
        });
        write_private(&instance, &legacy, &encode_ledger(&ledger)?)?;
        assert!(current(&instance, &record).is_err());
        assert!(read_head(&instance, scope)?.is_none());
        ledger.entries.truncate(2);
    }
    ledger.entries.push(Revision {
        fields: first.clone(),
        receipt: ContentDigest::of(b"approved restoration"),
        restored_revision: Some(1),
        recorded_at: None,
        source: None,
        anniversary: None,
        request: None,
    });
    write_private(&instance, &legacy, &encode_ledger(&ledger)?)?;
    let adopted = current(&instance, &record)?;
    assert_eq!(adopted.revision, 3);
    assert!(adopted.fields == first);
    let reopened = open_private(folder.path())?;
    assert!(current(&reopened, &record)? == adopted);
    assert!(fields_at(&reopened, &record, 2)? == second);
    Ok(())
}

#[test]
fn legacy_upgrade_resumes_from_its_published_baseline() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let scope = scope(&record)?;
    let legacy = Ledger::empty(scope);
    let bytes = encode_ledger(&legacy)?;
    write_private(&instance, &Journal::Legacy.name(scope), &bytes)?;
    write_head(
        &instance,
        &Head::new(&legacy, Some(Journal::Legacy), &bytes),
    )?;
    // The coordinator stopped before copying to the new slot. The committed
    // baseline identifies which legacy bytes the next read may complete.
    let reopened = open_private(folder.path())?;
    assert_eq!(current(&reopened, &record)?.revision, 0);
    let head = read_head(&reopened, scope)?.ok_or("missing promoted head")?;
    assert!(head.journal == Some(Journal::A));
    assert_eq!(head.digest, ContentDigest::of(&bytes));
    Ok(())
}

#[test]
fn approved_snapshot_excludes_edit_and_never_runs_publication_after_replacement() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let reviewed = current(&instance, &record)?;
    assert_eq!(reviewed.revision, 0);
    let writes = std::cell::Cell::new(0);
    let publish = || {
        writes.set(writes.get() + 1);
        // A separate descriptor shares the same filesystem lock as an edit
        // or restore on another CLI process.
        assert!(matches!(write_lock(&instance), Err(HostError::Busy(_))));
        Ok(())
    };
    with_current_snapshot(&instance, &record, &reviewed, publish)?;
    store_name(&instance, folder.path(), &record, "replacement")?;
    assert!(matches!(
        with_current_snapshot(&instance, &record, &reviewed, publish),
        Err(HostError::Revoked),
    ));
    assert_eq!(writes.get(), 1);
    Ok(())
}

#[test]
fn history_pages_are_newest_first_with_differences_source_time_and_receipt() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    store_name(&instance, folder.path(), &record, "first")?;
    let second = store_name(&instance, folder.path(), &record, "second")?;
    append(
        &instance,
        folder.path(),
        &record,
        &second,
        fields_at(&instance, &record, 0)?,
        ContentDigest::of(b"restore"),
        Some(0),
    )?;
    let page = |before, limit| -> Result<Value, Box<dyn std::error::Error>> {
        Ok(serde_json::to_value(history_page(
            &instance, &record, before, limit,
        )?)?)
    };
    let revisions = |page: &Value| -> Vec<Value> {
        page["revisions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| row["revision"].clone())
            .collect()
    };

    let newest = page(None, 2)?;
    assert_eq!(newest["state"], "history");
    assert_eq!(newest["persona_revision"], 3);
    assert_eq!(revisions(&newest), [3, 2]);
    assert_eq!(newest["next_before"], 2);
    let restored = &newest["revisions"][0];
    assert_eq!(restored["source"], "restore");
    assert_eq!(restored["restored_revision"], 0);
    assert_eq!(restored["receipt"], json!(ContentDigest::of(b"restore")));
    assert_eq!(
        restored["changes"],
        json!([{"field":"name", "previous":"second", "current":null}])
    );
    let edited = &newest["revisions"][1];
    assert_eq!(edited["source"], "owner_edit");
    assert_eq!(edited["restored_revision"], Value::Null);
    assert_eq!(edited["receipt"], json!(ContentDigest::of(b"second")));
    assert_eq!(
        edited["changes"],
        json!([{"field":"name", "previous":"first", "current":"second"}])
    );

    let oldest = page(Some(2), 10)?;
    assert_eq!(revisions(&oldest), [1, 0]);
    assert_eq!(oldest["next_before"], Value::Null);
    let first = &oldest["revisions"][0];
    assert_eq!(first["receipt"], json!(ContentDigest::of(b"first")));
    assert_eq!(
        first["changes"],
        json!([{"field":"name", "previous":null, "current":"first"}])
    );
    for row in [restored, edited, first] {
        assert!(row["recorded_at"].is_string());
    }
    let installed = &oldest["revisions"][1];
    assert_eq!(installed["source"], "installed");
    assert_eq!(installed["receipt"], Value::Null);
    assert_eq!(installed["recorded_at"], Value::Null);
    assert_eq!(installed["changes"], json!([]));

    assert_eq!(revisions(&page(Some(u64::MAX), 10)?), [3, 2, 1, 0]);
    assert_eq!(revisions(&page(Some(1), 10)?), [0]);
    // Reading pages neither appends nor grants a revision.
    assert_eq!(current(&instance, &record)?.revision, 3);
    Ok(())
}

#[test]
fn a_revision_without_a_commit_time_keeps_its_bytes_and_an_unknown_time() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let scope = scope(&record)?;
    let mut ledger = Ledger::empty(scope);
    for name in ["first", "second"] {
        ledger.entries.push(Revision {
            fields: PersonalPersonaOverrides::new(Some(name.to_owned()), None, None)?,
            receipt: ContentDigest::of(name.as_bytes()),
            restored_revision: None,
            recorded_at: None,
            source: None,
            anniversary: None,
            request: None,
        });
    }
    let bytes = encode_ledger(&ledger)?;
    let text = String::from_utf8(bytes.clone())?;
    for member in ["recorded_at", "source", "anniversary", "request"] {
        assert!(!text.contains(member), "{member}");
    }
    assert_eq!(encode_ledger(&decode_ledger(scope, &bytes)?)?, bytes);
    write_private(&instance, &Journal::Legacy.name(scope), &bytes)?;

    let page = history_page(&instance, &record, None, 1)?;
    let value = serde_json::to_value(&page)?;
    assert_eq!(value["revisions"][0]["revision"], 2);
    assert_eq!(value["revisions"][0]["recorded_at"], Value::Null);
    let text = page.text(harw_config::UiLanguage::English);
    assert!(text.contains(&ContentDigest::of(b"second").to_string()));
    assert!(text.contains("not recorded"));
    assert!(text.contains(r#"name: "first" → "second""#));
    assert!(text.contains("--before 2"));
    Ok(())
}

#[test]
fn learned_history_uses_the_check_time_and_never_revives_a_forgotten_value() -> TestResult {
    let scope = scope(&fixture()?)?;
    let source = ContentDigest::of(b"owner message");
    let digest = ContentDigest::of(b"binding");
    let mut image = json!({
        "version": VERSION, "scope": scope,
        "entries": [{"fields": {}, "receipt": digest, "restored_revision": null}],
        "learning": {
            "generation": 1, "paused": false, "policies": [], "pins": [],
            "checks": [{
                "id": source, "witness": digest,
                "slot": {"field": "communication-style", "scope": "converse"},
                "evidence": {"kind": "owner-message", "sequence": 1, "message": source},
                "policy": digest, "checked_at": "2026-11-01T10:00:00Z",
                "before": 0, "after": 1, "verdict": "applied", "receipt": digest,
            }],
            "records": {(source.to_string()): {
                "source": source, "scope": "converse", "value": "concise", "explicit": true,
            }},
            "versions": {"1": [source]},
        },
    });
    let newest = |image: &Value| -> Result<Value, Box<dyn std::error::Error>> {
        let ledger = decode_ledger(scope, &serde_json::to_vec(image)?)?;
        let (rows, next_before) = history::entries(&ledger, None, 1)?;
        assert_eq!(next_before, Some(1));
        Ok(serde_json::to_value(&rows)?[0].clone())
    };

    let learned = newest(&image)?;
    assert_eq!(learned["source"], "learned");
    assert_eq!(learned["recorded_at"], "2026-11-01T10:00:00Z");
    assert_eq!(learned["changes"], json!([]));
    assert_eq!(
        learned["learned_changes"],
        json!([{
            "field": "communication-style", "scope": "converse",
            "previous": null, "current": "concise",
        }])
    );
    assert_eq!(learned["learned_value_forgotten"], false);

    image["learning"]["records"] = json!({});
    image["learning"]["versions"] = json!({});
    let forgotten = newest(&image)?;
    assert_eq!(forgotten["source"], "learned");
    assert_eq!(forgotten["learned_changes"], json!([]));
    assert_eq!(forgotten["learned_value_forgotten"], true);
    assert!(!forgotten.to_string().contains("concise"));
    Ok(())
}

fn transition(name: &str, anniversary: Option<AnniversaryPreference>) -> Transition {
    Transition {
        fields: PersonalPersonaOverrides::new(Some(name.to_owned()), None, None)
            .unwrap_or_default(),
        anniversary,
        receipt: ContentDigest::of(name.as_bytes()),
        restored_revision: None,
        source: Some(Recorded::OwnerEdit),
        request: None,
    }
}

#[test]
fn the_anniversary_wish_has_its_own_revisions_and_is_restored() -> TestResult {
    use AnniversaryPreference::{Notify, Off};
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let empty = current(&instance, &record)?;
    let store = |expected: &Snapshot, wish, next: Transition| {
        append_transition(
            &instance,
            folder.path(),
            &record,
            (expected, wish),
            next,
            &|| true,
        )
    };
    let first = store(&empty, None, transition("Mira", Some(Notify)))?;
    // Only the wish changes, and the reviewed old wish must still be current.
    assert!(matches!(
        store(&first, None, transition("Mira", Some(Off))),
        Err(HostError::Busy(_))
    ));
    assert!(matches!(
        store(&first, Some(Notify), transition("Mira", Some(Notify))),
        Err(HostError::Busy(_))
    ));
    let second = store(&first, Some(Notify), transition("Mira", Some(Off)))?;
    assert_eq!(second.revision, 2);
    assert!(second.fields == first.fields);

    let restore = |anniversary| Transition {
        restored_revision: Some(1),
        source: None,
        ..transition("Mira", anniversary)
    };
    assert!(matches!(
        store(&second, Some(Off), restore(Some(Off))),
        Err(HostError::Busy(_))
    ));
    let third = store(&second, Some(Off), restore(Some(Notify)))?;
    let ledger = peek(&instance, &record)?;
    assert!(ledger.current() == third);
    assert_eq!(
        [0, 1, 2, 3, 4].map(|revision| ledger.anniversary_at(revision)),
        [None, Some(Notify), Some(Off), Some(Notify), None]
    );

    let (rows, _) = history::entries(&ledger, None, 4)?;
    let rows = serde_json::to_value(&rows)?;
    assert_eq!(rows[0]["source"], "restore");
    assert_eq!(
        rows[1]["changes"],
        json!([{"field":"anniversary", "previous":"notify", "current":"off"}])
    );
    assert_eq!(rows[1]["source"], "owner_edit");
    assert_eq!(rows[2]["changes"][1]["previous"], Value::Null);

    // A restoration with another wish than its source is no valid history.
    let mut forged = ledger;
    forged.entries[2].anniversary = Some(Off);
    let bytes = encode_ledger(&forged)?;
    assert!(decode_ledger(scope(&record)?, &bytes).is_err());
    Ok(())
}

#[test]
fn a_withdrawn_right_and_a_repeated_request_store_nothing() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let empty = current(&instance, &record)?;
    let mark = RequestMark {
        id: ContentDigest::of(b"request"),
        content: ContentDigest::of(b"content"),
    };
    let marked = |name| Transition {
        request: Some(mark),
        source: Some(Recorded::Import),
        ..transition(name, None)
    };
    let store = |expected: &Snapshot, next: Transition, live: bool| {
        append_transition(
            &instance,
            folder.path(),
            &record,
            (expected, None),
            next,
            &|| live,
        )
    };
    assert!(store(&empty, marked("first"), false).is_err());
    assert_eq!(peek(&instance, &record)?.revision(), 0);
    let first = store(&empty, marked("first"), true)?;
    assert!(matches!(
        store(&first, marked("second"), true),
        Err(HostError::Busy(_))
    ));
    let ledger = peek(&instance, &record)?;
    let stored = ledger.committed(mark.id).ok_or("missing request")?;
    assert_eq!(stored.revision, 1);
    assert_eq!(stored.receipt, ContentDigest::of(b"first"));
    assert_eq!(stored.content, mark.content);
    assert!(ledger.committed(mark.content).is_none());
    let (rows, _) = history::entries(&ledger, None, 1)?;
    assert_eq!(serde_json::to_value(&rows)?[0]["source"], "import");
    Ok(())
}

#[test]
fn an_older_entry_without_visible_differences_has_an_unknown_source() -> TestResult {
    let scope = scope(&fixture()?)?;
    let mut ledger = Ledger::empty(scope);
    ledger.entries.push(Revision {
        fields: PersonalPersonaOverrides::default(),
        receipt: ContentDigest::of(b"forgotten or inherited"),
        restored_revision: None,
        recorded_at: None,
        source: None,
        anniversary: None,
        request: None,
    });
    let (rows, _) = history::entries(&ledger, None, 1)?;
    assert_eq!(serde_json::to_value(&rows)?[0]["source"], "unknown");
    ledger.entries[0].source = Some(Recorded::LearnedRemoved);
    let (rows, _) = history::entries(&ledger, None, 1)?;
    assert_eq!(serde_json::to_value(&rows)?[0]["source"], "learned_removed");
    Ok(())
}

#[test]
fn the_remote_reader_never_adopts_older_data() -> TestResult {
    let folder = private_fixture_dir()?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let scope = scope(&record)?;
    let name = Journal::Legacy.name(scope);
    write_private(&instance, &name, &encode_ledger(&Ledger::empty(scope))?)?;
    assert!(peek(&instance, &record).is_err());
    assert!(read_head(&instance, scope)?.is_none());
    Ok(())
}

pub(in crate::personal_uia_persona) fn private_fixture_dir()
-> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o700))?;
    Ok(folder)
}

fn store_name(
    instance: &File,
    path: &Path,
    record: &PersonalUiaRecord,
    name: &str,
) -> Result<Snapshot, HostError> {
    let previous = current(instance, record)?;
    let fields = PersonalPersonaOverrides::new(Some(name.to_owned()), None, None)
        .map_err(|_| unavailable())?;
    append(
        instance,
        path,
        record,
        &previous,
        fields,
        ContentDigest::of(name.as_bytes()),
        None,
    )
}

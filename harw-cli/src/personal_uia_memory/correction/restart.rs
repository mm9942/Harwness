//! Exercise the reviewed cursors and the next local recall against reopened files.

use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

use harw_core::turn_loop::PersonalTurnPurpose;
use harw_memory::FactScope;
use harw_protocol::Cursor;
use harw_runtime::{
    PersonalTurnCheck, PersonalUiaBinding,
    personal_recall::{
        CurrentFactAccess, MemorySpaceRef, MemoryStorageScope, PersonalFactNamespace,
        PersonalRecallMount, PersonalRecallRoute, ProcessorDestination, processor_route_for_config,
    },
};

use super::*;
use crate::{
    personal_uia_memory::{MemoryRecord, open_fact_store},
    personal_uia_recall::ProcessorRoutePolicy,
};

fn load_fact(directory: &Path, device: &DeviceId) -> TestResult<MemoryRecord> {
    let mounted = RecallDirectory::new(directory.to_owned(), Arc::new(open_private(directory)?));
    Ok(mounted.with_current_disclosure(device, FACT, |_| Ok(()))?)
}

// Read the next question's dedicated memory fragment, independently of any
// occurrence of the correction in conversation history. No inference is needed.
fn check_recall(
    home: &Path,
    target: &Target,
    expected: &MemoryRecord,
    body: &str,
) -> TestResult {
    let profile = harw_home::profile_dir(home, target.profile_name())?;
    target.with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
        let send = target.current_send_grant()?;
        target.with_current_recall_grant(&send, || {
            let model = record.model_route.as_ref().ok_or(HostError::Revoked)?;
            let processor = processor_route_for_config(
                &ProcessorRoutePolicy::new(home, &profile)?.load()?,
                &model.provider,
                &model.model,
                record.config_revision,
            )
            .map_err(|_| HostError::Revoked)?;
            let binding = PersonalUiaBinding {
                instance: instance(record, epoch),
                canonical_session: record.canonical_session.clone(),
                definition: record.definition.clone(),
                config_revision: record.config_revision,
            };
            let namespace = PersonalFactNamespace::from_instance(&record.instance);
            let space = MemorySpaceRef {
                owner: &namespace.owner,
                space: &namespace.space,
                scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
                storage_node: record.coordinator_node.as_str(),
            };
            let route = PersonalRecallRoute {
                route: &processor,
                provider: &model.provider,
                model: &model.model,
                destination: ProcessorDestination::InProcess,
            };
            let transcripts = TranscriptStore::new(&target.instance_dir().join("transcripts"));
            let head = harw_session_store::head(&transcripts, &record.canonical_session)?;
            let question = format!("/recall {FACT} Which day is my appointment?");
            let turn = PersonalTurnCheck {
                binding: &binding,
                expected_head: Cursor {
                    durable: head.next_sequence,
                    ..Cursor::start(1)
                },
                message_id: &ItemId::new(),
                message_digest: ContentDigest::of(question.as_bytes()),
                provider: &model.provider,
                model: &model.model,
                purpose: PersonalTurnPurpose::Converse,
            };
            let mounted =
                RecallDirectory::new(target.instance_dir(), Arc::new(directory.try_clone()?));
            mounted.with_exact_recall_disclosure(expected, |current| {
                let permitted = || {
                    current.permits(
                        record,
                        target.member(),
                        send.revision,
                        send.expires_at,
                        &processor,
                        Timestamp::now(),
                    )
                };
                if !permitted() {
                    return Err(HostError::Revoked);
                }
                let store = mounted.open_facts(current)?;
                let recall = PersonalRecallMount::from_verified_mount(&binding, space, &store)
                    .map_err(|_| HostError::Revoked)?;
                let fragment = recall
                    .read_for_processing(&turn, route, FACT, |_, source, name, requested| {
                        (source == space
                            && name == current.fact_name.as_str()
                            && requested == route
                            && permitted())
                        .then_some(CurrentFactAccess { processor: None })
                    })
                    .map_err(|_| HostError::Revoked)?
                    .ok_or(HostError::NotFound)?;
                assert_eq!(fragment.digest, current.fact_digest);
                assert_eq!(
                    fragment.body,
                    format!("Owner-approved Personal UIA fact\n{body}\n")
                );
                Ok(())
            })
        })
    })?;
    Ok(())
}

#[test]
fn correction_cursors_survive_a_return_to_prior_text_and_stay_per_device() -> TestResult {
    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        remote,
        authhub,
        record,
        ..
    } = owner_fixture(root.path())?;
    let host = remote.join("host");
    let epoch = NonZeroU64::new(RecordStore::new(&host).next_epoch()?).ok_or("initial epoch")?;
    let origin = DeviceId::try_from_str(ORIGIN)?;
    let peer = DeviceId::try_from_str(OTHER_DEVICE)?;
    let open = |device: &DeviceId| authhub.block_on(Target::open(&home, device, Some(INSTANCE)));
    let now = Timestamp::now();
    let ttl = now.checked_add(SignedDuration::from_secs(3600))?;
    let expiry = now
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    for device in [&origin, &peer] {
        open(device)?.apply_fixture_grant(ttl, SEND)?;
    }
    let directory = open(&origin)?.instance_dir();
    assert_eq!(directory, open(&peer)?.instance_dir());
    let seed = seed_fact(&home, INSTANCE, &expiry, OLD)?;
    let other = seed_fact_for(&home, OTHER_DEVICE, INSTANCE, &expiry, OLD)?;
    let code = seed["correction_code"].as_str().ok_or("origin code")?;
    let peer_code = other["correction_code"].as_str().ok_or("peer code")?;
    assert_ne!(code, peer_code);
    let initial = load_fact(&directory, &origin)?;
    let untouched = load_fact(&directory, &peer)?;

    // Both devices share the transcript, the same fact name and starting text.
    // Review the first turn only after later turns have already committed.
    let submit = |device: &DeviceId, text: &str, completed: bool| {
        let target = open(device)?;
        write_fixture_message(
            &directory,
            &record,
            instance(&record, epoch),
            target.member(),
            text,
            completed,
        )
    };
    let first = format!("/correct {FACT} {code} {NEW}");
    let independent = format!("/correct {FACT} {peer_code} Friday");
    let skipped = format!("/correct {FACT} {code} Wednesday");
    let revert = format!("/correct {FACT} {code} {OLD}");
    let first_turn = submit(&origin, &first, true)?;
    let peer_turn = submit(&peer, &independent, true)?;
    let late_turn = submit(&origin, &skipped, true)?;
    let revert_turn = submit(&origin, &revert, true)?;
    let copied = submit(&peer, &first, true)?;
    let unfinished = submit(&origin, &first, false)?;
    let head = || {
        harw_session_store::head(
            &TranscriptStore::new(&directory.join("transcripts")),
            &record.canonical_session,
        )
    };
    let before = head()?;
    let file = root.path().join("source.json");
    let review_for = |device: &str,
                      row: &AssistantOwnerWorkReference,
                      text: &str,
                      confirm: Option<&str>| {
        fs::write(&file, row.encode_document()?)?;
        let command = [
            "correct",
            "--source",
            file.to_str().ok_or("source")?,
            "--allow-canonical-readership",
        ];
        memory_for(&home, device, INSTANCE, &command, text, confirm)
    };
    let review = |row: &AssistantOwnerWorkReference, text: &str, confirm: Option<&str>| {
        review_for(ORIGIN, row, text, confirm)
    };
    assert!(review(&copied, &first, None).is_err());
    assert!(review_for(OTHER_DEVICE, &copied, &first, None).is_err());
    assert!(review(&unfinished, &first, None).is_err());
    let preview = review(&first_turn, &first, None)?;
    assert!(load_fact(&directory, &origin)? == initial);
    let applied = review(&first_turn, &first, Some(token(&preview)?))?;
    assert_eq!(applied["revision"], 2);
    assert_eq!(applied["source"]["sequence"], 0);
    let middle = load_fact(&directory, &origin)?;
    check_recall(&home, &open(&origin)?, &middle, NEW)?;

    let obsolete = review(&late_turn, &skipped, None)?;
    let change = review(&revert_turn, &revert, None)?;
    assert!(load_fact(&directory, &origin)? == middle);
    let latest = review(&revert_turn, &revert, Some(token(&change)?))?;
    assert_eq!(latest["state"], "applied");
    assert_eq!(latest["revision"], 3);
    assert_eq!(latest["previous_fact_digest"], applied["fact_digest"]);
    assert_eq!(latest["fact_digest"], seed["fact_digest"]);
    assert_eq!(latest["source"]["sequence"], 9);

    // Returning to the original bytes must leave the old disclosure and
    // all earlier receipts stale, including after a coordinator restart.
    assert!(RecordStore::new(&host).next_epoch()? > epoch.get());
    let saved = load_fact(&directory, &origin)?;
    assert_eq!(json!(saved)["correction"]["last"], latest["source"]);
    assert!(check_recall(&home, &open(&origin)?, &initial, OLD).is_err());
    assert!(review(&first_turn, &first, Some(token(&preview)?)).is_err());
    assert!(review(&late_turn, &skipped, Some(token(&obsolete)?)).is_err());
    assert!(review(&late_turn, &skipped, None).is_err());
    let retry = review(&revert_turn, &revert, Some(token(&change)?))?;
    assert_eq!(retry["state"], "already_observed");
    assert_eq!(retry["source"], latest["source"]);
    assert!(retry["confirmation"].is_null());
    assert!(load_fact(&directory, &origin)? == saved);

    // A lower sequence is still new for the other device. Its own explicit
    // consent updates its projection without moving the first cursor.
    assert!(load_fact(&directory, &peer)? == untouched);
    let peer_review = |confirm: Option<&str>| {
        review_for(OTHER_DEVICE, &peer_turn, &independent, confirm)
    };
    let peer_change = peer_review(None)?;
    assert!(peer_review(Some(token(&change)?)).is_err());
    let accepted = peer_review(Some(token(&peer_change)?))?;
    assert_eq!(accepted["revision"], 2);
    assert_eq!(accepted["source"]["sequence"], 3);
    let peer_saved = load_fact(&directory, &peer)?;
    assert_eq!(json!(peer_saved)["correction"]["last"], accepted["source"]);
    assert!(check_recall(&home, &open(&origin)?, &peer_saved, "Friday").is_err());
    assert!(check_recall(&home, &open(&peer)?, &saved, OLD).is_err());
    check_recall(&home, &open(&peer)?, &peer_saved, "Friday")?;
    check_recall(&home, &open(&origin)?, &saved, OLD)?;
    assert_eq!(head()?, before);
    Ok(())
}

#[test]
fn corrected_fact_and_reviewed_feedback_reopen_once_for_the_originating_instance() -> TestResult {
    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        remote,
        authhub,
        registry,
        record,
        ..
    } = owner_fixture(root.path())?;
    let host = remote.join("host");
    let epoch = NonZeroU64::new(RecordStore::new(&host).next_epoch()?).ok_or("initial epoch")?;
    let device = DeviceId::try_from_str(ORIGIN)?;
    let member = registry.owner_provisioning_membership(&device)?;
    drop(registry);
    let now = Timestamp::now();
    let ttl = now.checked_add(SignedDuration::from_secs(3600))?;
    let expiry = now
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    let sibling_id = add_instance_with_grant(&remote, &record, &member, epoch, ttl)?;
    let sibling = sibling_id.as_str();
    let open = |slot: &str| authhub.block_on(Target::open(&home, &device, Some(slot)));
    let directory = {
        let owner = open(INSTANCE)?;
        owner.apply_fixture_grant(ttl, SEND)?;
        owner.instance_dir()
    };
    let other = open(sibling)?.instance_dir();
    DirBuilder::new()
        .mode(0o700)
        .create(other.join("transcripts"))?;
    let seed = seed_fact(&home, INSTANCE, &expiry, OLD)?;
    let code = seed["correction_code"].as_str().ok_or("missing code")?;
    seed_fact(&home, sibling, &expiry, "Friday")?;
    let sibling_before = load_fact(&other, &device)?;

    // Persist the original receipt documents. Retries read those same files.
    let submit = |slot: &str, file: &Path, text: &str| -> TestResult {
        let target = open(slot)?;
        let current = RecordStore::new(&host).durable_epoch()?;
        let source = write_completed_message(
            &target.instance_dir(),
            target.record(),
            instance(target.record(), current),
            target.member(),
            text,
        )?;
        fs::write(file, source.encode_document()?)?;
        Ok(())
    };
    let review = |action: &str, file: &Path, text: &str, confirm: Option<&str>| {
        let command = [
            action,
            "--source",
            file.to_str().ok_or("fixture receipt")?,
            "--allow-canonical-readership",
        ];
        memory(&home, INSTANCE, &command, text, confirm)
    };
    let edit = root.path().join("correction.json");
    let message = format!("/correct {FACT} {code} {NEW}");
    submit(INSTANCE, &edit, &message)?;
    let change = review("correct", &edit, &message, None)?;
    let applied = review("correct", &edit, &message, Some(token(&change)?))?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["revision"], 2);
    let corrected = load_fact(&directory, &device)?;
    let (generation, inode, usage) = {
        let store = open_fact_store(&directory, &corrected)?;
        let generation = store.path_for(FACT)?;
        let inode = fs::metadata(&generation)?.ino();
        // One prior delivery is independent of the Owner's explicit rating.
        store.record_usage(&[FACT])?;
        let usage = store.feedback(FACT).ok_or("missing delivery")?;
        assert_eq!((usage.delivered, usage.used, usage.corrected), (1, 0, 0));
        (generation, inode, usage)
    };

    let rating = root.path().join("feedback.json");
    let useful = format!("/fact-feedback {FACT} {code} 2 useful");
    submit(INSTANCE, &rating, &useful)?;
    let proposal = review("feedback", &rating, &useful, None)?;
    assert!(load_fact(&directory, &device)? == corrected);
    let observed = review("feedback", &rating, &useful, Some(token(&proposal)?))?;
    assert_eq!(observed["state"], "observed");
    let saved = load_fact(&directory, &device)?;
    assert_eq!(saved.revision, corrected.revision);
    assert_eq!(saved.fact_digest, corrected.fact_digest);
    assert_eq!(saved.expires_at, corrected.expires_at);

    // Every Target, transcript reader, disclosure directory and FactStore
    // above has been dropped. Only value snapshots survive this epoch change.
    let successor = RecordStore::new(&host).next_epoch()?;
    assert!(successor > epoch.get());
    let reopened = load_fact(&directory, &device)?;
    assert!(reopened == saved);
    let row = json!(reopened);
    let evidence = &row["correction"];
    assert_eq!(applied["source"]["sequence"], 0);
    assert_eq!(observed["source"]["sequence"], 3);
    assert_ne!(applied["source"]["witness"], observed["source"]["witness"]);
    assert_eq!(evidence["last"], applied["source"]);
    assert_eq!(evidence["feedback"]["source"], observed["source"]);
    assert_eq!(evidence["feedback"]["outcome"], "useful");
    let head = || {
        harw_session_store::head(
            &TranscriptStore::new(&directory.join("transcripts")),
            &record.canonical_session,
        )
    };
    let before = head()?;
    let inspect = |slot: &str| memory(&home, slot, &["inspect", "--fact", FACT], "", None);
    let status = inspect(INSTANCE)?;
    assert_eq!(status["revision"], applied["revision"]);
    assert_eq!(status["correction_sequence"], applied["source"]["sequence"]);
    assert_eq!(status["feedback_sequence"], observed["source"]["sequence"]);
    assert_eq!(status["feedback"], observed["feedback"]);
    let other_status = inspect(sibling)?;
    for key in ["correction_sequence", "feedback_sequence", "feedback"] {
        assert!(other_status.get(key).is_none());
    }
    check_recall(&home, &open(INSTANCE)?, &reopened, NEW)?;

    // Even the original correction may be retried after feedback. It must
    // leave the rating in place, without another delivery or correction.
    for (action, path, text, preview, result) in [
        ("correct", &edit, &message, &change, &applied),
        ("feedback", &rating, &useful, &proposal, &observed),
    ] {
        let replay = review(action, path, text, Some(token(preview)?))?;
        assert_eq!(replay["state"], "already_observed");
        assert_eq!(replay["source"], result["source"]);
        assert!(replay["confirmation"].is_null());
        assert!(load_fact(&directory, &device)? == saved);
    }

    assert_eq!(inspect(INSTANCE)?, status);
    assert_eq!(head()?, before);
    let after_replay = open_fact_store(&directory, &saved)?;
    assert_eq!(after_replay.feedback(FACT), Some(usage));
    drop(after_replay);

    // Match the exact bytes, code, sender and transcript position of a
    // valid, still pending review. Only the instance and its evidence differ.
    let pending = root.path().join("pending.json");
    submit(INSTANCE, &pending, &useful)?;
    let confirm = review("feedback", &pending, &useful, None)?;
    assert_eq!(confirm["source"]["sequence"], before.next_sequence);
    let invalid = root.path().join("invalid.json");
    submit(sibling, &invalid, "Which day is my appointment?")?;
    submit(sibling, &invalid, "Thanks.")?;
    submit(sibling, &invalid, &useful)?;
    assert!(review("feedback", &invalid, &useful, None).is_err());
    assert!(review("feedback", &invalid, &useful, Some(token(&confirm)?)).is_err());

    // A genuinely newer message still cannot rate a superseded revision.
    let stale = format!("/fact-feedback {FACT} {code} 1 unhelpful");
    submit(INSTANCE, &invalid, &stale)?;
    assert!(review("feedback", &invalid, &stale, None).is_err());

    assert_eq!(inspect(INSTANCE)?, status);
    let active = load_fact(&directory, &device)?;
    assert!(active == saved);
    assert!(load_fact(&other, &device)? == sibling_before);
    let store = open_fact_store(&directory, &active)?;
    assert_eq!(store.path_for(FACT)?, generation);
    assert_eq!(fs::metadata(&generation)?.ino(), inode);
    assert_eq!(store.feedback(FACT), Some(usage));
    assert!(store.outcomes_all().is_empty());
    assert_eq!(
        store.read(FACT)?.ok_or("corrected fact")?.body,
        format!("{NEW}\n")
    );
    let sibling_store = open_fact_store(&other, &sibling_before)?;
    assert_eq!(
        sibling_store.read(FACT)?.ok_or("sibling fact")?.body,
        "Friday\n"
    );
    Ok(())
}

#[test]
fn fact_revocation_fences_pending_correction_and_feedback_across_restart() -> TestResult {
    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        remote,
        authhub,
        registry,
        record,
        ..
    } = owner_fixture(root.path())?;
    let host = remote.join("host");
    let epoch = NonZeroU64::new(RecordStore::new(&host).next_epoch()?).ok_or("initial epoch")?;
    let device = DeviceId::try_from_str(ORIGIN)?;
    let member = registry.owner_provisioning_membership(&device)?;
    drop(registry);
    let now = Timestamp::now();
    let open = || authhub.block_on(Target::open(&home, &device, Some(INSTANCE)));
    let (directory, send_revision) = {
        let owner = open()?;
        let ttl = now.checked_add(SignedDuration::from_secs(3600))?;
        (owner.instance_dir(), owner.apply_fixture_grant(ttl, SEND)?)
    };
    let expiry = now
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    let seed = seed_fact(&home, INSTANCE, &expiry, OLD)?;
    let code = seed["correction_code"].as_str().ok_or("missing code")?;
    let submit = |name: &str, text: &str| -> TestResult<std::path::PathBuf> {
        let receipt =
            write_completed_message(&directory, &record, instance(&record, epoch), &member, text)?;
        let path = root.path().join(name);
        fs::write(&path, receipt.encode_document()?)?;
        Ok(path)
    };
    let review = |action: &str, file: &Path, text: &str, confirm: Option<&str>| {
        let command = [
            action,
            "--source",
            file.to_str().ok_or("fixture receipt")?,
            "--allow-canonical-readership",
        ];
        memory(&home, INSTANCE, &command, text, confirm)
    };
    let inspect = || memory(&home, INSTANCE, &["inspect", "--fact", FACT], "", None);
    let head = || {
        harw_session_store::head(
            &TranscriptStore::new(&directory.join("transcripts")),
            &record.canonical_session,
        )
    };

    let edit = format!("/correct {FACT} {code} {NEW}");
    let first = submit("first.json", &edit)?;
    let initial_head = head()?;
    let preview = review("correct", &first, &edit, None)?;
    let applied = review("correct", &first, &edit, Some(token(&preview)?))?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["revision"], 2);
    assert_eq!(head()?, initial_head);
    let corrected = load_fact(&directory, &device)?;
    let generation = open_fact_store(&directory, &corrected)?.path_for(FACT)?;
    let inode = fs::metadata(&generation)?.ino();

    // Two completed turns can independently be reviewed against revision 2.
    let feedback = format!("/fact-feedback {FACT} {code} 2 useful");
    let rating = submit("rating.json", &feedback)?;
    let replacement = format!("/correct {FACT} {code} Wednesday");
    let update = submit("update.json", &replacement)?;
    let before = head()?;
    let proposed_rating = review("feedback", &rating, &feedback, None)?;
    let proposed_edit = review("correct", &update, &replacement, None)?;
    let pending = [
        ("feedback", &rating, &feedback, proposed_rating),
        ("correct", &update, &replacement, proposed_edit),
    ];
    let revoke = ["revoke", "--fact", FACT];
    let withdrawal = memory(&home, INSTANCE, &revoke, "", None)?;
    assert!(load_fact(&directory, &device)? == corrected);

    // Reopening alone leaves both previews valid. The prior correction can
    // still replay and supplies the next recall without another user turn.
    let successor = RecordStore::new(&host).next_epoch()?;
    assert!(successor > epoch.get());
    for (action, path, text, proposed) in &pending {
        let reopened = review(action, path, text, None)?;
        assert!(token(&reopened)? == token(proposed)?);
    }
    let retry = review("correct", &first, &edit, Some(token(&preview)?))?;
    assert_eq!(retry["state"], "already_observed");
    assert!(load_fact(&directory, &device)? == corrected);
    check_recall(&home, &open()?, &corrected, NEW)?;
    assert_eq!(head()?, before);

    // Revoke only the fact. Keep the device grant, receipts and local file.
    let result = memory(&home, INSTANCE, &revoke, "", Some(token(&withdrawal)?))?;
    assert_eq!(result["state"], "applied");
    let retired = load_fact(&directory, &device)?;
    assert!(retired.revoked);
    assert_eq!(retired.revision.get(), 3);
    assert!(json!(retired).get("correction").is_none());
    let generations = || {
        fs::read_dir(directory.join("memory-disclosures"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<std::collections::BTreeSet<_>>>()
    };
    let files = generations()?;
    let denied = || -> TestResult {
        let owner = open()?;
        let send = owner.with_current_catalog(|_, _| owner.current_send_grant())?;
        assert_eq!(send.revision, send_revision);
        assert!(check_recall(&home, &owner, &corrected, NEW).is_err());
        drop(owner);
        assert!(matches!(
            open_fact_store(&directory, &corrected),
            Err(HostError::Revoked)
        ));
        assert!(review("correct", &first, &edit, Some(token(&preview)?)).is_err());
        for (action, path, text, proposed) in &pending {
            assert!(review(action, path, text, None).is_err());
            assert!(review(action, path, text, Some(token(proposed)?)).is_err());
        }
        let status = inspect()?;
        assert_eq!(status["authorization"], "revoked");
        assert_eq!(status["local_artifacts"], "present");
        assert_eq!(status["corrections_opted_in"], false);
        for key in ["correction_sequence", "feedback_sequence", "feedback"] {
            assert!(status.get(key).is_none());
        }
        assert!(load_fact(&directory, &device)? == retired);
        assert_eq!(generations()?, files);
        assert_eq!(fs::metadata(&generation)?.ino(), inode);
        assert_eq!(head()?, before);
        Ok(())
    };
    denied()?;
    assert!(RecordStore::new(&host).next_epoch()? > successor);
    denied()
}

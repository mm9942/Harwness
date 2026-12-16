//! Exercise the memory commands against the cycle fixture's real catalog,
//! grant, transcript and FactStore. The private AuthHub stub serves only a key.

use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

use clap::Parser as _;

use super::*;
use crate::personal_uia_memory::{RecallDirectory, memory_command_fixture};

#[path = "restart.rs"]
mod restart;

const FACT: &str = "fixture-calendar";
const OLD: &str = "Monday";
const NEW: &str = "Tuesday";
const SEND: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
];

fn token(preview: &Value) -> TestResult<&str> {
    assert_eq!(preview["state"], "preview");
    Ok(preview["confirmation"]
        .as_str()
        .ok_or("missing review token")?)
}

fn memory(
    home: &Path,
    slot: &str,
    action: &[&str],
    body: &str,
    confirmation: Option<&str>,
) -> TestResult<Value> {
    memory_for(home, ORIGIN, slot, action, body, confirmation)
}

fn memory_for(
    home: &Path,
    device: &str,
    slot: &str,
    action: &[&str],
    body: &str,
    confirmation: Option<&str>,
) -> TestResult<Value> {
    let mut args = vec![
        "harw",
        "--home",
        home.to_str().ok_or("fixture home")?,
        "uia",
        "memory",
        "--device",
        device,
        "--instance",
        slot,
    ];
    args.extend_from_slice(action);
    if let Some(token) = confirmation {
        args.extend(["--confirm", token]);
    }
    let cli = Cli::try_parse_from(args)?;
    let Some(Command::Uia {
        action: UiaAction::Memory(args),
    }) = cli.command
    else {
        return Err("expected memory command".into());
    };
    Ok(memory_command_fixture(
        &cli.global,
        args,
        home,
        body.as_bytes(),
    )?)
}

fn seed_fact(home: &Path, slot: &str, expiry: &str, body: &str) -> TestResult<Value> {
    seed_fact_for(home, ORIGIN, slot, expiry, body)
}

fn seed_fact_for(
    home: &Path,
    device: &str,
    slot: &str,
    expiry: &str,
    body: &str,
) -> TestResult<Value> {
    let grant = [
        "grant",
        "--fact",
        FACT,
        "--expires-at",
        expiry,
        "--allow-canonical-readership",
        "--allow-corrections",
    ];
    let preview = memory_for(home, device, slot, &grant, body, None)?;
    memory_for(home, device, slot, &grant, body, Some(token(&preview)?))
}

#[test]
fn incremental_correction_tracks_completed_turns_across_restart_and_forget() -> TestResult {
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
    let member = registry.owner_provisioning_membership(&DeviceId::try_from_str(ORIGIN)?)?;
    let now = Timestamp::now();
    let ttl = now.checked_add(SignedDuration::from_secs(3600))?;
    let sibling_id = add_instance_with_grant(&remote, &record, &member, epoch, ttl)?;
    let sibling = authhub.block_on(Target::open(
        &home,
        &member.device,
        Some(sibling_id.as_str()),
    ))?;
    let sibling_dir = sibling.instance_dir();
    DirBuilder::new()
        .mode(0o700)
        .create(sibling_dir.join("transcripts"))?;
    let owner = authhub.block_on(Target::open(&home, &member.device, Some(INSTANCE)))?;
    let send_revision = owner.apply_fixture_grant(ttl, SEND)?;
    let directory = owner.instance_dir();
    drop(owner);

    let expiry = now
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    let seed = |slot: &str| seed_fact(&home, slot, &expiry, OLD);
    let initial = seed(INSTANCE)?;
    let code = initial["correction_code"].as_str().ok_or("missing code")?;
    let other = seed(sibling_id.as_str())?;
    assert_ne!(other["correction_code"], initial["correction_code"]);
    let source = root.path().join("correction.json");
    let review = |row: &AssistantOwnerWorkReference, text: &str, confirm: Option<&str>| {
        fs::write(&source, row.encode_document()?)?;
        let correct = [
            "correct",
            "--source",
            source.to_str().ok_or("fixture source")?,
            "--allow-canonical-readership",
        ];
        memory(&home, INSTANCE, &correct, text, confirm)
    };
    let turn = |text: &str| {
        let current = RecordStore::new(&host).durable_epoch()?;
        write_completed_message(
            &directory,
            &record,
            instance(&record, current),
            &member,
            text,
        )
    };
    let reopen = |path: &Path| -> TestResult<RecallDirectory> {
        Ok(RecallDirectory::new(
            path.to_owned(),
            Arc::new(open_private(path)?),
        ))
    };
    let read =
        |slot: &RecallDirectory| slot.with_current_disclosure(&member.device, FACT, |_| Ok(()));
    let inspect = || memory(&home, INSTANCE, &["inspect", "--fact", FACT], "", None);
    let mounted = reopen(&directory)?;
    let baseline = read(&mounted)?;
    let message = format!("/correct {FACT} {code} {NEW}");
    let hypothetical = format!("What if I wrote {message}?");
    assert!(review(&turn(&hypothetical)?, &hypothetical, None).is_err());
    let foreign = write_completed_message(
        &sibling_dir,
        sibling.record(),
        instance(sibling.record(), epoch),
        &member,
        &message,
    )?;
    assert!(review(&foreign, &message, None).is_err());

    // Identical text on two distinct completed turns requires two independent
    // decisions. A preview for one cannot approve the other or change the fact.
    let first = turn(&message)?;
    let repeated = turn(&message)?;
    // A second device of the same owner can send the same bytes, but it
    // cannot supply a correction receipt for the original device's grant.
    let peer = registry.owner_provisioning_membership(&DeviceId::try_from_str(OTHER_DEVICE)?)?;
    authhub
        .block_on(Target::open(&home, &peer.device, Some(INSTANCE)))?
        .apply_fixture_grant(ttl, SEND)?;
    let peer_turn = write_completed_message(
        &directory,
        &record,
        instance(&record, epoch),
        &peer,
        &message,
    )?;
    assert!(review(&peer_turn, &message, None).is_err());
    let first_preview = review(&first, &message, None)?;
    let stale = review(&repeated, &message, None)?;
    assert_ne!(token(&first_preview)?, token(&stale)?);
    assert!(
        review(&repeated, &message, Some(token(&first_preview)?))
            .unwrap_err()
            .to_string()
            .contains(INVALID_CONFIRMATION)
    );
    assert!(read(&mounted)? == baseline);
    let applied = review(&first, &message, Some(token(&first_preview)?))?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["revision"], 2);
    assert_eq!(applied["source"]["sequence"], 3);
    assert_eq!(applied["source"]["user_message"], json!(first.user_message));
    assert_eq!(applied["expires_at"], initial["expires_at"]);
    assert!(
        review(&repeated, &message, Some(token(&stale)?))
            .unwrap_err()
            .to_string()
            .contains(INVALID_CONFIRMATION)
    );
    let changed = read(&mounted)?;
    let generation = mounted.open_facts(&changed)?.path_for(FACT)?;
    let inode = fs::metadata(&generation)?.ino();

    let equal = review(&repeated, &message, None)?;
    let checked = review(&repeated, &message, Some(token(&equal)?))?;
    assert_eq!(checked["state"], "observed");
    assert_eq!(checked["revision"], applied["revision"]);
    assert_eq!(checked["fact_digest"], applied["fact_digest"]);
    assert_eq!(checked["source"]["sequence"], 6);
    assert_eq!(
        checked["source"]["user_message"],
        json!(repeated.user_message)
    );
    assert_ne!(checked["source"]["witness"], applied["source"]["witness"]);
    drop(mounted);

    // Reopen both the coordinator and the disclosure directory. Only the
    // exact latest receipt can replay. The active fact file is unchanged.
    let successor = NonZeroU64::new(RecordStore::new(&host).next_epoch()?).ok_or("next epoch")?;
    assert!(successor > epoch);
    let restarted = reopen(&directory)?;
    let current = read(&restarted)?;
    assert_eq!(inspect()?["authorization"], "matches");
    assert_eq!(json!(current)["correction"]["last"], checked["source"]);
    let receipt = read_persistent_uia_completed_receipt(
        &PersonalUiaCatalog::open(&directory.join("catalog"))?,
        &record,
        &TranscriptStore::new(&directory.join("transcripts")),
        &member,
        PersonalUiaReceiptRequest {
            client_request_id: &repeated.client_request_id,
            user_message: &repeated.user_message,
            assistant_message: &repeated.assistant_message,
            text_digest: repeated.text_digest,
        },
    )?;
    assert_eq!(
        checked["source"]["witness"],
        json!(receipt.witness_digest())
    );
    let replay = review(&repeated, &message, Some(token(&equal)?))?;
    assert_eq!(replay["state"], "already_observed");
    assert_eq!(replay["source"], checked["source"]);
    assert!(replay["confirmation"].is_null() && replay["replacement_preview"].is_null());
    assert!(review(&first, &message, None).is_err());
    assert!(read(&restarted)? == current);
    let store = restarted.open_facts(&current)?;
    assert_eq!(store.path_for(FACT)?, generation);
    assert_eq!(fs::metadata(&generation)?.ino(), inode);
    assert_eq!(
        store.read(FACT)?.ok_or("corrected fact")?.body,
        format!("{NEW}\n")
    );
    drop(store);

    // Changing only the send grant revision invalidates a pending decision.
    let next_text = format!("/correct {FACT} {code} Wednesday");
    let pending = turn(&next_text)?;
    let preview = review(&pending, &next_text, None)?;
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&directory.join("grants"))?,
        instance(&record, successor),
        registry,
    )?;
    grants.grant(&member, Some(send_revision), ttl, SEND)?;
    assert!(review(&pending, &next_text, Some(token(&preview)?)).is_err());
    assert_eq!(inspect()?["authorization"], "blocked");
    assert!(read(&restarted)? == current);
    let forget = ["forget", "--fact", FACT];
    let withdrawal = memory(&home, INSTANCE, &forget, "", None)?;
    memory(&home, INSTANCE, &forget, "", Some(token(&withdrawal)?))?;
    assert!(RecordStore::new(&host).next_epoch()? > successor.get());
    let retired = inspect()?;
    assert_eq!(retired["authorization"], "revoked");
    assert_eq!(retired["local_artifacts"], "none_found");
    assert!(!generation.exists() && restarted.open_facts(&current).is_err());

    let fresh = seed(INSTANCE)?;
    assert_ne!(fresh["correction_code"], initial["correction_code"]);
    assert!(review(&repeated, &message, None).is_err());
    assert!(review(&pending, &next_text, None).is_err());
    let new_code = fresh["correction_code"]
        .as_str()
        .ok_or("missing fresh code")?;
    let valid = format!("/correct {FACT} {new_code} Thursday");
    let completed = turn(&valid)?;
    let next = review(&completed, &valid, None)?;
    assert_eq!(next["state"], "preview");
    let incomplete = write_fixture_message(
        &directory,
        &record,
        instance(&record, RecordStore::new(&host).durable_epoch()?),
        &member,
        &valid,
        false,
    )?;
    assert!(review(&incomplete, &valid, None).is_err());
    let unchanged = inspect()?;
    assert_eq!(unchanged["authorization"], "matches");
    assert_eq!(unchanged["revision"], fresh["revision"]);
    let accepted = review(&completed, &valid, Some(token(&next)?))?;
    assert_eq!(accepted["state"], "applied");
    assert_eq!(accepted["revision"], next["revision"]);
    let active = read(&restarted)?;
    let replacement = restarted.open_facts(&active)?.read(FACT)?;
    assert_eq!(replacement.ok_or("reseeded fact")?.body, "Thursday\n");
    let untouched = reopen(&sibling_dir)?;
    let sibling_fact = read(&untouched)?;
    assert_eq!(json!(sibling_fact.fact_digest), other["fact_digest"]);
    let fact = untouched.open_facts(&sibling_fact)?.read(FACT)?;
    assert_eq!(fact.ok_or("sibling fact")?.body, format!("{OLD}\n"));
    Ok(())
}

#[test]
fn reviewed_fact_feedback_tracks_one_exact_revision_and_never_rewrites_it() -> TestResult {
    check_reviewed_feedback(false)
}

#[test]
fn followed_fact_feedback_requires_the_current_profile_before_reconciliation() -> TestResult {
    check_reviewed_feedback(true)
}

fn check_reviewed_feedback(follow: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        remote,
        authhub,
        registry,
        profile,
        ..
    } = owner_fixture(root.path())?;
    if follow {
        enable_profile_follow(&home)?;
    }
    let host = remote.join("host");
    let epoch = NonZeroU64::new(RecordStore::new(&host).next_epoch()?).ok_or("initial epoch")?;
    let member = registry.owner_provisioning_membership(&DeviceId::try_from_str(ORIGIN)?)?;
    let now = Timestamp::now();
    let ttl = now.checked_add(SignedDuration::from_secs(3600))?;
    let owner = authhub.block_on(Target::open(&home, &member.device, Some(INSTANCE)))?;
    let record = owner.record().clone();
    assert_eq!(record.profile_policy.is_some(), follow);
    let send_revision = owner.apply_fixture_grant(ttl, SEND)?;
    let directory = owner.instance_dir();
    drop(owner);
    let expiry = now
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    let grant = [
        "grant",
        "--fact",
        FACT,
        "--expires-at",
        &expiry,
        "--allow-canonical-readership",
        "--allow-corrections",
    ];
    let preview = memory(&home, INSTANCE, &grant, OLD, None)?;
    let initial = memory(&home, INSTANCE, &grant, OLD, Some(token(&preview)?))?;
    let code = initial["correction_code"].as_str().ok_or("missing code")?;
    let inspect = || memory(&home, INSTANCE, &["inspect", "--fact", FACT], "", None);
    let turn = |text: &str| {
        let current = RecordStore::new(&host).durable_epoch()?;
        write_completed_message(
            &directory,
            &record,
            instance(&record, current),
            &member,
            text,
        )
    };
    let source = root.path().join("feedback.json");
    let review =
        |action: &str, row: &AssistantOwnerWorkReference, text: &str, confirm: Option<&str>| {
            fs::write(&source, row.encode_document()?)?;
            let command = [
                action,
                "--source",
                source.to_str().ok_or("fixture source")?,
                "--allow-canonical-readership",
            ];
            memory(&home, INSTANCE, &command, text, confirm)
        };
    let feedback = |row: &AssistantOwnerWorkReference, text: &str, confirm: Option<&str>| {
        review("feedback", row, text, confirm)
    };
    let message = format!("/correct {FACT} {code} {NEW}");
    let first = turn(&message)?;
    let edit = review("correct", &first, &message, None)?;
    let edited = review("correct", &first, &message, Some(token(&edit)?))?;
    assert_eq!(edited["revision"], 2);
    let stale = format!("/fact-feedback {FACT} {code} 1 useful");
    assert!(feedback(&turn(&stale)?, &stale, None).is_err());
    let yes = format!("/fact-feedback {FACT} {code} 2 useful");
    let no = format!("/fact-feedback {FACT} {code} 2 unhelpful");
    let earlier = turn(&yes)?;
    let selected = turn(&yes)?;
    let later = turn(&no)?;
    assert!(review("correct", &selected, &yes, None).is_err());
    assert!(feedback(&first, &message, None).is_err());
    assert!(feedback(&selected, &no, None).is_err());
    let peer = registry.owner_provisioning_membership(&DeviceId::try_from_str(OTHER_DEVICE)?)?;
    let foreign =
        write_completed_message(&directory, &record, instance(&record, epoch), &peer, &yes)?;
    assert!(feedback(&foreign, &yes, None).is_err());

    let proposed = feedback(&selected, &yes, None)?;
    let no_consent = [
        "feedback",
        "--source",
        source.to_str().ok_or("fixture source")?,
    ];
    assert!(memory(&home, INSTANCE, &no_consent, &yes, None).is_err());
    assert_eq!(proposed["action"], "feedback");
    assert_eq!(proposed["feedback"], "useful");
    assert!(proposed["replacement_preview"].is_null());
    assert_eq!(
        proposed["source"]["user_message"],
        json!(selected.user_message)
    );
    assert_ne!(token(&proposed)?, token(&feedback(&earlier, &yes, None)?)?);
    assert!(feedback(&earlier, &yes, Some(token(&proposed)?)).is_err());
    assert!(feedback(&selected, &yes, Some(token(&edit)?)).is_err());
    let pending = feedback(&later, &no, None)?;
    let mounted = RecallDirectory::new(directory.clone(), Arc::new(open_private(&directory)?));
    let read = || mounted.with_current_disclosure(&member.device, FACT, |_| Ok(()));
    let current = read()?;
    assert!(json!(current)["correction"].get("feedback").is_none());
    let generation = mounted.open_facts(&current)?.path_for(FACT)?;
    let inode = fs::metadata(&generation)?.ino();
    let original = fs::read(&generation)?;
    fs::write(&generation, [0xff_u8])?;
    assert!(feedback(&selected, &yes, None).is_err());
    assert!(feedback(&selected, &yes, Some(token(&proposed)?)).is_err());
    assert!(read()? == current);
    assert!(inspect()?.get("feedback").is_none());
    fs::write(&generation, &original)?;
    let observed = feedback(&selected, &yes, Some(token(&proposed)?))?;
    assert_eq!(observed["state"], "observed");
    assert_eq!(observed["revision"], edited["revision"]);
    assert_eq!(observed["fact_digest"], edited["fact_digest"]);
    assert_eq!(observed["expires_at"], edited["expires_at"]);
    assert_eq!(json!(read()?)["correction"]["last"], edited["source"]);
    assert!(feedback(&earlier, &yes, None).is_err());
    assert!(feedback(&later, &no, Some(token(&pending)?)).is_err());

    let successor = NonZeroU64::new(RecordStore::new(&host).next_epoch()?).ok_or("restart")?;
    assert!(successor > epoch);
    let inspected = inspect()?;
    assert_eq!(inspected["feedback"], "useful");
    for hidden in ["source", "witness", "fact_digest", "correction_code"] {
        assert!(inspected.get(hidden).is_none());
    }
    fs::write(&generation, [0xff_u8])?;
    assert!(feedback(&selected, &yes, Some(token(&proposed)?)).is_err());
    fs::write(&generation, &original)?;
    let retry = feedback(&selected, &yes, Some(token(&proposed)?))?;
    assert_eq!(retry["state"], "already_observed");
    assert_eq!(retry["source"], observed["source"]);
    let replacement = feedback(&later, &no, None)?;
    if follow {
        // Profile selection changed before gateway reconciliation. The original
        // model is still installed and the catalog, fact and send grant are unchanged.
        let profile_file = profile.join("config.toml");
        let defaults = fs::read_to_string(&profile_file)?;
        fs::write(
            &profile_file,
            format!(
                "{defaults}uia_provider = {PERSONAL_PROVIDER:?}\nuia_model = {PERSONAL_MODEL:?}\n"
            ),
        )?;
        let before = read()?;
        assert!(feedback(&selected, &yes, Some(token(&proposed)?)).is_err());
        assert!(feedback(&later, &no, None).is_err());
        assert!(feedback(&later, &no, Some(token(&replacement)?)).is_err());
        assert!(read()? == before);
        let blocked = inspect()?;
        assert_eq!(blocked["authorization"], "blocked");
        assert!(blocked.get("feedback").is_none());
        assert!(blocked.get("correction_sequence").is_none());
        assert!(blocked.get("feedback_sequence").is_none());
        fs::write(&profile_file, defaults)?;
        assert_eq!(inspect()?["feedback"], "useful");
    }
    let replaced = feedback(&later, &no, Some(token(&replacement)?))?;
    assert_eq!(replaced["state"], "observed");
    let latest = inspect()?;
    assert_eq!(latest["feedback"], "unhelpful");
    assert_eq!(latest["feedback_sequence"], replaced["source"]["sequence"]);
    assert_eq!(latest["correction_sequence"], edited["source"]["sequence"]);
    assert_eq!(fs::metadata(&generation)?.ino(), inode);
    assert_eq!(fs::read(&generation)?, original);
    assert!(feedback(&selected, &yes, None).is_err());

    let fresh = turn(&yes)?;
    let pending = feedback(&fresh, &yes, None)?;
    let next = format!("/correct {FACT} {code} Wednesday");
    let update = turn(&next)?;
    let edit = review("correct", &update, &next, None)?;
    let updated = review("correct", &update, &next, Some(token(&edit)?))?;
    assert_eq!(updated["revision"], 3);
    let current = inspect()?;
    assert_eq!(
        current["correction_sequence"],
        updated["source"]["sequence"]
    );
    assert!(current.get("feedback_sequence").is_none());
    assert!(current.get("feedback").is_none());
    assert!(feedback(&fresh, &yes, Some(token(&pending)?)).is_err());
    let third = format!("/fact-feedback {FACT} {code} 3 useful");
    let row = turn(&third)?;
    let accepted = feedback(&row, &third, None)?;
    feedback(&row, &third, Some(token(&accepted)?))?;
    assert_eq!(inspect()?["feedback"], "useful");
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&directory.join("grants"))?,
        instance(&record, successor),
        registry,
    )?;
    grants.grant(&member, Some(send_revision), ttl, SEND)?;
    assert!(feedback(&row, &third, None).is_err());
    let blocked = inspect()?;
    assert_eq!(blocked["authorization"], "blocked");
    assert!(blocked.get("feedback").is_none());
    assert!(blocked.get("correction_sequence").is_none());
    assert!(blocked.get("feedback_sequence").is_none());
    let forget = ["forget", "--fact", FACT];
    let withdrawal = memory(&home, INSTANCE, &forget, "", None)?;
    memory(&home, INSTANCE, &forget, "", Some(token(&withdrawal)?))?;
    assert!(json!(read()?).get("correction").is_none());
    assert!(inspect()?.get("feedback").is_none());
    Ok(())
}

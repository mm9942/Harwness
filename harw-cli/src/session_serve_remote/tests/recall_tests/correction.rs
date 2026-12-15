//! Extends the existing production Onion fixture with committed correction evidence.

use super::*;

const FACT: &str = "fixture-correction";
const OLD: &str = "fixture local standard time";
const NEW: &str = "fixture coordinated universal time";

pub(super) type Replay = Box<dyn FnOnce() -> Result<(), String> + Send>;

pub(super) async fn commit(
    root: &Path,
    home: &Path,
    owner: &NodeId,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    connection: &mut AssistantConversationConnection,
    requests: &mut mpsc::Receiver<Value>,
    cancel: &ConnectCancellation,
) -> TestResult<Replay> {
    let global = crate::cli::GlobalArgs {
        home: Some(home.to_path_buf()),
        ..Default::default()
    };
    let device = owner.as_str().to_owned();
    let seed_global = global.clone();
    let seed_device = device.clone();
    let code = tokio::task::spawn_blocking(move || {
        crate::personal_uia_memory::seed_correction_fixture(&seed_global, &seed_device, FACT, OLD)
    })
    .await??;
    let directive = format!("/correct {FACT} {code} {NEW}");
    let page = connection
        .history(instance, revision, None, NonZeroU16::MIN, cancel)
        .await?;
    assert!(page.can_submit);
    let intent = connection.prepare_submit(instance, revision, &directive)?;
    let receipt = intent.receipt_handle();
    assert!(matches!(
        connection.submit_prepared(intent, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    next_request(requests).await?;
    let source = root.join("correction-receipt.json");
    fs::write(
        &source,
        receipt.export_owner_work_reference()?.encode_document()?,
    )?;
    let replay = tokio::task::spawn_blocking(move || -> Result<Replay, String> {
        use crate::personal_uia_memory::run_correction_json;
        let preview = run_correction_json(
            &global,
            &device,
            None,
            &source,
            true,
            None,
            directive.as_bytes(),
        )?;
        assert_eq!(preview["state"], "preview");
        assert_eq!(preview["revision"], 2);
        assert_eq!(preview["replacement_preview"], format!("{NEW}\n"));
        let token = preview["confirmation"]
            .as_str()
            .ok_or("test correction token missing")?;
        let tampered = format!("{directive} today");
        assert!(
            run_correction_json(
                &global,
                &device,
                None,
                &source,
                true,
                Some(token),
                tampered.as_bytes()
            )
            .is_err()
        );
        let applied = run_correction_json(
            &global,
            &device,
            None,
            &source,
            true,
            Some(token),
            directive.as_bytes(),
        )?;
        assert_eq!(applied["state"], "applied");
        let token = token.to_owned();
        let check = move || -> Result<(), String> {
            let retry = run_correction_json(
                &global,
                &device,
                None,
                &source,
                true,
                Some(&token),
                directive.as_bytes(),
            )?;
            assert_eq!(retry["state"], "already_observed");
            assert_eq!(retry["revision"], applied["revision"]);
            assert_eq!(retry["source"], applied["source"]);
            assert_eq!(retry["fact_digest"], applied["fact_digest"]);
            assert!(retry["replacement_preview"].is_null());
            Ok(())
        };
        // Repeat the same owner command before and after the host restart.
        check()?;
        Ok(Box::new(check))
    })
    .await??;
    Ok(replay)
}

pub(super) fn combined_request() -> String {
    format!("/recall+persona {FACT} What was corrected?")
}

pub(super) async fn assert_recalled_after_restart(
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    connection: &mut AssistantConversationConnection,
    requests: &mut mpsc::Receiver<Value>,
    cancel: &ConnectCancellation,
) -> TestResult {
    let text = format!("/recall {FACT} What was corrected?");
    assert!(matches!(
        submit(connection, instance, revision, &text, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    let payload = next_request(requests).await?;
    assert_corrected_projection(&payload)?;
    assert!(!payload.to_string().contains("personal.persona"));
    Ok(())
}

pub(super) fn assert_corrected_projection(payload: &Value) -> TestResult {
    let messages = payload["messages"]
        .as_array()
        .ok_or("missing provider messages")?;
    let recall = messages
        .iter()
        .find(|msg| msg["content"].to_string().contains("personal.recall"))
        .ok_or("missing dedicated recall data")?;
    assert_eq!(recall["role"], "user");
    // The correction also appeared as user text. Only its dedicated data
    // projection proves that the approved memory revision reached the model.
    let content = recall["content"].to_string();
    assert!(content.contains("trust=Data") && content.contains(NEW));
    assert!(!content.contains(OLD));
    assert!(!content.contains(APPROVED_BODY));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forget_retries_an_interrupted_correction_draft_without_revision_churn() -> TestResult {
    use clap::Parser as _;
    use std::os::unix::fs::MetadataExt as _;

    use crate::{
        cli::{Cli, Command, UiaAction},
        personal_uia_grant::Target,
        personal_uia_memory::memory_command_fixture,
        personal_uia_provision::INVALID_CONFIRMATION,
    };

    fn token(report: &Value) -> TestResult<&str> {
        Ok(report["confirmation"]
            .as_str()
            .ok_or("missing preview token")?)
    }

    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    if profile != home.join("profiles/default") {
        return Err("recall fixture needs the default profile and no HARW_PROFILE override".into());
    }
    write_model_profile(&home, &profile, "127.0.0.1:39101".parse()?)?;
    let gateway = wrapped_node("forget-gateway", 40)?;
    let phone = wrapped_node("forget-phone", 41)?;
    let device = DeviceId::try_from_str(phone.id.as_str())?;
    let tenant = TenantId::try_from_str("forget-tenant")?;
    let remote = profile
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote");
    let state = remote.join(STORE);
    let host = remote.join("host");
    for path in [
        &remote,
        &host,
        &state,
        &state.join("catalog"),
        &state.join("grants"),
        &state.join("transcripts"),
    ] {
        private_dir(path)?;
    }
    let _ = enroll_devices(&remote, &tenant, &[(&phone, device.clone(), OWNER, 1)])?;
    let (_, record) = publish_catalog(&home, &profile, &state, &gateway, &tenant)?;
    fixture_key(
        &remote.join(CONFIG_FILE),
        &serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;
    let _socket = persona::owner_socket(&home, &gateway)?;
    let epoch = RecordStore::new(&host).next_epoch()?;
    let instance = record.instance.instance_id.as_str().to_owned();
    let owner = Target::open(&home, &device, Some(&instance)).await?;
    let now = Timestamp::now();
    owner.apply_fixture_grant(
        now.checked_add(SignedDuration::from_secs(3600))?,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?;
    let disclosures = owner.instance_dir().join("memory-disclosures");
    drop(owner);

    tokio::task::spawn_blocking(move || -> TestResult {
        let run = |action: &[&str], body: &str, confirm: Option<&str>| -> TestResult<Value> {
            let mut argv = vec![
                "harw",
                "--home",
                home.to_str().ok_or("fixture home")?,
                "uia",
                "memory",
                "--device",
                device.as_str(),
                "--instance",
                &instance,
            ];
            argv.extend_from_slice(action);
            if let Some(token) = confirm {
                argv.extend(["--confirm", token]);
            }
            let cli = Cli::try_parse_from(argv)?;
            let Some(Command::Uia {
                action: UiaAction::Memory(args),
            }) = cli.command
            else {
                return Err("expected owner memory command".into());
            };
            Ok(memory_command_fixture(
                &cli.global,
                args,
                &home,
                body.as_bytes(),
            )?)
        };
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
        let inspect = ["inspect", "--fact", FACT];
        let forget = ["forget", "--fact", FACT];
        let seed = run(&grant, OLD, None)?;
        let applied = run(&grant, OLD, Some(token(&seed)?))?;
        assert!(applied["correction_code"].is_string());

        // Recreate the private tmp file left between sync and rename. A
        // second link makes unlink fail after the durable revocation.
        let slot_for = |name| -> TestResult<ContentDigest> {
            Ok(ContentDigest::of(&serde_json::to_vec(&(
                "harw.personal-uia.memory-slot/v1",
                &device,
                name,
            ))?))
        };
        let slot = slot_for(FACT)?;
        let sibling = slot_for("unrelated-fact")?;
        let row = disclosures.join(format!("{slot}.json"));
        let draft = disclosures.join(format!(".{slot}.json.1.2.0123456789abcdef.tmp"));
        let other = disclosures.join(format!(".{slot}.json.1.2.backup.tmp"));
        let sibling = disclosures.join(format!(".{sibling}.json.1.2.0123456789abcdef.tmp"));
        let alias = home.join("held-draft");
        fixture_key(&draft, &fs::read(&row)?)?;
        fixture_key(&other, b"unrelated file")?;
        fixture_key(&sibling, b"another fact")?;
        fs::hard_link(&draft, &alias)?;
        let pending = run(&forget, "", None)?;
        assert!(
            run(&forget, "", Some(token(&pending)?))
                .unwrap_err()
                .to_string()
                .contains("unvollständig")
        );
        let resumed = RecordStore::new(&host).next_epoch()?;
        assert!(resumed > epoch);
        let interrupted = run(&inspect, "", None)?;
        assert_eq!(interrupted["authorization"], "revoked");
        assert_eq!(interrupted["revision"], pending["revision"]);
        assert_eq!(interrupted["local_artifacts"], "present");
        assert_eq!(interrupted["corrections_opted_in"], false);
        fs::remove_file(alias)?;
        assert!(
            run(&forget, "", Some(token(&pending)?))
                .unwrap_err()
                .to_string()
                .contains(INVALID_CONFIRMATION)
        );
        assert!(draft.is_file());
        let retry = run(&forget, "", None)?;
        let done = run(&forget, "", Some(token(&retry)?))?;
        assert!(!draft.exists());
        assert_eq!(fs::read(&other)?, b"unrelated file");
        assert_eq!(fs::read(&sibling)?, b"another fact");
        let retired = fs::metadata(&row)?.ino();
        assert!(RecordStore::new(&host).next_epoch()? > resumed);
        let clean = run(&inspect, "", None)?;
        assert_eq!(clean["local_artifacts"], "none_found");
        let repeat = run(&forget, "", None)?;
        assert_eq!(repeat["revision"], done["revision"]);
        let unchanged = run(&forget, "", Some(token(&repeat)?))?;
        assert_eq!(unchanged["revision"], done["revision"]);
        assert_eq!(fs::metadata(&row)?.ino(), retired);
        assert_eq!(run(&inspect, "", None)?, clean);

        // A no-op review cannot delete a new draft or a fresh grant.
        fixture_key(&draft, b"new interrupted write")?;
        assert!(run(&forget, "", Some(token(&repeat)?)).is_err());
        assert!(draft.is_file());
        let newer = run(&grant, NEW, None)?;
        let active = run(&grant, NEW, Some(token(&newer)?))?;
        assert_ne!(active["correction_code"], applied["correction_code"]);
        assert!(run(&forget, "", Some(token(&repeat)?)).is_err());
        assert_eq!(run(&inspect, "", None)?["authorization"], "matches");
        Ok(())
    })
    .await?
}

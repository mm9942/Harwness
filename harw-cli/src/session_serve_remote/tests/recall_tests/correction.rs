//! Extends the existing production Onion fixture with committed correction evidence.

use super::*;

const FACT: &str = "fixture-correction";
const OLD: &str = "fixture local standard time";
const NEW: &str = "fixture coordinated universal time";

pub(super) async fn commit(
    root: &Path,
    home: &Path,
    owner: &NodeId,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    connection: &mut AssistantConversationConnection,
    requests: &mut mpsc::Receiver<Value>,
    cancel: &ConnectCancellation,
) -> TestResult {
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
    tokio::task::spawn_blocking(move || -> Result<(), String> {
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
        let retry = run_correction_json(
            &global,
            &device,
            None,
            &source,
            true,
            Some(token),
            directive.as_bytes(),
        )?;
        assert_eq!(retry["state"], "already_observed");
        assert_eq!(retry["revision"], applied["revision"]);
        assert_eq!(retry["source"], applied["source"]);
        Ok(())
    })
    .await??;
    Ok(())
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
    let messages = payload["messages"]
        .as_array()
        .ok_or("missing provider messages")?;
    let recall = messages
        .iter()
        .find(|msg| msg["content"].to_string().contains("personal.recall"))
        .ok_or("missing dedicated recall data")?;
    assert_eq!(recall["role"], "user");
    assert!(recall["content"].to_string().contains(NEW));
    assert!(!recall["content"].to_string().contains(OLD));
    Ok(())
}

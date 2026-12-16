//! Exercise an independent Owner disclosure on the ordinary authenticated
//! conversation. The only model is the fixture's loopback HTTP server.

use clap::Parser as _;

use super::*;

const FACT: &str = "owner-marker";
const MARKER: &str = "synthetic silver compass";
const QUESTION: &str = "What is my owner marker?";
const EXPLICIT: &str = "/recall owner-marker What is my owner marker?";

// Run the actual CLI parser and review path with a private test home and
// synthetic stdin. Its local runtime must run on a blocking worker.
pub(super) fn command(
    home: &Path,
    device: &str,
    instance: &str,
    action: &[&str],
    body: &str,
    confirm: Option<&str>,
) -> TestResult<Value> {
    use crate::cli::{Cli, Command, UiaAction};

    let mut argv = vec![
        "harw",
        "--home",
        home.to_str().ok_or("fixture home")?,
        "uia",
        "memory",
        "--device",
        device,
        "--instance",
        instance,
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
    Ok(crate::personal_uia_memory::memory_command_fixture(
        &cli.global,
        args,
        home,
        body.as_bytes(),
    )?)
}

enum Change {
    Grant,
    Revoke,
}

async fn change(
    home: &Path,
    owner: &NodeId,
    instance: &AssistantInstanceRef,
    change: Change,
) -> TestResult {
    let home = home.to_path_buf();
    let device = owner.as_str().to_owned();
    let instance = instance.key.instance_id.as_str().to_owned();
    tokio::task::spawn_blocking(move || -> TestResult {
        let expiry = Timestamp::now()
            .checked_add(SignedDuration::from_secs(1800))?
            .to_string();
        let grant = [
            "grant",
            "--fact",
            FACT,
            "--expires-at",
            &expiry,
            "--allow-canonical-readership",
        ];
        let revoke = ["revoke", "--fact", FACT];
        let (action, body, revision, expected) = match change {
            Change::Grant => (grant.as_slice(), MARKER, 1, "matches"),
            Change::Revoke => (revoke.as_slice(), "", 2, "revoked"),
        };
        let run = |token| command(&home, &device, &instance, action, body, token);
        let preview = run(None)?;
        assert_eq!(preview["state"], "preview");
        let token = preview["confirmation"]
            .as_str()
            .ok_or("missing preview token")?;
        let applied = run(Some(token))?;
        assert_eq!(applied["state"], "applied");
        assert_eq!(applied["revision"], revision);
        let status = command(
            &home,
            &device,
            &instance,
            &["inspect", "--fact", FACT],
            "",
            None,
        )?;
        assert_eq!(status["revision"], revision);
        assert_eq!(status["authorization"], expected);
        // A revoke must block disclosure while the fact still exists.
        assert_eq!(status["local_artifacts"], "present");
        for report in [preview, applied, status] {
            assert!(!report.to_string().contains(MARKER));
        }
        Ok(())
    })
    .await?
}

fn assert_disclosed(payload: &Value) -> TestResult {
    let messages = payload["messages"].as_array().ok_or("missing messages")?;
    let mut selected = messages
        .iter()
        .filter(|msg| msg["content"].to_string().contains(MARKER));
    let fact = selected.next().ok_or("missing approved owner marker")?;
    assert!(selected.next().is_none());
    assert_eq!(fact["role"], "user");
    let content = fact["content"].to_string();
    assert!(content.contains("personal.recall") && content.contains("trust=Data"));
    assert!(!payload.to_string().contains(APPROVED_BODY));
    Ok(())
}

pub(super) async fn exercise(
    home: &Path,
    owner: &NodeId,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    chat: &mut AssistantConversationConnection,
    requests: &mut mpsc::Receiver<Value>,
    reply_gate: &ReplyGate,
    cancel: &ConnectCancellation,
) -> TestResult {
    change(home, owner, instance, Change::Grant).await?;
    assert!(matches!(
        submit(chat, instance, revision, QUESTION, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    assert!(!next_request(requests).await?.to_string().contains(MARKER));

    let AssistantSubmitOutcome::Completed {
        user_message,
        assistant_message,
    } = submit(chat, instance, revision, EXPLICIT, cancel).await?
    else {
        return Err("approved marker recall was refused".into());
    };
    assert_disclosed(&next_request(requests).await?)?;

    // This second request has already reached the model. Revoke exactly
    // this disclosure before allowing the HTTP reply back to the composer.
    let (release, pause) = oneshot::channel();
    let previous = reply_gate
        .lock()
        .map_err(|_| "fixture reply gate poisoned")?
        .replace(ModelReply::Paused(pause));
    assert!(previous.is_none());
    let withdraw = async {
        // The live submit includes a history refresh over Tor. Do not use
        // the five-second local dequeue deadline until the submit returns.
        let payload = tokio::time::timeout(TOR_STEP, requests.recv())
            .await?
            .ok_or("loopback model stopped")?;
        assert_disclosed(&payload)?;
        change(home, owner, instance, Change::Revoke).await?;
        release.send(()).map_err(|_| "model response gate closed")?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (outcome, withdrawal) =
        tokio::join!(submit(chat, instance, revision, EXPLICIT, cancel), withdraw);
    withdrawal?;
    assert!(matches!(outcome?, AssistantSubmitOutcome::RefreshRequired));

    // The identical fresh request after revocation cannot reach HTTP or
    // append another item. The previous authorized reply remains readable.
    assert!(matches!(
        submit(chat, instance, revision, EXPLICIT, cancel).await?,
        AssistantSubmitOutcome::RefreshRequired
    ));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let limit = NonZeroU16::new(3).ok_or("fixture page size")?;
    let page = chat
        .history(instance, revision, None, limit, cancel)
        .await?;
    let [user, answer, interrupted] = page.history.messages.as_slice() else {
        return Err("missing authorized pair or interrupted user item".into());
    };
    assert_eq!(user.id, user_message);
    assert_eq!(answer.id, assistant_message);
    assert_eq!(answer.role, AssistantHistoryRole::Assistant);
    assert!(answer.text == MODEL_REPLY);
    assert_eq!(interrupted.role, AssistantHistoryRole::User);
    assert!(interrupted.text == EXPLICIT && interrupted.id != user.id);
    assert!(page.can_submit);
    assert!(matches!(
        chat.submit(instance, revision, QUESTION, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    assert!(!next_request(requests).await?.to_string().contains(MARKER));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

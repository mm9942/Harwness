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
    Grant(u64),
    Revoke(u64),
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
            Change::Grant(revision) => (grant.as_slice(), MARKER, revision, "matches"),
            Change::Revoke(revision) => (revoke.as_slice(), "", revision, "revoked"),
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

type Observer = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub(super) struct Dispatch(Arc<Mutex<Option<Observer>>>);

impl Dispatch {
    pub(super) async fn mount<F: std::future::Future>(&self, mount: F) -> F::Output {
        crate::session_serve_remote::personal_uia::MountedServices::with_test_dispatch(
            Arc::clone(&self.0),
            mount,
        )
        .await
    }

    // The exact HTTP admission check runs on a blocking worker, after the
    // request has been prepared but before the composer's final grant checks.
    async fn pause(
        &self,
        submit: impl std::future::Future<Output = TestResult<AssistantSubmitOutcome>>,
        action: impl std::future::Future<Output = TestResult>,
    ) -> TestResult<AssistantSubmitOutcome> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (entered, wait) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        let stop = Mutex::new(Some((entered, paused)));
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let probe: Observer = Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, paused)) = stop.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = entered.send(());
                let _ = paused.blocking_recv();
            }
        });
        let previous = self
            .0
            .lock()
            .map_err(|_| "dispatch probe poisoned")?
            .replace(probe);
        assert!(previous.is_none());

        let control = async move {
            tokio::time::timeout(TOR_STEP, wait).await??;
            action.await?;
            resume
                .send(())
                .map_err(|_| "HTTP worker left the barrier")?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (outcome, ()) = tokio::try_join!(submit, control)?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(outcome)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn exercise(
    home: &Path,
    owner: &NodeId,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    chat: &mut AssistantConversationConnection,
    requests: &mut mpsc::Receiver<Value>,
    dispatch: &Dispatch,
    reply_gate: &ReplyGate,
    cancel: &ConnectCancellation,
) -> TestResult {
    change(home, owner, instance, Change::Grant(1)).await?;
    let AssistantSubmitOutcome::Completed {
        assistant_message: previous_answer,
        ..
    } = submit(chat, instance, revision, QUESTION, cancel).await?
    else {
        return Err("ordinary owner question failed".into());
    };
    assert!(!next_request(requests).await?.to_string().contains(MARKER));

    // Withdraw only this fact while the authorized request is at HTTP
    // dispatch. The HTTP server must see nothing and only the user item
    // may follow the previous answer in the authenticated history.
    let denied = dispatch
        .pause(
            submit(chat, instance, revision, EXPLICIT, cancel),
            change(home, owner, instance, Change::Revoke(2)),
        )
        .await?;
    assert!(matches!(denied, AssistantSubmitOutcome::RefreshRequired));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let limit = NonZeroU16::new(2).ok_or("fixture page size")?;
    let page = chat
        .history(instance, revision, None, limit, cancel)
        .await?;
    let [previous, last] = page.history.messages.as_slice() else {
        return Err("pre-send withdrawal lost the committed user message".into());
    };
    assert!(page.can_submit);
    assert_eq!(previous.id, previous_answer);
    assert_eq!(last.role, AssistantHistoryRole::User);
    assert!(last.text == EXPLICIT);

    // Regrant the same fact, then cross the identical barrier with no change.
    change(home, owner, instance, Change::Grant(3)).await?;
    let AssistantSubmitOutcome::Completed {
        user_message,
        assistant_message,
    } = dispatch
        .pause(submit(chat, instance, revision, EXPLICIT, cancel), async {
            Ok(())
        })
        .await?
    else {
        return Err("approved marker recall was refused".into());
    };
    assert_ne!(user_message, last.id);
    assert_disclosed(&next_request(requests).await?)?;
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    // This next request has already reached the model. Revoke exactly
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
        change(home, owner, instance, Change::Revoke(4)).await?;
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

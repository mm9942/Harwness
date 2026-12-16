//! Run the separate CLI worker after one real handset confirmation. The
//! worker reads the approved file and proposes completion to the Owner.

use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use harw_job_runtime::{JobOutcome, JobState, StoredJob};
use tokio::{sync::Notify, time::Instant};

use super::*;
use crate::personal_uia_cycle::launch;

pub(super) const README: &str = "# Fixture\n\n## Usage\n\nfixture-file-excerpt-4711\n";
const EXCERPT: &str = "fixture-file-excerpt-4711";

#[derive(Default)]
pub(super) struct Script {
    work: OnceLock<WorkId>,
    proposals: AtomicUsize,
    release: Notify,
}

pub(super) struct Worker<'a> {
    script: &'a Script,
    child: launch::Fixture,
}

impl Script {
    pub(super) fn install<'a>(
        &'a self,
        home: &Path,
        root: &Path,
        work: &WorkId,
    ) -> TestResult<Worker<'a>> {
        let child = launch::Fixture::install(home, &root.join("workspace"), work)?;
        self.work
            .set(work.clone())
            .map_err(|_| "duplicate worker scope")?;
        Ok(Worker {
            script: self,
            child,
        })
    }

    pub(super) async fn start(self: &Arc<Self>) -> TestResult<LoopbackModel> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (send, requests) = mpsc::channel(8);
        let reply_gate = ReplyGate::default();
        let gate = Arc::clone(&reply_gate);
        let script = Arc::clone(self);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let script = Arc::clone(&script);
                let send = send.clone();
                let gate = Arc::clone(&gate);
                let service = service_fn(move |request| {
                    let script = Arc::clone(&script);
                    let send = send.clone();
                    let gate = Arc::clone(&gate);
                    async move {
                        match script.work.get() {
                            None => model_response(request, send, gate).await,
                            Some(work) => script.propose(request, send, work).await,
                        }
                        .map_err(|error| std::io::Error::other(error.to_string()))
                    }
                });
                // The worker is a separate process. Do not let the first
                // conversation connection hold the only fixture accept loop.
                let _ = http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            }
        });
        Ok(LoopbackModel {
            address,
            requests,
            reply_gate,
            _task: AbortModelOnDrop(task),
        })
    }

    async fn propose(
        &self,
        request: Request<Incoming>,
        send: mpsc::Sender<Value>,
        work: &WorkId,
    ) -> TestResult<Response<Full<Bytes>>> {
        if request.method() != http::Method::POST
            || request.uri().path() != "/v1/chat/completions"
            || request.headers().contains_key(http::header::AUTHORIZATION)
        {
            return Err("unexpected worker destination or credentials".into());
        }
        let body = http_body_util::BodyExt::collect(Limited::new(request.into_body(), 512 * 1024))
            .await?
            .to_bytes();
        let input: Value = serde_json::from_slice(&body)?;
        if input["model"] != MODEL || input["stream"] == true {
            return Err("unexpected worker model or streaming request".into());
        }
        send.try_send(input)?;
        let proposal = match self.proposals.fetch_add(1, Ordering::AcqRel) {
            0 => {
                // Keep one live lease while both devices perform their
                // independent, authorized reads through the gateway.
                tokio::time::timeout(Duration::from_secs(100), self.release.notified()).await?;
                json!({"kind": "advance", "segments": [{"kind": "read", "target": "readme"}]})
            }
            1 => json!({"kind": "verify", "evidence_id": format!("{work}-0:readme")}),
            2 => json!({"kind": "complete"}),
            _ => return Err("unexpected additional worker request".into()),
        };
        let response = json!({
            "id": "cycle-script", "object": "chat.completion", "created": 1, "model": MODEL,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": proposal.to_string()}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 12, "total_tokens": 24},
        });
        Ok(Response::builder()
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::CONNECTION, "close")
            .body(Full::new(Bytes::from(response.to_string())))?)
    }
}

impl Worker<'_> {
    async fn confirm_without_ack(
        &self,
        confirmation: sdk::AssistantCycleConfirmation,
        selection: &sdk::PersonalUiaSelection,
    ) -> TestResult {
        if self.child.count() != 0 {
            return Err("worker started before confirmation".into());
        }
        let hold = self.child.hold_reply();
        let mut confirm = Box::pin(confirmation.confirm(selection));
        tokio::select! {
            biased;
            result = &mut confirm => {
                result?;
                return Err("cycle reply overtook the post-spawn hold".into());
            }
            started = tokio::time::timeout(Duration::from_secs(60), self.child.started()) => {
                started??;
            }
        }
        // Lose only the SDK reply. The admission and actual worker already
        // exist. Neither device sends another start or submits a new turn.
        drop(confirm);
        drop(hold);
        if self.child.count() != 1 {
            return Err("expected exactly one worker launch".into());
        }
        Ok(())
    }

    pub(super) async fn observe_running_and_wait(
        &self,
        confirmation: sdk::AssistantCycleConfirmation,
        requests: &mut mpsc::Receiver<Value>,
        client: &sdk::AssistantPresentationClient,
        selection: &sdk::PersonalUiaSelection,
        receipt: &sdk::AssistantSubmitReceipt,
        watch: &observer::Watch<'_>,
    ) -> TestResult<sdk::AssistantActivityReference> {
        let observed: TestResult<_> = async {
            self.confirm_without_ack(confirmation, selection).await?;
            // One budget for the receipt refusal, first proposal and both
            // devices' reads. The model's release gate lasts 100 seconds.
            let observe_by = Instant::now() + Duration::from_secs(80);
            let refused = tokio::time::timeout_at(
                observe_by,
                Box::pin(watch.refuse_receipt(selection, receipt)),
            )
            .await;
            receipt.purge();
            refused??;
            let activity = selection.import_activity(&watch.document)?;
            let first_by = (Instant::now() + Duration::from_secs(30)).min(observe_by);
            let first = tokio::time::timeout_at(first_by, requests.recv())
                .await?
                .ok_or("worker did not reach the model")?;
            let (sender, observer) = tokio::time::timeout_at(observe_by, async {
                tokio::join!(client.read_activity(selection, &activity), watch.running())
            })
            .await?;
            Ok((first, sender?, observer?, activity))
        }
        .await;
        // A failed observation must not strand the model gate or leave an
        // admitted child running. Preserve the original observation error.
        self.script.release.notify_one();
        let exit = if self.child.count() != 0 {
            Some(tokio::time::timeout(Duration::from_secs(60), self.child.wait()).await)
        } else {
            None
        };
        let (first, sender, observer, activity) = observed?;
        let exit = exit.ok_or("worker was not launched")?;
        assert!(exit??.success());
        for running in [sender, observer] {
            assert_eq!(running.state, sdk::AssistantActivityState::Running);
            assert!(running.result.is_none());
        }
        assert!(!first.to_string().contains(EXCERPT));
        Ok(activity)
    }

    pub(super) fn check_completion(
        &self,
        root: &Path,
        stored: &StoredJob,
        status: &sdk::AssistantActivityStatus,
        recovered: &Value,
        requests: &mut mpsc::Receiver<Value>,
    ) -> TestResult {
        assert_eq!(self.child.count(), 1);
        assert_eq!(self.script.proposals.load(Ordering::Acquire), 3);
        assert!(requests.try_recv()?.to_string().contains(EXCERPT));
        assert_eq!(requests.try_recv()?["model"], MODEL);
        assert_eq!(
            fs::read_to_string(root.join("workspace/README.md"))?,
            README
        );
        assert_eq!(stored.job.state, JobState::Completed);
        assert_eq!(stored.job.attempts, 0);
        assert_eq!(stored.lease_epoch, 1);
        assert!(stored.lease.is_none());
        let completion = stored
            .completion
            .as_ref()
            .ok_or("missing durable completion")?;
        let JobOutcome::Succeeded { result } = &completion.outcome else {
            return Err("cycle did not finish successfully".into());
        };
        assert_eq!(result["terminal"], "completion_proposed");
        assert_eq!(result["requires_owner_acceptance"], true);

        assert_eq!(status.state, sdk::AssistantActivityState::Completed);
        let evidence = status
            .result
            .as_ref()
            .ok_or("SDK did not verify the cycle")?;
        assert_eq!(evidence.attempt_epoch.get(), stored.lease_epoch);
        assert_eq!(evidence.verified_criteria.get(), 1);
        assert!(evidence.requires_owner_acceptance);
        assert_eq!(recovered["status"]["state"], "completed");
        assert_eq!(
            recovered["result"],
            json!({
                "attempt_epoch": evidence.attempt_epoch,
                "sequence": evidence.sequence,
                "verified_criteria": evidence.verified_criteria,
                "requires_owner_acceptance": true,
            })
        );
        Ok(())
    }
}

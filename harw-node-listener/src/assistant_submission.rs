//! Runtime-injected turn composition and single-use history proof custody.

use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantCycleOffer, AssistantCycleStartReply, AssistantInstanceId, AssistantInstanceRef,
        AssistantOwnerWorkReference, AssistantSubmitCancelRequest, AssistantSubmitOutcome,
        AssistantSubmitProof, AssistantSubmitRequest, AssistantSubmitV2Request,
    },
};
use harw_session_host::{AssistantDeliveryGuard, AssistantSubmitHorizon, HostConnection};
use harw_types::{
    ContentDigest, ThreadId,
    cancel::{CancelReason, CancelToken},
};
use tokio::sync::{Notify, watch};

const PROOF_TTL: Duration = Duration::from_secs(5 * 60);
/// Requests run in separate tasks, so a stop can arrive before its submit.
const REGISTER_WAIT: Duration = Duration::from_millis(250);
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Trusted local composition for one explicitly submitted turn. The listener
/// passes only the authenticated connection and a consumed history proof
/// from that carrier. A completed outcome requires verified durable messages.
pub trait PersonalUiaSubmitPort: Send + Sync {
    fn submit(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitRequest,
    ) -> PortFuture<'_, AssistantSubmitOutcome>;

    /// Like [`Self::submit`], ending the turn when `cancel` is requested. After
    /// a stop, `RefreshRequired` promises that no reply was committed. A port
    /// that cannot stop a turn runs it to its end and confirms nothing.
    fn submit_with_cancel(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitRequest,
        cancel: CancelToken,
    ) -> PortFuture<'_, AssistantSubmitOutcome> {
        let turn = self.submit(connection, horizon, request);
        Box::pin(async move {
            match turn.await {
                Ok(AssistantSubmitOutcome::RefreshRequired) if cancel.is_cancelled() => Err(
                    PortError::Transport("Assistant submit outcome is uncertain".into()),
                ),
                outcome => outcome,
            }
        })
    }

    /// A turn composer alone does not authorize the dedicated cycle carrier.
    fn cycle_start_available(&self) -> bool {
        false
    }

    /// Check the current Owner, grants, receipt and independent local approval.
    fn cycle_preview(
        &self,
        _connection: Arc<HostConnection>,
        _source: AssistantOwnerWorkReference,
    ) -> PortFuture<'_, (AssistantCycleOffer, AssistantDeliveryGuard)> {
        Box::pin(async { Err(PortError::Revoked) })
    }

    /// Reauthorize at commit and return a fresh guard for this exact reply.
    /// The listener has consumed the single-use proof before calling this port.
    fn cycle_start(
        &self,
        _connection: Arc<HostConnection>,
        _offer: AssistantCycleOffer,
    ) -> PortFuture<'_, (AssistantCycleStartReply, AssistantDeliveryGuard)> {
        Box::pin(async { Err(PortError::Revoked) })
    }
}

pub(super) struct Mount {
    pub port: Arc<dyn PersonalUiaSubmitPort>,
}

#[derive(Default)]
pub(super) struct SubmitProofSlot {
    current: Mutex<Option<PendingSubmit>>,
}

struct PendingSubmit {
    proof: AssistantSubmitProof,
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    /// The conversation of the page. Absent is the canonical one.
    thread: Option<ThreadId>,
    horizon: AssistantSubmitHorizon,
    issued_at: Instant,
}

/// What a submit names of the page it was written on.
struct ProofSelection<'a> {
    proof: AssistantSubmitProof,
    instance_id: &'a AssistantInstanceId,
    config_revision: NonZeroU64,
    thread: Option<&'a ThreadId>,
}

impl ProofSelection<'_> {
    fn matches(
        &self,
        proof: AssistantSubmitProof,
        instance_id: &AssistantInstanceId,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
    ) -> bool {
        self.proof == proof
            && self.instance_id == instance_id
            && self.config_revision == config_revision
            && self.thread == thread
    }
}

impl SubmitProofSlot {
    pub(super) fn invalidate(&self) {
        if let Ok(mut current) = self.current.lock() {
            current.take();
        }
    }

    pub(super) fn issue(
        &self,
        instance: AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<ThreadId>,
        horizon: AssistantSubmitHorizon,
    ) -> Result<AssistantSubmitProof, PortError> {
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| unavailable())?;
        let proof = AssistantSubmitProof::from_opaque_digest(ContentDigest::of(&nonce));
        let current = PendingSubmit {
            proof,
            instance,
            config_revision,
            thread,
            horizon,
            issued_at: Instant::now(),
        };
        *self.current.lock().map_err(|_| unavailable())? = Some(current);
        Ok(proof)
    }

    /// The first version always means the canonical conversation, so a proof
    /// of a thread never fits.
    pub(super) fn consume(
        &self,
        request: &AssistantSubmitRequest,
    ) -> Result<AssistantSubmitHorizon, PortError> {
        self.take(&ProofSelection {
            proof: request.proof,
            instance_id: &request.instance_id,
            config_revision: request.config_revision,
            thread: None,
        })
    }

    pub(super) fn consume_v2(
        &self,
        request: &AssistantSubmitV2Request,
    ) -> Result<AssistantSubmitHorizon, PortError> {
        self.take(&ProofSelection {
            proof: request.proof,
            instance_id: &request.instance_id,
            config_revision: request.config_revision,
            thread: request.thread_id.as_ref(),
        })
    }

    fn take(&self, selected: &ProofSelection<'_>) -> Result<AssistantSubmitHorizon, PortError> {
        let mut current = self.current.lock().map_err(|_| unavailable())?;
        let pending = current.as_ref().ok_or(PortError::Revoked)?;
        if pending.issued_at.elapsed() >= PROOF_TTL {
            current.take();
            return Err(PortError::Revoked);
        }
        if !selected.matches(
            pending.proof,
            &pending.instance.key.instance_id,
            pending.config_revision,
            pending.thread.as_ref(),
        ) {
            return Err(PortError::Revoked);
        }
        current
            .take()
            .map(|pending| pending.horizon)
            .ok_or(PortError::Revoked)
    }
}

/// The one running submission of a connection and its stop. Dropping any part
/// of it never requests a stop, so a lost connection does not end a turn.
#[derive(Default)]
pub(super) struct StopSlot {
    running: Mutex<Option<RunningTurn>>,
    registered: Notify,
}

struct RunningTurn {
    instance_id: AssistantInstanceId,
    config_revision: NonZeroU64,
    request_id: String,
    cancel: CancelToken,
    ended: watch::Receiver<Option<bool>>,
}

impl RunningTurn {
    fn matches(&self, request: &AssistantSubmitCancelRequest) -> bool {
        self.instance_id == request.instance_id
            && self.config_revision == request.config_revision
            && self.request_id == request.request_id
    }
}

enum Requested {
    Empty,
    Other,
    Stopping(watch::Receiver<Option<bool>>),
}

impl StopSlot {
    pub(super) fn register(
        &self,
        request: &AssistantSubmitRequest,
    ) -> Result<RunningSubmit<'_>, PortError> {
        self.register_turn(
            &request.instance_id,
            request.config_revision,
            &request.request_id,
        )
    }

    /// Both submit versions share this one slot and its stop.
    pub(super) fn register_turn(
        &self,
        instance_id: &AssistantInstanceId,
        config_revision: NonZeroU64,
        request_id: &str,
    ) -> Result<RunningSubmit<'_>, PortError> {
        let cancel = CancelToken::new();
        let (settle, ended) = watch::channel(None);
        {
            let mut running = self.running.lock().map_err(|_| unavailable())?;
            if running.is_some() {
                return Err(PortError::Busy("Assistant request already running".into()));
            }
            *running = Some(RunningTurn {
                instance_id: instance_id.clone(),
                config_revision,
                request_id: request_id.to_owned(),
                cancel: cancel.clone(),
                ended,
            });
        }
        self.registered.notify_waiters();
        Ok(RunningSubmit {
            slot: self,
            cancel,
            settle,
        })
    }

    /// Stop exactly this submission and wait for its end. True only if it
    /// ended without a committed reply.
    pub(super) async fn stop(&self, request: &AssistantSubmitCancelRequest) -> bool {
        let registered = self.registered.notified();
        tokio::pin!(registered);
        // Listen before the first look, so no registration is missed.
        registered.as_mut().enable();
        let mut requested = self.request(request);
        if matches!(requested, Requested::Empty) {
            // On a timeout the second look finds the slot still empty.
            let _ = tokio::time::timeout(REGISTER_WAIT, registered).await;
            requested = self.request(request);
        }
        let Requested::Stopping(mut ended) = requested else {
            return false;
        };
        let end = tokio::time::timeout(STOP_WAIT, ended.wait_for(Option::is_some)).await;
        matches!(&end, Ok(Ok(stopped)) if **stopped == Some(true))
    }

    fn request(&self, request: &AssistantSubmitCancelRequest) -> Requested {
        let Ok(running) = self.running.lock() else {
            return Requested::Other;
        };
        match running.as_ref() {
            None => Requested::Empty,
            Some(turn) if turn.matches(request) => {
                turn.cancel.cancel(CancelReason::User);
                Requested::Stopping(turn.ended.clone())
            }
            Some(_) => Requested::Other,
        }
    }
}

/// Holds the slot while the submission runs and frees it on drop.
pub(super) struct RunningSubmit<'a> {
    slot: &'a StopSlot,
    cancel: CancelToken,
    settle: watch::Sender<Option<bool>>,
}

impl RunningSubmit<'_> {
    pub(super) fn token(&self) -> &CancelToken {
        &self.cancel
    }

    pub(super) fn finish(self, stopped: bool) {
        self.settle.send_replace(Some(stopped));
    }
}

impl Drop for RunningSubmit<'_> {
    fn drop(&mut self) {
        if let Ok(mut running) = self.slot.running.lock() {
            running.take();
        }
        self.settle.send_if_modified(|ended| {
            let open = ended.is_none();
            if open {
                *ended = Some(false);
            }
            open
        });
    }
}

fn unavailable() -> PortError {
    PortError::Transport("Assistant submit proof unavailable".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn submit() -> Result<AssistantSubmitRequest, Box<dyn std::error::Error>> {
        Ok(AssistantSubmitRequest {
            instance_id: AssistantInstanceId::parse("assistant-1")?,
            config_revision: NonZeroU64::MIN,
            proof: AssistantSubmitProof::from_opaque_digest(ContentDigest::of(b"proof")),
            request_id: "request-1".into(),
            text: "Hello".into(),
        })
    }

    fn cancel(
        request_id: &str,
    ) -> Result<AssistantSubmitCancelRequest, Box<dyn std::error::Error>> {
        Ok(AssistantSubmitCancelRequest {
            instance_id: AssistantInstanceId::parse("assistant-1")?,
            config_revision: NonZeroU64::MIN,
            request_id: request_id.into(),
        })
    }

    #[tokio::test]
    async fn stop_reaches_only_the_exact_submission() -> TestResult {
        let slot = StopSlot::default();
        let running = slot.register(&submit()?)?;
        assert!(matches!(slot.register(&submit()?), Err(PortError::Busy(_))));
        let mut foreign = cancel("request-1")?;
        foreign.instance_id = AssistantInstanceId::parse("assistant-2")?;
        let mut stale = cancel("request-1")?;
        stale.config_revision = NonZeroU64::MIN.checked_add(1).ok_or("revision")?;
        for wrong in [cancel("request-2")?, foreign, stale] {
            assert!(!slot.stop(&wrong).await);
        }
        assert!(!running.token().is_cancelled());

        let request = cancel("request-1")?;
        let token = running.token().clone();
        let (stopped, ()) = tokio::join!(slot.stop(&request), async {
            token.cancelled().await;
            running.finish(true);
        });
        assert!(stopped);
        assert_eq!(token.reason(), Some(CancelReason::User));
        assert!(slot.register(&submit()?).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn completed_or_dropped_submissions_never_confirm_a_stop() -> TestResult {
        let slot = StopSlot::default();
        let request = cancel("request-1")?;
        assert!(!slot.stop(&request).await);

        let running = slot.register(&submit()?)?;
        let token = running.token().clone();
        let (stopped, ()) = tokio::join!(slot.stop(&request), async {
            token.cancelled().await;
            running.finish(false);
        });
        assert!(!stopped);

        let running = slot.register(&submit()?)?;
        let token = running.token().clone();
        let (stopped, ()) = tokio::join!(slot.stop(&request), async {
            token.cancelled().await;
            drop(running);
        });
        assert!(!stopped);

        let running = slot.register(&submit()?)?;
        let token = running.token().clone();
        drop(running);
        assert!(!token.is_cancelled());
        assert!(!slot.stop(&request).await);
        Ok(())
    }

    #[tokio::test]
    async fn stop_may_arrive_shortly_before_its_submission() -> TestResult {
        let slot = StopSlot::default();
        let request = cancel("request-1")?;
        let submit = submit()?;
        let (stopped, registered) = tokio::join!(slot.stop(&request), async {
            let running = slot.register(&submit)?;
            running.token().cancelled().await;
            running.finish(true);
            Ok::<_, PortError>(())
        });
        registered?;
        assert!(stopped);
        Ok(())
    }

    #[test]
    fn a_proof_belongs_to_exactly_one_conversation() -> TestResult {
        let first = submit()?;
        let (work, home) = (
            ThreadId::try_from_str("thread-1")?,
            ThreadId::try_from_str("thread-2")?,
        );
        let selects = |selected: Option<&ThreadId>, issued: Option<&ThreadId>| {
            ProofSelection {
                proof: first.proof,
                instance_id: &first.instance_id,
                config_revision: first.config_revision,
                thread: selected,
            }
            .matches(
                first.proof,
                &first.instance_id,
                first.config_revision,
                issued,
            )
        };
        assert!(selects(None, None));
        assert!(selects(Some(&work), Some(&work)));
        // The first version selects no thread and never fits a thread's proof.
        assert!(!selects(None, Some(&work)));
        assert!(!selects(Some(&work), None));
        assert!(!selects(Some(&home), Some(&work)));

        // Without an issued proof both versions are refused alike.
        let slot = SubmitProofSlot::default();
        assert!(matches!(slot.consume(&first), Err(PortError::Revoked)));
        let second = AssistantSubmitV2Request {
            instance_id: first.instance_id.clone(),
            config_revision: first.config_revision,
            proof: first.proof,
            request_id: first.request_id.clone(),
            text: first.text.clone(),
            purposes: Vec::new(),
            restriction: None,
            queue: harw_protocol::uia::AssistantQueueChoice::Queue,
            thread_id: Some(work),
            attachments: Vec::new(),
        };
        assert!(matches!(slot.consume_v2(&second), Err(PortError::Revoked)));
        Ok(())
    }

    #[tokio::test]
    async fn the_second_version_uses_the_same_slot_and_stop() -> TestResult {
        let slot = StopSlot::default();
        let request = cancel("request-1")?;
        let running =
            slot.register_turn(&request.instance_id, request.config_revision, "request-1")?;
        assert!(matches!(slot.register(&submit()?), Err(PortError::Busy(_))));
        assert!(!slot.stop(&cancel("request-2")?).await);
        let token = running.token().clone();
        let (stopped, ()) = tokio::join!(slot.stop(&request), async {
            token.cancelled().await;
            running.finish(true);
        });
        assert!(stopped);
        Ok(())
    }
}

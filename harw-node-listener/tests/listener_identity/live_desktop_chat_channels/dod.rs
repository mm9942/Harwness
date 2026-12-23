//! Exercise the actual decision, lookup and carrier gates with a fixture
//! journal. The ordinary DoD snapshot source is deliberately unavailable.
use super::*;
use harw_protocol::dod::{
    AnswerDisposition, AnswerReceipt, AnswerRequest, QuestionTicket, SnapshotRequest, TriageAnswer,
};
use harw_session_host::dod_read::{DodAnswerProvider, DodReadGrant, DodReceiptProvider};
use harw_types::{ContentDigest, FindingId};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::oneshot;

pub(super) struct Journal {
    receipt: AnswerReceipt,
    writes: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
    committed: oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

impl Journal {
    pub(super) fn mount(
        host: &SessionHost,
        root: &Path,
        member: &VerifiedUserMembership,
    ) -> TestResult<Self> {
        let key = member
            .key_fingerprint
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let text = format!("{} {} {} {key}", member.tenant, member.device, member.node);
        let grant = || DodReadGrant::parse(&text).ok_or("fixture DoD grant");
        let receipt = AnswerReceipt {
            request: AnswerRequest {
                request_id: FindingId::new().to_string(),
                ticket: QuestionTicket {
                    owner_epoch: FindingId::new().to_string(),
                    finding_id: FindingId::new().to_string(),
                    record_digest: ContentDigest::of(b"fixture exact finding").to_string(),
                    revision: 1,
                },
                answer: TriageAnswer::TreatNormally,
            },
            accepted_unix: 1,
            disposition: AnswerDisposition::TriageNotQueued,
        };
        let path = root.join("independent-decision.json");
        let writes = Arc::new(AtomicUsize::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let (signal, committed) = oneshot::channel();
        let signal = Mutex::new(Some(signal));
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        let answer: DodAnswerProvider = {
            let path = path.clone();
            let saved = receipt.clone();
            let writes = writes.clone();
            Arc::new(move |caller, request, authority| {
                if request != saved.request || !authority() || path.exists() {
                    return Err(PortError::Denied("unexpected fixture decision".into()));
                }
                let bytes = serde_json::to_vec(&(caller, &saved))
                    .map_err(|_| PortError::Protocol("fixture encoding".into()))?;
                authority.decide(&mut || {
                    harw_fsutil::write_atomic(
                        &path,
                        &bytes,
                        harw_fsutil::AtomicWriteOptions::private(),
                    )
                    .map_err(|_| PortError::Busy("fixture decision storage".into()))?;
                    writes.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })?;
                let signal = signal
                    .lock()
                    .map_err(|_| PortError::Revoked)?
                    .take()
                    .ok_or(PortError::Revoked)?;
                signal.send(()).map_err(|_| PortError::Revoked)?;
                // No lock over the application or carrier is held while the
                // fixture drops the caller's response future.
                wait.lock()
                    .map_err(|_| PortError::Revoked)?
                    .recv_timeout(RPC)
                    .map_err(|_| PortError::Revoked)?;
                Ok(saved.clone())
            })
        };
        let lookup: DodReceiptProvider = {
            let reads = reads.clone();
            Arc::new(move |caller, request, current| {
                if !current() {
                    return Err(PortError::Revoked);
                }
                let bytes = std::fs::read(&path).map_err(|_| PortError::NotFound)?;
                let (actor, stored): (String, AnswerReceipt) = serde_json::from_slice(&bytes)
                    .map_err(|_| PortError::Protocol("fixture receipt".into()))?;
                if actor != caller || !current() {
                    return Err(PortError::Revoked);
                }
                reads.fetch_add(1, Ordering::SeqCst);
                // Even a legacy lookup by ID must be checked against the
                // entire original ticket and triage choice by the real host.
                Ok((stored.request.request_id == request.request_id).then_some(stored))
            })
        };
        host.install_dod_owner_with_receipts(
            grant()?,
            Arc::new(|request, options| {
                if (request == SnapshotRequest::assigned()
                    || request == SnapshotRequest::assigned_details())
                    && options.actor.is_none()
                    && options.assignment_reader.is_some()
                {
                    return Ok(harw_protocol::dod::Snapshot::no_assignments());
                }
                Err(PortError::Busy("snapshot offline".into()))
            }),
            true,
            Some((grant()?, answer)),
            Some(lookup),
        )?;
        host.install_dod_wake(grant()?, wake::provider(member.clone()))?;
        Ok(Self {
            receipt,
            writes,
            reads,
            committed,
            release,
        })
    }

    pub(super) async fn lose_reply(
        self,
        read: RemotePort,
        decision: RemotePort,
    ) -> TestResult<Pending> {
        let Self {
            receipt,
            writes,
            reads,
            committed,
            release,
        } = self;
        assert!(matches!(
            read.dod_snapshot(SnapshotRequest::default()).await,
            Err(PortError::Busy(_))
        ));
        assert!(matches!(
            read.dod_answer_receipt(receipt.request.clone()).await,
            Err(PortError::Denied(_))
        ));
        tokio::select! {
            biased;
            applied = committed => applied?,
            _ = decision.dod_answer(receipt.request.clone()) => {
                return Err("DoD action did not reach the journal before reply loss".into());
            }
        }
        release.send(())?;
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        Ok(Pending {
            read,
            decision,
            receipt,
            writes,
            reads,
        })
    }
}

pub(super) struct Pending {
    read: RemotePort,
    decision: RemotePort,
    receipt: AnswerReceipt,
    writes: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
}

impl Pending {
    pub(super) async fn reconcile(
        self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        assert!(self.read.connection().route_retired());
        assert!(self.decision.connection().route_retired());
        assert!(
            self.decision
                .dod_answer_receipt(self.receipt.request.clone())
                .await
                .is_err()
        );
        let next = acquire(owner, cancel, ClientChannel::DodAction).await?;
        assert!(!std::ptr::eq(next.connection(), self.decision.connection()));
        timeout(RPC, async {
            let mut foreign = self.receipt.request.clone();
            foreign.ticket.revision += 1;
            assert!(matches!(
                next.dod_answer_receipt(foreign).await,
                Err(PortError::Protocol(_))
            ));
            for _ in 0..2 {
                let found = next
                    .dod_answer_receipt(self.receipt.request.clone())
                    .await?;
                assert_eq!(found.as_ref(), Some(&self.receipt));
            }
            assert_eq!(self.reads.load(Ordering::SeqCst), 3);
            assert_eq!(self.writes.load(Ordering::SeqCst), 1);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await?
    }
}

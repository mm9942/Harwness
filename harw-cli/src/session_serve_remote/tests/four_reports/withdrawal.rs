//! Withdraw the fixture's Observe policy after real Owner signing and before
//! the Hub can issue placement lookups. Keep the unrelated Chat attached.

use std::{future::Future, pin::Pin};

use harw_node_transport::OwnerProcessChannelBinding;
use tokio::sync::Notify;

use super::*;

pub(super) struct Withdrawal {
    session: SessionId,
    armed: AtomicBool,
    signed: Notify,
    resume: Notify,
    withdrawn: AtomicBool,
    denied: AtomicBool,
}

impl Withdrawal {
    pub(super) fn new(session: SessionId) -> Self {
        Self {
            session,
            armed: AtomicBool::new(false),
            signed: Notify::new(),
            resume: Notify::new(),
            withdrawn: AtomicBool::new(false),
            denied: AtomicBool::new(false),
        }
    }

    pub(super) fn intercept(
        self: &Arc<Self>,
        plan: &DirectOwnerStatusPlan,
        link: Box<dyn OwnerPlacementProofLink>,
    ) -> Box<dyn OwnerPlacementProofLink> {
        if plan.session() == self.session.as_str() && self.armed.swap(false, Ordering::AcqRel) {
            Box::new(HeldProof {
                link,
                gate: Arc::clone(self),
            })
        } else {
            link
        }
    }

    pub(super) fn record_denial(&self, session: &str) {
        if session == self.session.as_str() && self.withdrawn.load(Ordering::Acquire) {
            self.denied.store(true, Ordering::Release);
        }
    }

    pub(super) fn take_denial(&self) -> bool {
        self.denied.swap(false, Ordering::AcqRel)
    }

    pub(super) async fn exercise(
        &self,
        policy_root: &Path,
        mut direct: FencedOwnerStatusLink,
        mut hub: OwnerStatusHubLink,
        chat: &RemotePort,
        unrelated: &SessionId,
    ) -> TestResult {
        let reserved = direct.reserve(self.session.clone()).await?;
        self.armed.store(true, Ordering::Release);
        let read = reserved.read(&mut hub);
        tokio::pin!(read);
        tokio::select! {
            _ = &mut read => return Err("status finished before Owner signed".into()),
            () = self.signed.notified() => {}
        }

        // Retire only the Hub's policy snapshot in the isolated test root.
        // Leave the device, membership, placement, report and Chat unchanged.
        std::fs::rename(
            policy_root.join("owner-observe-grants-v1.json"),
            policy_root.join("withdrawn.json"),
        )?;
        self.withdrawn.store(true, Ordering::Release);
        let sessions = chat.list().await?;
        assert!(
            sessions
                .iter()
                .any(|row| row.session_id == *unrelated && row.attached == 1)
        );
        self.resume.notify_one();
        assert!(matches!(read.await, Err(PortError::Denied(_))));
        assert!(
            self.take_denial(),
            "the Hub must recheck and refuse the signed session's grant"
        );
        assert!(!chat.connection().peer_revoked());
        Ok(())
    }
}

struct HeldProof {
    link: Box<dyn OwnerPlacementProofLink>,
    gate: Arc<Withdrawal>,
}

impl OwnerPlacementProofLink for HeldProof {
    fn channel(&self) -> &OwnerProcessChannelBinding {
        self.link.channel()
    }

    fn sign_observe<'a>(
        &'a mut self,
        transcript: &'a [u8],
        reservation: [u8; 32],
        presign: [u8; 32],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, HubIngressError>> + Send + 'a>> {
        Box::pin(async move {
            let signature = self
                .link
                .sign_observe(transcript, reservation, presign)
                .await?;
            self.gate.signed.notify_one();
            self.gate.resume.notified().await;
            Ok(signature)
        })
    }
}

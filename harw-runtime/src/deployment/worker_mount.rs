//! Authenticated LocalBroker admission on one owned workload connection.

use std::{
    future::Future as _,
    io,
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use harw_agent_artifact::{ArtifactDigest, TransportProfile};
use harw_node_transport::workload_ipc::IsolatedWorkloadIpcClient;
use harw_types::NodeId;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    time::{Instant, Sleep},
};

const MOUNT_VERSION: u8 = 1;
const MAX_FRAME: usize = 4096;
const MAX_LEASE: Duration = Duration::from_secs(30 * 60);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MountGrant {
    version: u8,
    profile: TransportProfile,
    broker: NodeId,
    worker: NodeId,
    bundle: ArtifactDigest,
    child: String,
    lease_ms: u64,
}

pub(super) async fn write_mount_grant(
    stream: &mut (impl AsyncWrite + Unpin),
    broker: NodeId,
    worker: NodeId,
    bundle: ArtifactDigest,
    child: &str,
    lease: Duration,
) -> io::Result<()> {
    let lease_ms = u64::try_from(lease.as_millis()).map_err(io::Error::other)?;
    if lease_ms == 0 || lease > MAX_LEASE {
        return Err(refused());
    }
    let frame = serde_json::to_vec(&MountGrant {
        version: MOUNT_VERSION,
        profile: TransportProfile::LocalBroker,
        broker,
        worker,
        bundle,
        child: child.to_owned(),
        lease_ms,
    })?;
    if frame.len() > MAX_FRAME {
        return Err(refused());
    }
    stream
        .write_u16(u16::try_from(frame.len()).map_err(io::Error::other)?)
        .await?;
    stream.write_all(&frame).await?;
    stream.flush().await
}

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "worker mount scope expired, ended, or differs",
    )
}

struct Lease {
    bundle: ArtifactDigest,
    child: String,
    deadline: Instant,
    live: AtomicBool,
}

/// The connection-bound evidence a LocalBroker worker presents to its
/// runtime factory. Clones do not retain the channel or extend the lease.
#[derive(Clone, Debug)]
pub struct WorkerMountEvidence(Weak<Lease>);

impl PartialEq for WorkerMountEvidence {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for WorkerMountEvidence {}

impl WorkerMountEvidence {
    pub(crate) fn matches(&self, bundle: &ArtifactDigest, child: &str) -> bool {
        self.0.upgrade().is_some_and(|lease| {
            lease.live.load(Ordering::Acquire)
                && Instant::now() < lease.deadline
                && &lease.bundle == bundle
                && lease.child == child
        })
    }
}

/// Worker end of the authenticated mounted channel. EOF, deadline, and
/// closing the channel retire its factory evidence and its application I/O.
pub struct MountedWorkerIpc {
    transport: IsolatedWorkloadIpcClient,
    lease: Arc<Lease>,
    expiry: Pin<Box<Sleep>>,
}

impl MountedWorkerIpc {
    /// Receives the owner admission frame on an already authenticated,
    /// kernel-checked workload connection.
    ///
    /// # Errors
    /// The frame is malformed, the scope differs, or the owner times out.
    pub async fn receive(
        mut transport: IsolatedWorkloadIpcClient,
        bundle: ArtifactDigest,
        child: &str,
        setup_timeout: Duration,
    ) -> io::Result<Self> {
        let grant = tokio::time::timeout(setup_timeout, async {
            let len = usize::from(transport.read_u16().await?);
            if len > MAX_FRAME || len == 0 {
                return Err(refused());
            }
            let mut frame = vec![0; len];
            transport.read_exact(&mut frame).await?;
            serde_json::from_slice::<MountGrant>(&frame).map_err(io::Error::from)
        })
        .await
        .map_err(io::Error::other)??;
        let lease = Duration::from_millis(grant.lease_ms);
        if grant.version != MOUNT_VERSION
            || grant.profile != TransportProfile::LocalBroker
            || grant.broker != transport.peer().node_id
            || &grant.worker != transport.local_node_id()
            || grant.bundle != bundle
            || grant.child != child
            || lease.is_zero()
            || lease > MAX_LEASE
        {
            return Err(refused());
        }
        let deadline = Instant::now() + lease;
        Ok(Self {
            transport,
            lease: Arc::new(Lease {
                bundle,
                child: child.to_owned(),
                deadline,
                live: AtomicBool::new(true),
            }),
            expiry: Box::pin(tokio::time::sleep_until(deadline)),
        })
    }

    /// Evidence for this exact mounted runtime.
    #[must_use]
    pub fn evidence(&self) -> WorkerMountEvidence {
        WorkerMountEvidence(Arc::downgrade(&self.lease))
    }

    fn retire(&self) {
        self.lease.live.store(false, Ordering::Release);
    }

    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if !self.lease.live.load(Ordering::Acquire) || self.expiry.as_mut().poll(cx).is_ready() {
            self.retire();
            return Err(refused());
        }
        Ok(())
    }
}

impl Drop for MountedWorkerIpc {
    fn drop(&mut self) {
        self.retire();
    }
}

impl AsyncRead for MountedWorkerIpc {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check(cx)?;
        let before = buf.filled().len();
        let needs_bytes = buf.remaining() != 0;
        let next = Pin::new(&mut self.transport).poll_read(cx, buf);
        if matches!(next, Poll::Ready(Err(_)))
            || (matches!(next, Poll::Ready(Ok(()))) && needs_bytes && before == buf.filled().len())
        {
            self.retire();
        }
        next
    }
}

impl AsyncWrite for MountedWorkerIpc {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        let next = Pin::new(&mut self.transport).poll_write(cx, bytes);
        if matches!(next, Poll::Ready(Err(_))) {
            self.retire();
        }
        next
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check(cx)?;
        let next = Pin::new(&mut self.transport).poll_flush(cx);
        if matches!(next, Poll::Ready(Err(_))) {
            self.retire();
        }
        next
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.retire();
        Pin::new(&mut self.transport).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn delayed_grant_does_not_extend_owner_deadline() -> Result<(), Box<dyn std::error::Error>>
    {
        let broker = NodeId::try_from_str("fixture-broker")?;
        let worker = NodeId::try_from_str("fixture-worker")?;
        let bundle = ArtifactDigest::of(b"worker");
        let (mut owner, mut recipient) = tokio::io::duplex(MAX_FRAME);
        let deliver = async {
            read_mount_request(&mut owner).await?;
            let lease = Duration::from_secs(3);
            let owner_deadline = Instant::now() + lease;
            tokio::time::sleep(Duration::from_secs(2)).await;
            write_mount_grant(
                &mut owner,
                broker.clone(),
                worker.clone(),
                bundle,
                "leaf",
                lease,
            )
            .await?;
            Ok::<_, io::Error>(owner_deadline)
        };
        let receive = request_mount_grant(
            &mut recipient,
            &broker,
            &worker,
            bundle,
            "leaf",
            Duration::from_secs(8),
        );
        let (owner_deadline, lease) = tokio::try_join!(deliver, receive)?;
        assert!(lease.deadline <= owner_deadline);
        let lease = Arc::new(lease);
        let evidence = WorkerMountEvidence(Arc::downgrade(&lease));
        assert!(evidence.matches(&bundle, "leaf"));
        tokio::time::sleep_until(owner_deadline).await;
        assert!(!evidence.matches(&bundle, "leaf"));
        Ok(())
    }

    #[tokio::test]
    async fn retired_attempt_cancels_pending_and_future_turn_tokens() -> TestResult {
        let bundle = ArtifactDigest::of(b"worker");
        let lease = Arc::new(Lease {
            bundle,
            child: "leaf".to_owned(),
            deadline: Instant::now() + Duration::from_secs(2),
            cancellation: harw_types::cancel::CancelToken::new(),
        });
        let evidence = WorkerMountEvidence(Arc::downgrade(&lease));
        let pending = evidence
            .turn_token(&bundle, "leaf")
            .ok_or("missing live turn token")?;
        lease
            .cancellation
            .cancel(harw_types::cancel::CancelReason::LeaseLost);
        tokio::time::timeout(Duration::from_millis(100), pending.cancelled()).await?;
        assert!(evidence.turn_token(&bundle, "leaf").is_none());
        Ok(())
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test(start_paused = true)]
    async fn evidence_is_bound_to_child_bundle_lifetime_and_connection() {
        let bundle = ArtifactDigest::of(b"worker");
        let make_lease = || {
            Arc::new(Lease {
                bundle,
                child: "leaf".to_owned(),
                deadline: Instant::now() + Duration::from_secs(2),
                live: AtomicBool::new(true),
            })
        };
        let lease = make_lease();
        let evidence = WorkerMountEvidence(Arc::downgrade(&lease));
        assert!(evidence.matches(&bundle, "leaf"));
        assert!(!evidence.matches(&bundle, "sibling"));
        assert!(!evidence.matches(&ArtifactDigest::of(b"other"), "leaf"));

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!evidence.matches(&bundle, "leaf"));

        let lease = make_lease();
        let evidence = WorkerMountEvidence(Arc::downgrade(&lease));
        lease.live.store(false, Ordering::Release);
        assert!(!evidence.matches(&bundle, "leaf"));

        let lease = make_lease();
        let evidence = WorkerMountEvidence(Arc::downgrade(&lease));
        drop(lease);
        assert!(!evidence.matches(&bundle, "leaf"));
    }
}

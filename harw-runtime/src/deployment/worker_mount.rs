//! Authenticated LocalBroker admission on one owned workload connection.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, OnceLock, Weak},
    task::{Context, Poll},
    time::Duration,
};

use harw_agent_artifact::{ArtifactDigest, TransportProfile};
use harw_node_transport::workload_ipc::IsolatedWorkloadIpcClient;
use harw_types::{
    NodeId,
    cancel::{CancelReason, CancelToken},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    task::JoinHandle,
    time::Instant,
};

const MOUNT_VERSION: u8 = 1;
const MOUNT_REQUEST: u8 = 1;
const MAX_FRAME: usize = 4096;
const MAX_SETUP_TIMEOUT: Duration = Duration::from_secs(8);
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

pub(super) async fn read_mount_request(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
    if stream.read_u8().await? != MOUNT_REQUEST {
        return Err(refused());
    }
    Ok(())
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
    cancellation: CancelToken,
    model: OnceLock<Arc<dyn harw_core::ModelProvider>>,
    project: OnceLock<Arc<super::worker_project::MountedWorkerProject>>,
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
    fn current(&self, bundle: &ArtifactDigest, child: &str) -> Option<Arc<Lease>> {
        self.0.upgrade().filter(|lease| {
            if Instant::now() >= lease.deadline {
                lease.cancellation.cancel(CancelReason::LeaseLost);
            }
            !lease.cancellation.is_cancelled() && &lease.bundle == bundle && lease.child == child
        })
    }

    pub(crate) fn matches(&self, bundle: &ArtifactDigest, child: &str) -> bool {
        self.current(bundle, child).is_some()
    }

    pub(crate) fn turn_token(&self, bundle: &ArtifactDigest, child: &str) -> Option<CancelToken> {
        self.current(bundle, child)
            .map(|lease| lease.cancellation.child())
    }

    pub(crate) fn install_model(
        &self,
        bundle: &ArtifactDigest,
        child: &str,
        provider: Arc<dyn harw_core::ModelProvider>,
    ) -> io::Result<()> {
        self.current(bundle, child)
            .ok_or_else(refused)?
            .model
            .set(provider)
            .map_err(|_| refused())
    }

    pub(crate) fn model(
        &self,
        bundle: &ArtifactDigest,
        child: &str,
    ) -> Option<Arc<dyn harw_core::ModelProvider>> {
        self.current(bundle, child)?.model.get().cloned()
    }

    pub(crate) fn install_project(
        &self,
        bundle: &ArtifactDigest,
        child: &str,
        offer: super::worker_project::WorkerProjectOffer,
    ) -> io::Result<()> {
        self.current(bundle, child).ok_or_else(refused)?;
        let project = super::worker_project::MountedWorkerProject::verify(offer)?;
        self.current(bundle, child)
            .ok_or_else(refused)?
            .project
            .set(Arc::new(project))
            .map_err(|_| refused())
    }

    pub(crate) fn project(
        &self,
        bundle: &ArtifactDigest,
        child: &str,
    ) -> Option<Arc<super::worker_project::MountedWorkerProject>> {
        self.current(bundle, child)?.project.get().cloned()
    }
}

async fn request_mount_grant(
    transport: &mut (impl AsyncRead + AsyncWrite + Unpin),
    broker: &NodeId,
    worker: &NodeId,
    bundle: ArtifactDigest,
    child: &str,
    setup_timeout: Duration,
) -> io::Result<Lease> {
    // The owner measures remaining time only after it receives this request.
    // Taking the base instant before writing the request conservatively
    // charges both directions of delivery and scheduling against our lease.
    if setup_timeout.is_zero() || setup_timeout > MAX_SETUP_TIMEOUT {
        return Err(refused());
    }
    let requested = Instant::now();
    let grant = tokio::time::timeout_at(requested + setup_timeout, async {
        transport.write_u8(MOUNT_REQUEST).await?;
        transport.flush().await?;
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
        || &grant.broker != broker
        || &grant.worker != worker
        || grant.bundle != bundle
        || grant.child != child
        || lease.is_zero()
        || lease > MAX_LEASE
    {
        return Err(refused());
    }
    let deadline = requested + lease;
    if Instant::now() >= deadline {
        return Err(refused());
    }
    Ok(Lease {
        bundle,
        child: child.to_owned(),
        deadline,
        cancellation: CancelToken::new(),
        model: OnceLock::new(),
        project: OnceLock::new(),
    })
}

type RetirementWait = Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

fn wait_for_retirement(token: &CancelToken) -> RetirementWait {
    let token = token.clone();
    Box::pin(async move { token.cancelled().await })
}

/// Worker end of the authenticated mounted channel. EOF, deadline, and
/// closing the channel retire its factory evidence and its application I/O.
pub struct MountedWorkerIpc<I = IsolatedWorkloadIpcClient> {
    transport: I,
    lease: Arc<Lease>,
    expiry: JoinHandle<()>,
    read_retired: RetirementWait,
    write_retired: RetirementWait,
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
        let broker = transport.peer().node_id.clone();
        let worker = transport.local_node_id().clone();
        let lease = request_mount_grant(
            &mut transport,
            &broker,
            &worker,
            bundle,
            child,
            setup_timeout,
        )
        .await?;
        Ok(Self::new(transport, lease))
    }
}

impl<I> MountedWorkerIpc<I> {
    fn new(transport: I, lease: Lease) -> Self {
        let read_retired = wait_for_retirement(&lease.cancellation);
        let write_retired = wait_for_retirement(&lease.cancellation);
        // The channel owns one deadline task. Neither split half polls
        // that timer or can replace its waker.
        let deadline = lease.deadline;
        let cancellation = lease.cancellation.clone();
        let expiry = tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => {}
                () = tokio::time::sleep_until(deadline) => {
                    cancellation.cancel(CancelReason::LeaseLost);
                }
            }
        });
        Self {
            transport,
            lease: Arc::new(lease),
            expiry,
            read_retired,
            write_retired,
        }
    }

    /// Evidence for this exact mounted runtime.
    #[must_use]
    pub fn evidence(&self) -> WorkerMountEvidence {
        WorkerMountEvidence(Arc::downgrade(&self.lease))
    }

    /// Cancellation owned by this attempt. A parent Cancel or transport
    /// retirement closes admission for this mounted worker.
    #[must_use]
    pub fn cancellation(&self) -> CancelToken {
        self.lease.cancellation.clone()
    }

    fn retire(&self) {
        self.lease.cancellation.cancel(CancelReason::LeaseLost);
    }
}

impl Lease {
    fn check_io(&self, cx: &mut Context<'_>, retired: &mut RetirementWait) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            self.cancellation.cancel(CancelReason::LeaseLost);
        }
        if self.cancellation.is_cancelled() || retired.as_mut().poll(cx).is_ready() {
            return Err(refused());
        }
        Ok(())
    }
}

impl<I> Drop for MountedWorkerIpc<I> {
    fn drop(&mut self) {
        self.retire();
        self.expiry.abort();
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for MountedWorkerIpc<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let channel = self.get_mut();
        channel.lease.check_io(cx, &mut channel.read_retired)?;
        let before = buf.filled().len();
        let needs_bytes = buf.remaining() != 0;
        let next = Pin::new(&mut channel.transport).poll_read(cx, buf);
        if matches!(next, Poll::Ready(Err(_)))
            || (matches!(next, Poll::Ready(Ok(()))) && needs_bytes && before == buf.filled().len())
        {
            channel.retire();
        }
        next
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for MountedWorkerIpc<I> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let channel = self.get_mut();
        channel.lease.check_io(cx, &mut channel.write_retired)?;
        let next = Pin::new(&mut channel.transport).poll_write(cx, bytes);
        if matches!(next, Poll::Ready(Err(_))) {
            channel.retire();
        }
        next
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let channel = self.get_mut();
        channel.lease.check_io(cx, &mut channel.write_retired)?;
        let next = Pin::new(&mut channel.transport).poll_flush(cx);
        if matches!(next, Poll::Ready(Err(_))) {
            channel.retire();
        }
        next
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let channel = self.get_mut();
        channel.lease.check_io(cx, &mut channel.write_retired)?;
        let next = Pin::new(&mut channel.transport).poll_shutdown(cx);
        if next.is_ready() {
            channel.retire();
        }
        next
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
            model: OnceLock::new(),
            project: OnceLock::new(),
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

    #[tokio::test]
    async fn closing_the_owner_stream_retires_evidence_with_a_queued_task() -> TestResult {
        let bundle = ArtifactDigest::of(b"worker");
        let (transport, mut owner) = tokio::io::duplex(MAX_FRAME);
        let mut mounted = MountedWorkerIpc::new(
            transport,
            Lease {
                bundle,
                child: "leaf".to_owned(),
                deadline: Instant::now() + Duration::from_secs(10),
                cancellation: CancelToken::new(),
                model: OnceLock::new(),
                project: OnceLock::new(),
            },
        );
        let evidence = mounted.evidence();
        let pending = evidence
            .turn_token(&bundle, "leaf")
            .ok_or("missing live turn token")?;
        owner.write_all(b"queued task").await?;
        owner.shutdown().await?;
        let mut task = [0; 11];
        mounted.read_exact(&mut task).await?;
        assert_eq!(&task, b"queued task");
        assert_eq!(mounted.read(&mut [0]).await?, 0);
        tokio::time::timeout(Duration::from_secs(1), pending.cancelled()).await?;
        assert!(evidence.turn_token(&bundle, "leaf").is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_read_keeps_its_expiry_after_a_successful_write_and_flush() -> TestResult {
        use std::{future::poll_fn, pin::pin};
        use tokio::sync::{mpsc, oneshot};

        let bundle = ArtifactDigest::of(b"worker");
        let (transport, owner) = tokio::io::duplex(MAX_FRAME);
        let ttl = Duration::from_secs(3);
        let mounted = MountedWorkerIpc::new(
            transport,
            Lease {
                bundle,
                child: "leaf".to_owned(),
                deadline: Instant::now() + ttl,
                cancellation: CancelToken::new(),
                model: OnceLock::new(),
                project: OnceLock::new(),
            },
        );
        let evidence = mounted.evidence();
        let pending = evidence
            .turn_token(&bundle, "leaf")
            .ok_or("missing live turn token")?;
        let (mut read, mut write) = tokio::io::split(mounted);
        let (reading, read_started) = oneshot::channel();
        let reader = tokio::spawn(async move {
            let mut quiet = pin!(read.read_u8());
            let first = poll_fn(|cx| Poll::Ready(quiet.as_mut().poll(cx))).await;
            assert!(first.is_pending());
            let _ = reading.send(());
            quiet.await
        });

        read_started.await?;
        let (flushed, flush_finished) = oneshot::channel();
        let (_mailbox, mut events) = mpsc::channel::<()>(1);
        let writer = tokio::spawn(async move {
            write.write_all(b"event").await?;
            write.flush().await?;
            let _ = flushed.send(());
            // Like the worker event writer, stop polling the stream while
            // waiting for another event. The quiet owner stays connected.
            let _ = events.recv().await;
            Ok::<_, io::Error>(())
        });
        flush_finished.await?;

        tokio::time::advance(ttl).await;
        let retired = tokio::time::timeout(Duration::from_secs(1), pending.cancelled()).await;
        // Check the pending token before any factory check can itself notice
        // the deadline and retire the attempt.
        if retired.is_ok() {
            assert!(evidence.turn_token(&bundle, "leaf").is_none());
        }
        reader.abort();
        writer.abort();
        drop(owner);
        retired?;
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
                cancellation: CancelToken::new(),
                model: OnceLock::new(),
                project: OnceLock::new(),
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
        lease.cancellation.cancel(CancelReason::LeaseLost);
        assert!(!evidence.matches(&bundle, "leaf"));

        let lease = make_lease();
        let evidence = WorkerMountEvidence(Arc::downgrade(&lease));
        drop(lease);
        assert!(!evidence.matches(&bundle, "leaf"));
    }
}

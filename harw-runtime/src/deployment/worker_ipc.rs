//! Joins an encrypted IPC stream to the attempt owned by the job manager.
//! Provisioning must arrange a private per-attempt socket and deliver the
//! ephemeral public pins through the owner-controlled setup of that attempt.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use harw_node_transport::workload_ipc::{
    KernelPeer, WorkloadIpcIdentity, WorkloadIpcPin, WorkloadIpcServer,
};
use harw_tool_job::{JobId, WorkerProcessBinding};
use harw_types::cancel::CancelToken;
use harw_types::{ContentDigest, NodeId};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::UnixStream,
    time::Instant,
};

use crate::{RuntimeError, RuntimeResult};

const MAX_HANDSHAKE: Duration = Duration::from_secs(8);
const MAX_SESSION: Duration = Duration::from_secs(30 * 60);

fn refused(reason: impl Into<String>) -> RuntimeError {
    RuntimeError::Config {
        detail: reason.into(),
    }
}

/// The independently derived broker and worker identities for one native
/// attempt. The caller provisions the corresponding public keys to the two
/// processes through its protected per-attempt setup.
///
/// # Errors
/// A generated transport identifier is unavailable.
pub fn attempt_identities(process: &WorkerProcessBinding) -> RuntimeResult<(NodeId, NodeId)> {
    let source = format!(
        "harw.worker-ipc.v1\0{}\0{}",
        process.source(),
        process.job_id()
    );
    let digest = ContentDigest::of(source.as_bytes());
    let identity = |role| {
        NodeId::try_from_str(&format!("{role}-{digest}"))
            .map_err(|_| refused("workload IPC runtime identifier is invalid"))
    };
    Ok((identity("broker")?, identity("worker")?))
}

/// A broker-side application stream with a live attempt check on each I/O poll.
pub struct WorkerIpcChannel<I = WorkloadIpcServer> {
    transport: I,
    process: Arc<WorkerProcessBinding>,
    expires_at: Instant,
    cancel: CancelToken,
}

impl<I> WorkerIpcChannel<I> {
    /// Checks that a newly decoded operation may reach independent domain
    /// authorization. The domain owner still checks its grant at effect time.
    ///
    /// # Errors
    /// The attempt was stopped, cancelled or expired.
    pub fn admit_operation(&self) -> io::Result<()> {
        self.check_deadline()?;
        self.process.while_live(|| ()).ok_or_else(retired)
    }

    fn check_deadline(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() || Instant::now() >= self.expires_at {
            return Err(retired());
        }
        Ok(())
    }

    fn poll_io<T>(
        &mut self,
        f: impl FnOnce(Pin<&mut I>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>>
    where
        I: Unpin,
    {
        self.check_deadline()?;
        self.process
            .while_live(|| f(Pin::new(&mut self.transport)))
            .unwrap_or_else(|| Poll::Ready(Err(retired())))
    }
}

fn retired() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "worker IPC authorization ended",
    )
}

impl<I: AsyncRead + Unpin> AsyncRead for WorkerIpcChannel<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().poll_io(|io| io.poll_read(cx, buf))
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for WorkerIpcChannel<I> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().poll_io(|io| io.poll_write(cx, data))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_io(|io| io.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_io(|io| io.poll_shutdown(cx))
    }
}

/// One authenticated worker channel. The job owner and the caller's
/// cancellation both fence the session, including while its handler waits
/// for another frame.
pub struct AdmittedWorkerIpc {
    channel: WorkerIpcChannel,
}

impl AdmittedWorkerIpc {
    /// Authenticates the peer to the exact running job. An owner must obtain
    /// the binding from the actual job manager after the worker starts.
    ///
    /// # Errors
    /// The job is no longer live, the deadline passed, or authentication
    /// against its provisioned identity fails.
    pub async fn accept(
        process: WorkerProcessBinding,
        io: UnixStream,
        worker_uid: u32,
        identity: WorkloadIpcIdentity,
        worker_pin: &WorkloadIpcPin,
        expires_at: Instant,
        cancel: CancelToken,
    ) -> RuntimeResult<Self> {
        if worker_uid == 0 {
            return Err(refused("rootful workload IPC is refused"));
        }
        let (expected_broker, expected_worker) = attempt_identities(&process)?;
        if identity.pin().node_id != expected_broker || worker_pin.node_id != expected_worker {
            return Err(refused("workload IPC identity does not name this attempt"));
        }
        let remaining = expires_at.saturating_duration_since(Instant::now());
        if remaining.is_zero() || remaining > MAX_SESSION {
            return Err(refused("workload IPC deadline is outside policy"));
        }
        let expected = KernelPeer {
            pid: process.pid(),
            uid: worker_uid,
        };
        let handshake = identity.accept(io, expected, worker_pin, remaining.min(MAX_HANDSHAKE));
        let transport = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(refused("workload IPC cancelled")),
            () = process.revoked() => return Err(refused("workload IPC job no longer runs")),
            result = handshake => result.map_err(|error| refused(error.to_string()))?,
        };
        if !process.is_live() || cancel.is_cancelled() || Instant::now() >= expires_at {
            return Err(refused("workload IPC authorization ended during setup"));
        }
        Ok(Self {
            channel: WorkerIpcChannel {
                transport,
                process: Arc::new(process),
                expires_at,
                cancel,
            },
        })
    }

    /// The actual local job record bound to this encrypted session.
    #[must_use]
    pub fn job_id(&self) -> &JobId {
        self.channel.process.job_id()
    }

    /// Drives the owner's typed protocol within the current authorization.
    /// The stream is dropped with the handler on stop, cancellation, expiry,
    /// or normal completion.
    ///
    /// # Errors
    /// The session ended before the handler, or the handler reported I/O
    /// failure.
    pub async fn run<T>(
        self,
        handler: impl for<'a> FnOnce(
            &'a mut WorkerIpcChannel,
        )
            -> Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>,
    ) -> RuntimeResult<T> {
        let mut channel = self.channel;
        let process = Arc::clone(&channel.process);
        let expires_at = channel.expires_at;
        let cancel = channel.cancel.clone();
        channel
            .admit_operation()
            .map_err(|error| refused(error.to_string()))?;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(refused("workload IPC cancelled")),
            () = process.revoked() => Err(refused("workload IPC job no longer runs")),
            () = tokio::time::sleep_until(expires_at) => Err(refused("workload IPC expired")),
            result = async { handler(&mut channel).await } => result.map_err(|error| refused(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_tool_job::{
        Caller, JobManager, JobManagerConfig, JobOrigin, JobOwner, JobSignal, NoopNotifier,
        PreparedJob, StartRequest,
    };
    use std::{pin::pin, task::Waker};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        process::Command,
    };

    #[tokio::test]
    async fn pending_broker_read_and_operation_are_refused_during_stop_grace()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let port = Arc::new(
            harw_command::JobCommandPort::host(&home.path().join("commands"))
                .map_err(io::Error::other)?,
        );
        let manager = JobManager::with_command_port(
            JobManagerConfig::new(home.path()),
            Arc::new(NoopNotifier),
            port,
        )?;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "trap '' TERM; echo ready; read _"])
            .process_group(0);
        let mut job = manager
            .start_piped_with_origin(
                StartRequest {
                    name: "broker-test-worker".into(),
                    command: "broker test worker".into(),
                    cwd: None,
                    env_keys: Vec::new(),
                    notify_every: Duration::ZERO,
                    owner: JobOwner::new("parent", Vec::new()),
                },
                PreparedJob {
                    command,
                    executed_on_host: true,
                    env_cleared: false,
                },
                harw_tool_job::DEFAULT_MAX_PIPED_LINE_BYTES,
                JobOrigin::agent_child("worker"),
            )
            .await?;
        let ready = tokio::time::timeout(Duration::from_secs(3), job.stdout_lines.recv())
            .await?
            .ok_or("worker did not announce readiness")??;
        assert_eq!(ready, "ready");
        let process = manager
            .bind_worker_ipc(&job.job_id, "parent", "worker")
            .ok_or("exact worker binding")?;
        let (transport, mut peer) = tokio::io::duplex(16);
        let mut channel = WorkerIpcChannel {
            transport,
            process: Arc::new(process),
            expires_at: Instant::now() + Duration::from_secs(10),
            cancel: CancelToken::new(),
        };
        let mut stop = pin!(manager.stop(&job.job_id, Caller::Agent("parent"), JobSignal::Term));
        let mut cx = Context::from_waker(Waker::noop());
        let mut byte = [0];
        let (stop_pending, read_denied) = {
            let mut read = pin!(channel.read(&mut byte));
            assert!(read.as_mut().poll(&mut cx).is_pending());
            peer.write_all(b"x").await?;
            let stop_pending = stop.as_mut().poll(&mut cx).is_pending();
            let read_denied = matches!(read.as_mut().poll(&mut cx),
                Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied);
            (stop_pending, read_denied)
        };
        let write_denied = channel.write(b"y").await.is_err();
        let operation_denied = channel.admit_operation().is_err();
        let child_still_running = std::path::Path::new("/proc")
            .join(channel.process.pid().to_string())
            .exists();
        manager
            .stop(&job.job_id, Caller::Agent("parent"), JobSignal::Kill)
            .await?;
        assert!(stop_pending && child_still_running);
        assert!(read_denied && write_denied && operation_denied);
        assert_eq!(byte, [0]);
        Ok(())
    }
}

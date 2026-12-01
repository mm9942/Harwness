//! Joins an encrypted IPC stream to the attempt owned by the job manager.
//! Provisioning must arrange a private per-attempt socket and deliver the
//! ephemeral public pins through the owner-controlled setup of that attempt.

use std::{future::Future, io, pin::Pin, time::Duration};

use harw_node_transport::workload_ipc::{
    KernelPeer, WorkloadIpcIdentity, WorkloadIpcPin, WorkloadIpcServer,
};
use harw_tool_job::{JobId, WorkerProcessBinding};
use harw_types::cancel::CancelToken;
use harw_types::{ContentDigest, NodeId};
use tokio::{net::UnixStream, time::Instant};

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

/// One authenticated worker channel. The job owner and the caller's
/// cancellation both fence the session, including while its handler waits
/// for another frame.
pub struct AdmittedWorkerIpc {
    transport: WorkloadIpcServer,
    process: WorkerProcessBinding,
    expires_at: Instant,
    cancel: CancelToken,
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
            transport,
            process,
            expires_at,
            cancel,
        })
    }

    /// The actual local job record bound to this encrypted session.
    #[must_use]
    pub fn job_id(&self) -> &JobId {
        self.process.job_id()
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
            &'a mut WorkloadIpcServer,
        )
            -> Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>,
    ) -> RuntimeResult<T> {
        let Self {
            mut transport,
            process,
            expires_at,
            cancel,
        } = self;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(refused("workload IPC cancelled")),
            () = process.revoked() => Err(refused("workload IPC job no longer runs")),
            () = tokio::time::sleep_until(expires_at) => Err(refused("workload IPC expired")),
            result = handler(&mut transport) => result.map_err(|error| refused(error.to_string())),
        }
    }
}

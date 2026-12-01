//! A Linux Unix stream authenticated by the kernel and separate ephemeral
//! ML-DSA-65 identities. The job owner supplies the exact current process and
//! pins from protected provisioning. An encrypted stream alone grants no
//! workload, artifact, or tool authority.

use std::io;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_types::NodeId;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;

use crate::{
    AuthenticatedPeer, LocalNode, ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN, NodeIdentity,
    NodeSigner, NodeTransportClient, NodeTransportServer, PinnedPeers, ServerOptions, SignFuture,
    SignerError, TranscriptWrappedSigner, TranscriptWrappedVerifier, TransportError,
};

const MAX_HANDSHAKE: Duration = Duration::from_secs(8);

/// The kernel identity of the exact broker or worker process expected by
/// the job owner. A PID on its own does not identify a live attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelPeer {
    /// PID in the receiving process's PID namespace.
    pub pid: NonZeroU32,
    /// Expected UID as seen in the receiving process's user namespace.
    pub uid: u32,
}

/// Public pin delivered through protected job provisioning.
#[derive(Clone, PartialEq, Eq)]
pub struct WorkloadIpcPin {
    /// The ephemeral runtime identity derived for this attempt and role.
    pub node_id: NodeId,
    /// Raw ML-DSA-65 key.
    pub public_key: [u8; ML_DSA_65_PUBLIC_KEY_LEN],
}

/// Admission failures for a workload IPC stream.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkloadIpcError {
    /// Kernel credentials do not match the provisioned process.
    #[error("workload IPC peer process does not match provisioning")]
    KernelPeerMismatch,
    /// The two sides must carry independent ephemeral identities.
    #[error("workload IPC endpoint identities must be distinct")]
    Pin,
    /// The configured deadline is outside the IPC policy bounds.
    #[error("invalid workload IPC handshake deadline")]
    Deadline,
    /// Kernel credentials cannot be read.
    #[error("workload IPC credentials unavailable: {0}")]
    Credentials(#[from] io::Error),
    /// TLS or ephemeral-key authentication failed.
    #[error(transparent)]
    Transport(#[from] TransportError),
}

struct WorkloadSigner(PqdsaKeyPair);

impl NodeSigner for WorkloadSigner {
    fn sign<'a>(&'a self, payload: &'a [u8]) -> SignFuture<'a> {
        let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
        let result = self.0.sign(payload, &mut signature).map(|size| {
            signature.truncate(size);
            signature
        });
        Box::pin(std::future::ready(
            result.map_err(|_| SignerError::new("workload IPC signature failed")),
        ))
    }
}

/// The server side of an authenticated worker IPC stream.
pub type WorkloadIpcServer = WorkloadIpc<tokio_rustls::server::TlsStream<UnixStream>>;

/// The worker side of an authenticated worker IPC stream.
pub type WorkloadIpcClient = WorkloadIpc<tokio_rustls::client::TlsStream<UnixStream>>;

/// A fresh identity consumed by one handshake. The private key remains in
/// this process. No AuthHub, node enrollment or Onion identity is reused.
pub struct WorkloadIpcIdentity {
    local: LocalNode,
    pin: WorkloadIpcPin,
}

impl WorkloadIpcIdentity {
    /// Generates a fresh signing key scoped by the caller's attempt and role.
    ///
    /// # Errors
    /// The cryptographic backend could not generate a key.
    pub fn generate(node_id: NodeId) -> Result<Self, WorkloadIpcError> {
        let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .map_err(|_| TransportError::Crypto("workload IPC key generation"))?;
        let public_key: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = key
            .public_key()
            .as_ref()
            .try_into()
            .map_err(|_| TransportError::Crypto("workload IPC public key length"))?;
        let local = LocalNode::new(
            NodeIdentity {
                node_id: node_id.clone(),
                public_key: public_key.to_vec(),
                key_ref: "ephemeral-workload-ipc".to_owned(),
            },
            Arc::new(TranscriptWrappedSigner::for_service(WorkloadSigner(key))),
        );
        Ok(Self {
            local,
            pin: WorkloadIpcPin {
                node_id,
                public_key,
            },
        })
    }

    /// The public pin for provisioning the exact other process.
    #[must_use]
    pub fn pin(&self) -> WorkloadIpcPin {
        self.pin.clone()
    }

    fn check_setup(
        &self,
        io: &UnixStream,
        expected: KernelPeer,
        pin: &WorkloadIpcPin,
        timeout: Duration,
    ) -> Result<TranscriptWrappedVerifier<PinnedPeers>, WorkloadIpcError> {
        if timeout.is_zero() || timeout > MAX_HANDSHAKE {
            return Err(WorkloadIpcError::Deadline);
        }
        let credentials = io.peer_cred()?;
        let pid = credentials.pid().and_then(|pid| u32::try_from(pid).ok());
        if pid != Some(expected.pid.get()) || credentials.uid() != expected.uid {
            return Err(WorkloadIpcError::KernelPeerMismatch);
        }
        self.pinned_peer(pin)
    }

    fn pinned_peer(
        &self,
        pin: &WorkloadIpcPin,
    ) -> Result<TranscriptWrappedVerifier<PinnedPeers>, WorkloadIpcError> {
        if self.pin.node_id == pin.node_id || self.pin.public_key == pin.public_key {
            return Err(WorkloadIpcError::Pin);
        }
        let mut pins = PinnedPeers::new();
        pins.pin(pin.node_id.clone(), pin.public_key.to_vec())
            .map_err(|_| WorkloadIpcError::Pin)?;
        Ok(TranscriptWrappedVerifier::for_service(pins))
    }

    /// Admits the exact provisioned worker to the broker over its Unix socket.
    ///
    /// # Errors
    /// The kernel identity, ephemeral pin or deadline does not match.
    pub async fn accept(
        self,
        io: UnixStream,
        expected: KernelPeer,
        pin: &WorkloadIpcPin,
        timeout: Duration,
    ) -> Result<WorkloadIpcServer, WorkloadIpcError> {
        let pins = self.check_setup(&io, expected, pin, timeout)?;
        let server = NodeTransportServer::new(
            self.local,
            Arc::new(pins),
            ServerOptions {
                handshake_timeout: timeout,
                max_connections: 1,
                replay_capacity: 1,
                ..ServerOptions::default()
            },
        )?;
        let (peer, io) = server.accept_workload(io).await?;
        Ok(WorkloadIpc {
            peer,
            kernel_peer: Some(expected),
            io,
        })
    }

    /// Connects a sandboxed client to the broker pin delivered through its
    /// private launch pipe. The broker PID can be invisible across PID
    /// namespaces. The broker still checks the exact worker PID, UID and
    /// attempt. This entry has no TCP or plaintext fallback.
    ///
    /// # Errors
    /// The Unix credentials are unavailable, the pin is wrong, or TLS fails.
    pub async fn connect_from_isolated_worker(
        self,
        io: UnixStream,
        pin: &WorkloadIpcPin,
        timeout: Duration,
    ) -> Result<WorkloadIpcClient, WorkloadIpcError> {
        if timeout.is_zero() || timeout > MAX_HANDSHAKE {
            return Err(WorkloadIpcError::Deadline);
        }
        let credentials = io.peer_cred()?;
        let pins = self.pinned_peer(pin)?;
        let (peer, io) =
            NodeTransportClient::secure_workload(io, &self.local, &pin.node_id, &pins, timeout)
                .await?;
        Ok(WorkloadIpc {
            peer,
            kernel_peer: credentials
                .pid()
                .and_then(|pid| u32::try_from(pid).ok())
                .and_then(NonZeroU32::new)
                .map(|pid| KernelPeer {
                    pid,
                    uid: credentials.uid(),
                }),
            io,
        })
    }

    /// Connects a worker to the exact provisioned broker over its Unix socket.
    ///
    /// # Errors
    /// The kernel identity, ephemeral pin or deadline does not match.
    pub async fn connect(
        self,
        io: UnixStream,
        expected: KernelPeer,
        pin: &WorkloadIpcPin,
        timeout: Duration,
    ) -> Result<WorkloadIpcClient, WorkloadIpcError> {
        let pins = self.check_setup(&io, expected, pin, timeout)?;
        let (peer, io) =
            NodeTransportClient::secure_workload(io, &self.local, &pin.node_id, &pins, timeout)
                .await?;
        Ok(WorkloadIpc {
            peer,
            kernel_peer: Some(expected),
            io,
        })
    }
}

/// An admitted encrypted stream with its observed kernel and runtime peer.
/// The caller still owns job lifetime, revocation and application framing.
pub struct WorkloadIpc<I> {
    peer: AuthenticatedPeer,
    kernel_peer: Option<KernelPeer>,
    io: I,
}

impl<I> WorkloadIpc<I> {
    /// Runtime identity authenticated on this stream.
    #[must_use]
    pub fn peer(&self) -> &AuthenticatedPeer {
        &self.peer
    }

    /// The provisioned process that the kernel proved on this stream.
    #[must_use]
    pub fn kernel_peer(&self) -> Option<KernelPeer> {
        self.kernel_peer
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for WorkloadIpc<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buffer)
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for WorkloadIpc<I> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buffer)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use harw_types::NodeId;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn workload_key_proof_binds_service_transcript_purpose() -> TestResult {
        use crate::NodeVerifier as _;
        let node = NodeId::try_from_str("workload-purpose-test")?;
        let identity = WorkloadIpcIdentity::generate(node.clone())?;
        let raw = [crate::handshake::TRANSCRIPT_DOMAIN, b"purpose-fixture"].concat();
        let signature = identity.local.signer.sign(&raw).await?;
        let mut pins = PinnedPeers::new();
        pins.pin(node.clone(), identity.pin().public_key.to_vec())?;
        assert!(pins.verify(&node, &raw, &signature).is_err());
        assert!(
            TranscriptWrappedVerifier::new(pins.clone())
                .verify(&node, &raw, &signature)
                .is_err()
        );
        TranscriptWrappedVerifier::for_service(pins).verify(&node, &raw, &signature)?;
        Ok(())
    }

    #[tokio::test]
    async fn encrypted_workload_ipc_checks_peer_process_and_ephemeral_pin() -> TestResult {
        let (worker_io, broker_io) = UnixStream::pair()?;
        let expected = KernelPeer {
            pid: NonZeroU32::new(std::process::id()).ok_or("pid")?,
            uid: worker_io.peer_cred()?.uid(),
        };
        let worker = WorkloadIpcIdentity::generate(NodeId::try_from_str("worker-attempt-7")?)?;
        let broker = WorkloadIpcIdentity::generate(NodeId::try_from_str("broker-attempt-7")?)?;
        let worker_pin = worker.pin();
        let broker_pin = broker.pin();
        let (worker, broker) = tokio::join!(
            worker.connect(worker_io, expected, &broker_pin, Duration::from_secs(2)),
            broker.accept(broker_io, expected, &worker_pin, Duration::from_secs(2)),
        );
        let mut worker = worker?;
        let mut broker = broker?;
        assert_eq!(worker.peer().node_id, broker_pin.node_id);
        assert_eq!(broker.peer().node_id, worker_pin.node_id);
        worker.write_all(b"bounded fixture").await?;
        worker.flush().await?;
        let mut plaintext = [0; 15];
        broker.read_exact(&mut plaintext).await?;
        assert_eq!(&plaintext, b"bounded fixture");
        Ok(())
    }

    #[tokio::test]
    async fn wrong_process_is_rejected_before_tls() -> TestResult {
        let (worker_io, broker_io) = UnixStream::pair()?;
        let expected = KernelPeer {
            pid: NonZeroU32::new(std::process::id() + 1).ok_or("pid")?,
            uid: worker_io.peer_cred()?.uid(),
        };
        let worker = WorkloadIpcIdentity::generate(NodeId::try_from_str("worker-attempt-8")?)?;
        let broker = WorkloadIpcIdentity::generate(NodeId::try_from_str("broker-attempt-8")?)?;
        let result = broker
            .accept(broker_io, expected, &worker.pin(), Duration::from_secs(2))
            .await;
        assert!(matches!(result, Err(WorkloadIpcError::KernelPeerMismatch)));
        Ok(())
    }

    #[tokio::test]
    async fn wrong_runtime_key_is_rejected_after_matching_kernel_credentials() -> TestResult {
        let (worker_io, broker_io) = UnixStream::pair()?;
        let expected = KernelPeer {
            pid: NonZeroU32::new(std::process::id()).ok_or("pid")?,
            uid: worker_io.peer_cred()?.uid(),
        };
        let worker_id = NodeId::try_from_str("worker-attempt-9")?;
        let worker = WorkloadIpcIdentity::generate(worker_id.clone())?;
        let other_attempt = WorkloadIpcIdentity::generate(worker_id)?;
        let broker = WorkloadIpcIdentity::generate(NodeId::try_from_str("broker-attempt-9")?)?;
        let broker_pin = broker.pin();
        let wrong_pin = other_attempt.pin();
        let (worker, broker) = tokio::join!(
            worker.connect(worker_io, expected, &broker_pin, Duration::from_secs(2)),
            broker.accept(broker_io, expected, &wrong_pin, Duration::from_secs(2)),
        );
        assert!(worker.is_err());
        assert!(matches!(broker, Err(WorkloadIpcError::Transport(_))));
        Ok(())
    }
}

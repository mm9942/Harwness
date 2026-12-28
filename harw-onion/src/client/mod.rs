//! Onion dialer (feature `client`) and the arti helpers shared with the
//! onion-service side.
//!
//! Tor is only a byte transport here: the streams returned by
//! [`OnionClient::dial`] carry no peer identity. Authentication happens in
//! the node transport layered on top.

mod isolation;
mod retry;
pub(crate) mod runtime;
#[cfg(all(feature = "vpn-client", unix))]
pub(super) mod vpn;

use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use arti_client::HasKind;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{BootstrapProgress, IsolationScope, OnionError, OnionLocator, OnionStage, OnionStream};
use retry::{circuit_retry_delay, dial_before_deadline, retry_circuit};
use runtime::{ArtiClient, create_client, map_arti_error, spawn_progress};

/// Storage locations of an embedded Tor client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnionClientConfig {
    /// Persistent arti state directory (guards, keystore). Must be private.
    pub state_dir: PathBuf,
    /// arti directory cache (consensus, microdescriptors). Must be private.
    pub cache_dir: PathBuf,
}

impl OnionClientConfig {
    /// Creates a configuration from a state and a cache directory.
    pub fn new(state_dir: impl Into<PathBuf>, cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            cache_dir: cache_dir.into(),
        }
    }
}

/// An embedded Tor client that dials `.onion` services.
///
/// Dropping it aborts its background bootstrap and progress tasks.
pub struct OnionClient {
    client: Arc<ArtiClient>,
    progress: watch::Receiver<BootstrapProgress>,
    tasks: Vec<JoinHandle<()>>,
}

const _: fn() = || {
    fn assert<T: Send + Sync>() {}
    assert::<OnionClient>();
};

impl std::fmt::Debug for OnionClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnionClient")
            .field("progress", &*self.progress.borrow())
            .finish_non_exhaustive()
    }
}

impl OnionClient {
    /// Starts an embedded Tor client without waiting for the network.
    ///
    /// Installs the rustls crypto provider, creates the arti client and
    /// spawns its bootstrap plus a progress forwarder on the current tokio
    /// runtime (which must be a multi-thread runtime).
    pub fn launch(config: &OnionClientConfig) -> Result<Self, OnionError> {
        let client = create_client(&config.state_dir, &config.cache_dir)?;
        let (progress, progress_task) = spawn_progress(&client);
        let bootstrap_client = Arc::clone(&client);
        let bootstrap_task = tokio::spawn(async move {
            if let Err(error) = bootstrap_client.bootstrap().await {
                let error = map_arti_error(error, OnionStage::Bootstrap);
                tracing::debug!(%error, "initial tor bootstrap failed; dial will retry");
            }
        });
        tracing::info!("tor client started");
        Ok(Self {
            client,
            progress,
            tasks: vec![progress_task, bootstrap_task],
        })
    }

    /// Returns the current bootstrap progress snapshot without blocking.
    pub fn progress(&self) -> BootstrapProgress {
        self.progress.borrow().clone()
    }

    /// Returns a receiver that observes every bootstrap progress change.
    pub fn subscribe(&self) -> watch::Receiver<BootstrapProgress> {
        self.progress.clone()
    }

    /// Opens a Tor stream to `locator`, bootstrapping first if needed.
    ///
    /// The whole operation (bootstrap plus rendezvous) is bounded by
    /// `timeout`; deadline errors distinguish bootstrap from the onion dial.
    pub async fn dial(
        &self,
        locator: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_inner(locator, IsolationScope::SESSION, timeout, false, None)
            .await
    }

    /// Opens a Tor stream with one fresh-circuit retry for a transient error
    /// or a stalled first dial. Bootstrap and both dials share `timeout`.
    pub async fn dial_with_retry(
        &self,
        locator: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_inner(locator, IsolationScope::SESSION, timeout, true, None)
            .await
    }

    /// Bounds cold bootstrap and circuit establishment independently.
    pub async fn dial_with_bootstrap_budget(
        &self,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_inner(
            locator,
            IsolationScope::SESSION,
            bootstrap_timeout,
            true,
            Some(dial_timeout),
        )
        .await
    }

    /// Dials the selected v3 service and preserves its route provenance.
    pub async fn dial_files(
        &self,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedOnionStream, OnionError> {
        self.dial_files_lane(locator, 0, bootstrap_timeout, dial_timeout)
            .await
    }

    /// Dials the selected v3 service on the circuit group of one Files lane.
    /// An unknown lane fails before bootstrap.
    pub async fn dial_files_lane(
        &self,
        locator: &OnionLocator,
        lane: u8,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedOnionStream, OnionError> {
        let scope = IsolationScope::files_lane(lane)?;
        self.dial_inner(locator, scope, bootstrap_timeout, true, Some(dial_timeout))
            .await
            .map(|io| crate::DialedOnionStream {
                io,
                locator: locator.clone(),
            })
    }

    /// Dials a Session-purpose stream which retains this client until the
    /// resulting I/O is dropped, including after an HTTP upgrade.
    pub async fn dial_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_with_bootstrap_budget(locator, bootstrap_timeout, dial_timeout)
            .await
            .map(|io| self.retain_stream(io))
    }

    /// Dials a sealed Files-purpose stream which retains this client until
    /// the resulting I/O is dropped. Only a genuine Files dial creates it.
    pub async fn dial_files_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedOnionStream, OnionError> {
        self.dial_files_lane_retaining_client(locator, 0, bootstrap_timeout, dial_timeout)
            .await
    }

    /// Dials one Files lane and retains this client like
    /// [`Self::dial_files_retaining_client`].
    pub async fn dial_files_lane_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        lane: u8,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedOnionStream, OnionError> {
        self.dial_files_lane(locator, lane, bootstrap_timeout, dial_timeout)
            .await
            .map(|stream| crate::DialedOnionStream {
                io: self.retain_stream(stream.into_io()),
                locator: locator.clone(),
            })
    }

    /// Return the actual local isolation group and pinned locator alongside
    /// the upgraded I/O lifetime, without accepting caller-provided I/O.
    pub async fn dial_sealed_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        scope: IsolationScope,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedIsolatedOnionStream, OnionError> {
        let io = self
            .dial_inner(locator, scope, bootstrap_timeout, true, Some(dial_timeout))
            .await?;
        Ok(crate::DialedIsolatedOnionStream {
            io: self.retain_stream(io),
            locator: locator.clone(),
            scope,
        })
    }

    /// Dial the selected DoD route and keep this client alive across upgrades.
    pub async fn dial_dod_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedDodOnionStream, OnionError> {
        self.dial_inner(
            locator,
            IsolationScope::DOD,
            bootstrap_timeout,
            true,
            Some(dial_timeout),
        )
        .await
        .map(|io| crate::DialedDodOnionStream {
            io: self.retain_stream(io),
            locator: locator.clone(),
        })
    }

    /// Dial the selected Assistant route and keep this client alive across upgrades.
    pub async fn dial_assistant_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedAssistantOnionStream, OnionError> {
        self.dial_inner(
            locator,
            IsolationScope::ASSISTANT,
            bootstrap_timeout,
            true,
            Some(dial_timeout),
        )
        .await
        .map(|io| crate::DialedAssistantOnionStream {
            io: self.retain_stream(io),
            locator: locator.clone(),
        })
    }

    /// Dial the pinned service on its separate Terminal circuit group.
    pub async fn dial_terminal(
        &self,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedTerminalOnionStream, OnionError> {
        self.dial_inner(
            locator,
            IsolationScope::TERMINAL,
            bootstrap_timeout,
            true,
            Some(dial_timeout),
        )
        .await
        .map(|io| crate::DialedTerminalOnionStream {
            io,
            locator: locator.clone(),
        })
    }

    /// Keep the Arti runtime alive across the terminal HTTP upgrade.
    pub async fn dial_terminal_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedTerminalOnionStream, OnionError> {
        self.dial_terminal(locator, bootstrap_timeout, dial_timeout)
            .await
            .map(|mut stream| {
                stream.io = self.retain_stream(stream.io);
                stream
            })
    }

    /// Opens one stream in the Owner Status circuit group. The caller must
    /// authenticate the selected peer, and bootstrap and dial share `timeout`.
    pub async fn dial_owner_status(
        &self,
        locator: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        let scope = isolation::owner_status_scope()?;
        self.dial_inner(locator, scope, timeout, false, None).await
    }

    /// Open neutral byte I/O in a caller-selected local isolation group.
    /// Bootstrap and rendezvous share one timeout. Application authentication is separate.
    pub async fn dial_isolated(
        &self,
        locator: &OnionLocator,
        scope: IsolationScope,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_inner(locator, scope, timeout, true, None).await
    }

    /// Open an isolated stream that keeps this client alive across upgrades.
    pub async fn dial_isolated_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        scope: IsolationScope,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_isolated(locator, scope, timeout)
            .await
            .map(|io| self.retain_stream(io))
    }

    /// Keep the isolated stream and this Arti owner together. Bootstrap
    /// and circuit establishment each run within the caller's deadline.
    pub async fn dial_isolated_retaining_client_before(
        self: &Arc<Self>,
        locator: &OnionLocator,
        scope: IsolationScope,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
        deadline: Instant,
    ) -> Result<OnionStream, OnionError> {
        let io = retry::dial_with_budgets(
            deadline,
            bootstrap_timeout,
            dial_timeout,
            self.bootstrap(),
            |until| self.connect_before(locator, scope, true, until),
        )
        .await?;
        Ok(self.retain_stream(io))
    }

    /// Dial the pinned client-plane service on its separate operator command circuit group.
    pub async fn dial_operator_command_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<crate::DialedOperatorCommandOnionStream, OnionError> {
        self.dial_inner(
            locator,
            IsolationScope::OPERATOR_COMMAND,
            bootstrap_timeout,
            true,
            Some(dial_timeout),
        )
        .await
        .map(|io| crate::DialedOperatorCommandOnionStream {
            io: self.retain_stream(io),
            locator: locator.clone(),
        })
    }

    fn retain_stream(self: &Arc<Self>, io: OnionStream) -> OnionStream {
        Box::pin(RetainedOnionStream {
            io,
            _client: Arc::clone(self),
        })
    }

    async fn bootstrap(&self) -> Result<(), OnionError> {
        let started = Instant::now();
        let result = self
            .client
            .bootstrap()
            .await
            .map_err(|error| map_arti_error(error, OnionStage::Bootstrap));
        tracing::trace!(
            phase = "tor_bootstrap",
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            completed = result.is_ok(),
            "onion transport phase"
        );
        result
    }

    async fn connect_before(
        &self,
        locator: &OnionLocator,
        scope: IsolationScope,
        retry: bool,
        deadline: Instant,
    ) -> Result<OnionStream, OnionError> {
        let connect = |fresh| async move {
            let prefs = isolation::preferences(locator, scope, fresh);
            if fresh {
                tracing::debug!(onion = %locator.redacted(), "retrying with a fresh onion circuit");
            }
            self.client
                .connect_with_prefs((locator.host(), locator.port()), &prefs)
                .await
        };
        let stream = if retry {
            let start = Instant::now();
            retry_circuit(
                retry::initial_circuit_budget(start, deadline),
                || Instant::now() < deadline,
                connect,
                |error| circuit_retry_delay(error.kind()),
            )
            .await
            .ok_or_else(|| OnionError::ConnectTimeout(deadline.saturating_duration_since(start)))?
        } else {
            connect(false).await
        }
        .map_err(|error| map_arti_error(error, OnionStage::Dial))?;
        Ok(Box::pin(stream))
    }

    async fn dial_inner(
        &self,
        locator: &OnionLocator,
        scope: IsolationScope,
        timeout: Duration,
        retry: bool,
        dial_timeout: Option<Duration>,
    ) -> Result<OnionStream, OnionError> {
        let started = Instant::now();
        let deadline = started + timeout;
        let attempt = |deadline| self.connect_before(locator, scope, retry, deadline);
        let bootstrap = self.bootstrap();
        let result = match dial_timeout {
            Some(dial_timeout) => {
                retry::dial_separate(deadline, timeout, dial_timeout, bootstrap, attempt).await
            }
            None => dial_before_deadline(deadline, timeout, bootstrap, attempt(deadline)).await,
        };
        if let Err(error) = &result {
            tracing::debug!(onion = %locator.redacted(), stage = ?error.stage(), "onion dial failed");
        }
        tracing::trace!(
            phase = "tor_stream_total",
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            completed = result.is_ok(),
            "onion transport phase"
        );
        result
    }
}

impl Drop for OnionClient {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

// Keep Arti ownership in the I/O so Hyper, WebSocket and their split
// halves inherit it automatically when they take ownership of the stream.
struct RetainedOnionStream<C> {
    io: OnionStream,
    _client: Arc<C>,
}

impl<C> AsyncRead for RetainedOnionStream<C> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().io.as_mut().poll_read(cx, buf)
    }
}

impl<C> AsyncWrite for RetainedOnionStream<C> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().io.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().io.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().io.as_mut().poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::runtime::{client_config, install_crypto_provider, progress_of};
    use super::*;
    use arti_client::ErrorKind;
    use arti_client::status::BootstrapStatus;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_io_holds_client_until_last_stream_drops() -> TestResult {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir()?;
        let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
            dir.path().join("state"),
            dir.path().join("cache"),
        ))?);
        let runtime = Arc::downgrade(&client);
        let (one, mut one_peer) = tokio::io::duplex(16);
        let (two, mut two_peer) = tokio::io::duplex(16);
        let mut one = client.retain_stream(Box::pin(one));
        let mut two = client.retain_stream(Box::pin(two));
        drop(client);

        one_peer.write_u8(1).await?;
        assert_eq!(one.read_u8().await?, 1);
        assert!(runtime.upgrade().is_some());
        drop(one);

        two.write_u8(2).await?;
        assert_eq!(two_peer.read_u8().await?, 2);
        assert!(runtime.upgrade().is_some());
        drop(two);
        assert!(runtime.upgrade().is_none());
        Ok(())
    }

    #[test]
    fn client_config_builds_for_private_dirs() -> TestResult {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let cache = dir.path().join("cache");
        client_config(&state, &cache)?;
        Ok(())
    }

    #[test]
    fn vanguards_default_to_lite() -> TestResult {
        let dir = tempfile::tempdir()?;
        let cfg = client_config(&dir.path().join("state"), &dir.path().join("cache"))?;
        let v: &arti_client::config::vanguards::VanguardConfig = cfg.as_ref();
        assert_eq!(v.mode().to_string(), "lite");
        Ok(())
    }

    #[test]
    fn crypto_provider_install_is_idempotent() -> TestResult {
        install_crypto_provider()?;
        install_crypto_provider()?;
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            return Err("no default crypto provider after install".into());
        }
        Ok(())
    }

    #[test]
    fn progress_of_default_status_is_zero_and_not_ready() {
        let progress = progress_of(&BootstrapStatus::default());
        assert_eq!(progress.percent, 0);
        assert!(!progress.ready);
        assert!(!progress.summary.is_empty());
    }

    #[tokio::test]
    async fn onion_network_timeout_gets_one_fresh_attempt() {
        let mut attempts = Vec::new();
        let result = retry_circuit(
            Duration::from_secs(1),
            || true,
            |fresh| {
                attempts.push(fresh);
                std::future::ready(Err::<(), _>(ErrorKind::TorNetworkTimeout))
            },
            |kind| circuit_retry_delay(*kind),
        )
        .await;
        assert_eq!(attempts, [false, true]);
        assert_eq!(result, Some(Err(ErrorKind::TorNetworkTimeout)));
    }

    #[tokio::test]
    async fn bootstrap_deadline_does_not_start_an_onion_dial() {
        let total = Duration::from_millis(10);
        let result = dial_before_deadline::<()>(
            Instant::now() + total,
            total,
            std::future::pending(),
            async { panic!("expired bootstrap must not start an onion dial") },
        )
        .await;
        assert!(matches!(result, Err(OnionError::BootstrapTimeout(t)) if t == total));
    }

    #[tokio::test]
    async fn onion_dial_uses_the_same_deadline_after_bootstrap() {
        let total = Duration::from_secs(120);
        // A past deadline must not be replaced with another 120-second budget.
        let result = dial_before_deadline::<()>(
            Instant::now() - Duration::from_millis(1),
            total,
            std::future::ready(Ok(())),
            std::future::pending(),
        )
        .await;
        assert!(matches!(result, Err(OnionError::ConnectTimeout(t)) if t == total));
    }

    #[tokio::test]
    async fn other_onion_connect_errors_are_returned_without_retry() {
        let result = retry_circuit(
            Duration::from_secs(1),
            || true,
            |fresh| {
                assert!(!fresh);
                std::future::ready(Err::<(), _>(ErrorKind::OnionServiceWrongClientAuth))
            },
            |kind| circuit_retry_delay(*kind),
        )
        .await;
        assert_eq!(result, Some(Err(ErrorKind::OnionServiceWrongClientAuth)));
    }

    #[tokio::test]
    async fn stalled_onion_dial_leaves_time_for_a_fresh_attempt() {
        let result = retry_circuit(
            Duration::ZERO,
            || true,
            |fresh| async move {
                if fresh {
                    Ok::<_, ErrorKind>(())
                } else {
                    std::future::pending().await
                }
            },
            |kind| circuit_retry_delay(*kind),
        )
        .await;
        assert_eq!(result, Some(Ok(())));
    }

    #[test]
    fn temporary_circuit_refusal_waits_before_retrying() {
        let delay = circuit_retry_delay(ErrorKind::CircuitRefused);
        assert!(delay.is_some_and(|delay| !delay.is_zero()));
        assert!(circuit_retry_delay(ErrorKind::OnionServiceWrongClientAuth).is_none());
        assert!(circuit_retry_delay(ErrorKind::OnionServiceProtocolViolation).is_none());
    }

    #[test]
    fn incomplete_onion_directory_has_a_retry_delay() {
        assert_eq!(
            circuit_retry_delay(ErrorKind::BootstrapRequired),
            Some(Duration::from_secs(2))
        );
    }
}

impl OnionClient {
    /// Dial the explicitly selected R18 publication on its own circuit group.
    pub async fn dial_agent_tools_retaining_client(
        self: &Arc<Self>,
        locator: &OnionLocator,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_inner(
            locator,
            IsolationScope::from_label(b"harw.agent-tools.r18")?,
            bootstrap_timeout,
            true,
            Some(dial_timeout),
        )
        .await
        .map(|io| self.retain_stream(io))
    }
}

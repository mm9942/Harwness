//! Tor client for a TUN owner. Only relay sockets pass through the protection hook.

use std::io;
use std::net::SocketAddr;
use std::os::fd::{AsFd, BorrowedFd};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use arti_client::config::BoolOrAuto;
use arti_client::{HasKind, StreamPrefs, TorClient};
use async_trait::async_trait;
use futures::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpSocket, TcpStream};
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt as _};
use tor_rtcompat::tokio::TokioRustlsRuntime;
use tor_rtcompat::{
    CompoundRuntime, NetStreamListener, NetStreamProvider, RuntimeSubstExt, StreamOps,
};

use super::isolation::preferences;
use super::retry::{circuit_retry_delay, dial_before_deadline, retry_circuit};
use super::runtime::{client_config_builder, install_crypto_provider, map_arti_error};
use crate::{
    BootstrapProgress, IsolationScope, OnionClientConfig, OnionError, OnionLocator, OnionStage,
    OnionStream,
};

pub trait RelaySocketProtector: Send + Sync + 'static {
    /// Protect and bind the still-unconnected socket to the physical network.
    fn protect(&self, socket: BorrowedFd<'_>) -> io::Result<()>;
}

#[derive(Clone)]
pub(crate) struct ProtectedTcp {
    protector: Arc<dyn RelaySocketProtector>,
    #[cfg(feature = "protected-service")]
    retirement: Option<tokio_util::sync::CancellationToken>,
}

pub(crate) type ProtectedRuntime = CompoundRuntime<
    TokioRustlsRuntime,
    TokioRustlsRuntime,
    TokioRustlsRuntime,
    ProtectedTcp,
    TokioRustlsRuntime,
    TokioRustlsRuntime,
    TokioRustlsRuntime,
>;

pub(crate) type ArtiProtectedClient = TorClient<ProtectedRuntime>;

pub struct ProtectedOnionClient {
    hub: Arc<ArtiProtectedClient>,
    apps: Arc<ArtiProtectedClient>,
}

impl ProtectedOnionClient {
    pub fn new(
        config: &OnionClientConfig,
        protector: Arc<dyn RelaySocketProtector>,
    ) -> Result<Self, OnionError> {
        let hub = create_with_protected_tcp(
            config,
            ProtectedTcp {
                protector,
                #[cfg(feature = "protected-service")]
                retirement: None,
            },
        )?;
        let apps = hub.isolated_client();
        Ok(Self { hub, apps })
    }

    pub fn progress(&self) -> BootstrapProgress {
        super::runtime::progress_of(&self.hub.bootstrap_status())
    }

    pub async fn bootstrap(&self) -> Result<(), OnionError> {
        let started = tokio::time::Instant::now();
        let result = self
            .hub
            .bootstrap()
            .await
            .map_err(|error| map_arti_error(error, OnionStage::Bootstrap));
        tracing::trace!(
            phase = "protected_tor_bootstrap",
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            completed = result.is_ok(),
            "onion transport phase"
        );
        result
    }

    pub async fn dial_hub(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        self.dial_hub_scoped_once(target, IsolationScope::SESSION, timeout)
            .await
    }

    /// One protected hub attempt with an explicit local circuit partition.
    /// This keeps the hub's existing retry policy and never uses the apps client.
    pub async fn dial_hub_scoped_once(
        &self,
        target: &OnionLocator,
        scope: IsolationScope,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        let preferences = preferences(target, scope, false);
        self.dial(
            &self.hub,
            target.host(),
            target.port(),
            preferences,
            timeout,
        )
        .await
    }

    /// Open an Owner Status stream using only the current protected relay
    /// runtime. The caller must enforce the selected peer's application pin.
    pub async fn dial_owner_status(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        let scope = super::isolation::owner_status_scope()?;
        self.dial_hub_isolated(target, scope, timeout).await
    }

    /// Preserves the authenticated Onion route for the session adapter.
    pub async fn dial_hub_files(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<crate::DialedOnionStream, OnionError> {
        self.dial_hub_files_lane(target, 0, timeout).await
    }

    /// Dials the authenticated Onion route on the circuit group of one Files
    /// lane. An unknown lane fails before the dial.
    pub async fn dial_hub_files_lane(
        &self,
        target: &OnionLocator,
        lane: u8,
        timeout: Duration,
    ) -> Result<crate::DialedOnionStream, OnionError> {
        let preferences = preferences(target, IsolationScope::files_lane(lane)?, false);
        self.dial(
            &self.hub,
            target.host(),
            target.port(),
            preferences,
            timeout,
        )
        .await
        .map(|io| crate::DialedOnionStream {
            io,
            locator: target.clone(),
        })
    }

    /// Preserve the protected network owner, selected locator and isolation
    /// group through the authenticated application handshake.
    pub async fn dial_hub_sealed(
        &self,
        target: &OnionLocator,
        scope: IsolationScope,
        timeout: Duration,
    ) -> Result<crate::DialedIsolatedOnionStream, OnionError> {
        self.dial_hub_isolated(target, scope, timeout)
            .await
            .map(|io| crate::DialedIsolatedOnionStream {
                io,
                locator: target.clone(),
                scope,
            })
    }

    /// Dial the exact DoD locator in the protected Tor context.
    pub async fn dial_hub_dod(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<crate::DialedDodOnionStream, OnionError> {
        self.dial_hub_isolated(target, IsolationScope::DOD, timeout)
            .await
            .map(|io| crate::DialedDodOnionStream {
                io,
                locator: target.clone(),
            })
    }

    /// Dial the exact Assistant locator using the protected relay sockets.
    pub async fn dial_hub_assistant(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<crate::DialedAssistantOnionStream, OnionError> {
        self.dial_hub_isolated(target, IsolationScope::ASSISTANT, timeout)
            .await
            .map(|io| crate::DialedAssistantOnionStream {
                io,
                locator: target.clone(),
            })
    }

    /// Use the protected relay sockets and a separate Terminal circuit group.
    pub async fn dial_hub_terminal(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<crate::DialedTerminalOnionStream, OnionError> {
        self.dial(
            &self.hub,
            target.host(),
            target.port(),
            preferences(target, IsolationScope::TERMINAL, false),
            timeout,
        )
        .await
        .map(|io| crate::DialedTerminalOnionStream {
            io: Box::pin(super::RetainedOnionStream {
                io,
                _client: Arc::clone(&self.hub),
            }),
            locator: target.clone(),
        })
    }

    /// Open neutral byte I/O over the protected relay provider with one
    /// absolute timeout and a fresh isolation group on a transient retry.
    pub async fn dial_hub_isolated(
        &self,
        target: &OnionLocator,
        scope: IsolationScope,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        let deadline = tokio::time::Instant::now() + timeout;
        dial_before_deadline(
            deadline,
            timeout,
            self.bootstrap(),
            self.connect_isolated_before(target, scope, deadline),
        )
        .await
    }

    /// Keep bootstrap and the isolated circuit on this protected relay
    /// provider, each within the caller's remaining operation deadline.
    pub async fn dial_hub_isolated_before(
        &self,
        target: &OnionLocator,
        scope: IsolationScope,
        bootstrap_timeout: Duration,
        dial_timeout: Duration,
        deadline: tokio::time::Instant,
    ) -> Result<OnionStream, OnionError> {
        super::retry::dial_with_budgets(
            deadline,
            bootstrap_timeout,
            dial_timeout,
            self.bootstrap(),
            |until| self.connect_isolated_before(target, scope, until),
        )
        .await
    }

    async fn connect_isolated_before(
        &self,
        target: &OnionLocator,
        scope: IsolationScope,
        deadline: tokio::time::Instant,
    ) -> Result<OnionStream, OnionError> {
        let connect = |fresh| async move {
            self.hub
                .connect_with_prefs(
                    (target.host(), target.port()),
                    &preferences(target, scope, fresh),
                )
                .await
        };
        let start = tokio::time::Instant::now();
        let stream = retry_circuit(
            super::retry::initial_circuit_budget(start, deadline),
            || tokio::time::Instant::now() < deadline,
            connect,
            |error| circuit_retry_delay(error.kind()),
        )
        .await
        .ok_or_else(|| OnionError::ConnectTimeout(deadline.saturating_duration_since(start)))?
        .map_err(|error| map_arti_error(error, OnionStage::Dial))?;
        Ok(Box::pin(super::RetainedOnionStream {
            io: Box::pin(stream),
            _client: Arc::clone(&self.hub),
        }))
    }

    /// Connect to the pinned operator command route with the VPN-protected Tor context.
    pub async fn dial_hub_operator_command(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<crate::DialedOperatorCommandOnionStream, OnionError> {
        self.dial(
            &self.hub,
            target.host(),
            target.port(),
            preferences(target, IsolationScope::OPERATOR_COMMAND, false),
            timeout,
        )
        .await
        .map(|io| crate::DialedOperatorCommandOnionStream {
            io: Box::pin(super::RetainedOnionStream {
                io,
                _client: Arc::clone(&self.hub),
            }),
            locator: target.clone(),
        })
    }

    pub async fn dial_app_onion(
        &self,
        target: &OnionLocator,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        let mut preferences = StreamPrefs::new();
        preferences
            .connect_to_onion_services(BoolOrAuto::Explicit(true))
            .isolate_every_stream();
        self.dial(
            &self.apps,
            target.host(),
            target.port(),
            preferences,
            timeout,
        )
        .await
    }

    pub async fn dial_app_exit(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        let mut preferences = StreamPrefs::new();
        preferences
            .connect_to_onion_services(BoolOrAuto::Explicit(false))
            .connect_to_local_addrs(BoolOrAuto::Explicit(false))
            .isolate_every_stream();
        self.dial(&self.apps, host, port, preferences, timeout)
            .await
    }

    async fn dial(
        &self,
        client: &ArtiProtectedClient,
        host: &str,
        port: u16,
        preferences: StreamPrefs,
        timeout: Duration,
    ) -> Result<OnionStream, OnionError> {
        let deadline = tokio::time::Instant::now() + timeout;
        super::retry::dial_before_deadline(deadline, timeout, self.bootstrap(), async {
            let stream = client
                .connect_with_prefs((host, port), &preferences)
                .await
                .map_err(|error| map_arti_error(error, OnionStage::Dial))?;
            Ok::<OnionStream, OnionError>(Box::pin(stream))
        })
        .await
    }
}

#[cfg(feature = "protected-service")]
pub(crate) async fn dial_protected_role_peer(
    client: &ArtiProtectedClient,
    target: &OnionLocator,
    timeout: Duration,
    scope: IsolationScope,
) -> Result<OnionStream, OnionError> {
    let deadline = tokio::time::Instant::now() + timeout;
    dial_before_deadline(
        deadline,
        timeout,
        async {
            client
                .bootstrap()
                .await
                .map_err(|error| map_arti_error(error, OnionStage::Bootstrap))
        },
        async {
            let stream = client
                .connect_with_prefs(
                    (target.host(), target.port()),
                    &preferences(target, scope, false),
                )
                .await
                .map_err(|error| map_arti_error(error, OnionStage::Dial))?;
            Ok(Box::pin(stream) as OnionStream)
        },
    )
    .await
}

#[cfg(feature = "protected-service")]
pub(crate) fn protected_publisher_client(
    config: &OnionClientConfig,
    protector: Arc<dyn RelaySocketProtector>,
    retirement: tokio_util::sync::CancellationToken,
) -> Result<Arc<ArtiProtectedClient>, OnionError> {
    create_with_protected_tcp(
        config,
        ProtectedTcp {
            protector,
            retirement: Some(retirement),
        },
    )
}

fn create_with_protected_tcp(
    config: &OnionClientConfig,
    tcp: ProtectedTcp,
) -> Result<Arc<ArtiProtectedClient>, OnionError> {
    install_crypto_provider()?;
    let runtime =
        TokioRustlsRuntime::current().map_err(|error| OnionError::Runtime(error.to_string()))?;
    let runtime = runtime.with_tcp_provider(tcp);
    let mut config = client_config_builder(&config.state_dir, &config.cache_dir);
    // Arti's approximate tracked-memory quota is separate from application buffering.
    config.system().memory().max(128_usize * 1024 * 1024);
    let config = config
        .build()
        .map_err(|error| OnionError::Config(error.to_string()))?;
    TorClient::with_runtime(runtime)
        .config(config)
        .create_unbootstrapped()
        .map_err(|error| map_arti_error(error, OnionStage::Runtime))
}

pub(crate) struct RelayStream(Compat<TcpStream>);

impl AsyncRead for RelayStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, bytes)
    }
}

impl AsyncWrite for RelayStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_close(cx)
    }
}

impl StreamOps for RelayStream {}

pub(crate) enum NoListener {}

impl NetStreamListener for NoListener {
    type Stream = RelayStream;
    type Incoming = futures::stream::Empty<io::Result<(RelayStream, SocketAddr)>>;

    fn incoming(self) -> Self::Incoming {
        match self {}
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[async_trait]
impl NetStreamProvider for ProtectedTcp {
    type Stream = RelayStream;
    type Listener = NoListener;
    type ConnectOptions = ();
    type ListenOptions = tor_rtcompat::TcpListenOptions;

    async fn connect(&self, address: &SocketAddr, _: &()) -> io::Result<Self::Stream> {
        let socket = if address.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        #[cfg(feature = "protected-service")]
        if let Some(retirement) = &self.retirement {
            let retired = || io::Error::from(io::ErrorKind::NotConnected);
            if retirement.is_cancelled() {
                return Err(retired());
            }
            self.protector.protect(socket.as_fd())?;
            let stream = tokio::select! {
                biased;
                () = retirement.cancelled() => return Err(retired()),
                stream = socket.connect(*address) => stream?,
            };
            if retirement.is_cancelled() {
                return Err(retired());
            }
            return Ok(RelayStream(stream.compat()));
        }
        self.protector.protect(socket.as_fd())?;
        Ok(RelayStream(socket.connect(*address).await?.compat()))
    }

    async fn listen(&self, _: &SocketAddr, _: &Self::ListenOptions) -> io::Result<Self::Listener> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Denied;

    impl RelaySocketProtector for Denied {
        fn protect(&self, _: BorrowedFd<'_>) -> io::Result<()> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }

    #[tokio::test]
    async fn failed_protection_prevents_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = ProtectedTcp {
            protector: Arc::new(Denied),
            #[cfg(feature = "protected-service")]
            retirement: None,
        };
        let result = provider.connect(&listener.local_addr().unwrap(), &()).await;
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), listener.accept())
                .await
                .is_err()
        );
    }
    #[cfg(feature = "protected-service")]
    #[tokio::test]
    async fn role_relay_protects_unconnected_fd_and_rejects_rebinding_during_protection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_util::sync::CancellationToken;

        struct GatingProtection {
            count: AtomicUsize,
            retire: Option<CancellationToken>,
        }

        impl RelaySocketProtector for GatingProtection {
            fn protect(&self, socket: BorrowedFd<'_>) -> io::Result<()> {
                let dup = std::net::TcpStream::from(socket.try_clone_to_owned()?);
                assert!(
                    dup.peer_addr().is_err(),
                    "relay FD must not be connected at protection"
                );
                self.count.fetch_add(1, Ordering::Relaxed);
                if let Some(retire) = &self.retire {
                    retire.cancel();
                }
                Ok(())
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let role = CancellationToken::new();
        let old_protection = Arc::new(GatingProtection {
            count: AtomicUsize::new(0),
            retire: Some(role.clone()),
        });
        let old = ProtectedTcp {
            protector: old_protection.clone(),
            retirement: Some(role),
        };
        assert!(matches!(
            old.connect(&addr, &()).await,
            Err(error) if error.kind() == io::ErrorKind::NotConnected
        ));
        assert_eq!(old_protection.count.load(Ordering::Relaxed), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), listener.accept())
                .await
                .is_err()
        );

        let current_protection = Arc::new(GatingProtection {
            count: AtomicUsize::new(0),
            retire: None,
        });
        let current = ProtectedTcp {
            protector: current_protection.clone(),
            retirement: Some(CancellationToken::new()),
        };
        let _stream = current.connect(&addr, &()).await.unwrap();
        assert_eq!(current_protection.count.load(Ordering::Relaxed), 1);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .is_ok()
        );
    }

    #[cfg(feature = "protected-service")]
    #[tokio::test]
    async fn retiring_role_relay_leaves_the_chat_relay_provider_usable() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_util::sync::CancellationToken;

        #[derive(Default)]
        struct Physical(AtomicUsize);

        impl RelaySocketProtector for Physical {
            fn protect(&self, socket: BorrowedFd<'_>) -> io::Result<()> {
                let dup = std::net::TcpStream::from(socket.try_clone_to_owned()?);
                assert!(dup.peer_addr().is_err());
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let physical = Arc::new(Physical::default());
        let lifetime = CancellationToken::new();
        let role = ProtectedTcp {
            protector: physical.clone(),
            retirement: Some(lifetime.clone()),
        };
        let chat = ProtectedTcp {
            protector: physical.clone(),
            retirement: None,
        };

        lifetime.cancel();
        assert!(matches!(
            role.connect(&address, &()).await,
            Err(error) if error.kind() == io::ErrorKind::NotConnected
        ));
        assert_eq!(physical.0.load(Ordering::Relaxed), 0);
        let _chat = chat.connect(&address, &()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .unwrap()
                .is_ok()
        );
        assert_eq!(physical.0.load(Ordering::Relaxed), 1);
    }
}

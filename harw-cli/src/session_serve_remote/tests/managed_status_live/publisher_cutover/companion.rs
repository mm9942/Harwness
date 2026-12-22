//! Child entry point, reachable only through the private parent socket.
//! No Owner signer, observer signer, phone signer or credential loader runs
//! here. All three of those authorities are independent of this Hub.
use super::channel::{self, Reply, Request, Stats};
use super::*;
use harw_onion::{OnionClient, OnionClientConfig, OnionLocator};
use std::os::unix::fs::PermissionsExt as _;
use tokio::net::UnixStream;

struct Grant {
    inner: ExactGrant,
    live: Arc<AtomicBool>,
    denied: Arc<AtomicUsize>,
}

impl HubSessionGrants for Grant {
    fn resolve<'a>(
        &'a self,
        _: &'a AuthenticatedPeer,
        _: &'a str,
        _: AttachKind,
    ) -> GrantFuture<'a> {
        Box::pin(async { None })
    }

    fn resolve_direct_observe<'a>(
        &'a self,
        peer: &'a AuthenticatedPeer,
        key: Digest,
        session: &'a str,
    ) -> GrantFuture<'a> {
        Box::pin(async move {
            let grant = self
                .inner
                .resolve_direct_observe(peer, key, session)
                .await?;
            if self.live.load(Ordering::Acquire) {
                Some(grant)
            } else {
                self.denied.fetch_add(1, Ordering::Release);
                None
            }
        })
    }
}

struct Exchange {
    inner: ObservedExchange,
    withdraw: AtomicBool,
    live: Arc<AtomicBool>,
}

impl OwnerPlacementProofExchange for Exchange {
    fn prepare_reporter(&self, link: Arc<ConfiguredOwnerDirectLink>, listening: Arc<AtomicBool>) {
        self.inner.prepare_reporter(link, listening);
    }

    fn open<'a>(&'a self, plan: &'a DirectOwnerStatusPlan) -> ProofOpen<'a> {
        Box::pin(async move {
            let link = self.inner.open(plan).await?;
            // The Hub has reserved the read and opened the separately
            // authenticated proof channel. Withdrawal must still win.
            if self.withdraw.swap(false, Ordering::AcqRel) {
                self.live.store(false, Ordering::Release);
            }
            Ok(link)
        })
    }
}

#[test]
#[ignore = "private child of live_managed_hub_process_replacement_at_signed_client_cutover"]
fn hub_child() -> TestResult {
    let parent: u32 = std::env::var(channel::PARENT)?.parse()?;
    let root = std::env::current_dir()?;
    let directory = std::fs::File::from(harw_fsutil::open_dir_nofollow(&root)?);
    harw_fsutil::ensure_owned_directory(&directory)?;
    if root != root.canonicalize()?
        || !root
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|s| s.starts_with("harw-owner-hub-fixture-"))
        || directory.metadata()?.permissions().mode() & 0o777 != 0o700
        || std::env::var_os("CREDENTIALS_DIRECTORY").is_some()
        || std::env::var_os("HARW_HOME").is_some()
    {
        return Err("supervised Hub requires its disposable profile".into());
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async {
            let mut socket = UnixStream::connect(root.join(channel::SOCKET)).await?;
            channel::same_user_process(&socket, parent)?;
            let launch: Launch = tokio::time::timeout(RPC, channel::read(&mut socket)).await??;
            Box::pin(serve(&root, launch, socket)).await
        })
}

async fn serve(root: &Path, launch: Launch, mut socket: UnixStream) -> TestResult {
    let hub = wrapped_node("managed-fixture-hub", 3)?;
    let owner = launch.owner.node_id.to_string();
    let locator: OnionLocator = launch.observer.hub_onion.parse()?;
    let proof_root = root.join("fixture-proof-tor");
    let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        proof_root.join("state"),
        proof_root.join("cache"),
    ))?);
    let pin = DestinationProcessKeyPin::new(
        &owner,
        "fixture-owner",
        NonZeroU64::MIN,
        &launch.process.public_key,
        &launch.owner.public_key,
    )?;
    let config = serde_json::json!({
        "scope": &launch.observer,
        "client_scope": &launch.scope,
        "client_genesis_onion": &launch.genesis,
        "client_authority_public_key_hex": data_encoding::HEXLOWER.encode(&launch.client_key),
        "client_recipient_public_key_hex": hex_key(&launch.phone),
        "observer_public_key_hex": data_encoding::HEXLOWER.encode(&launch.observer_key),
        "client_history_file": root.join("signed-client-history.json"),
        "signed_checkpoint_file": root.join("observer-checkpoint.json"),
        "runtime_directory": root.join("observer-runtime"),
        "retention_directory": root.join("observer-retention"),
        "provision_once": launch.selection == Selection::Commission,
    });
    let selected = crate::owner_hub::managed_status_fixture::FixtureSelection {
        root,
        config,
        hub_locator: &locator,
        hub: &hub.local,
        tor: &client,
        node: launch.owner.clone(),
        process_pin: &pin,
    }
    .select()
    .await;
    if launch.selection == Selection::ExpectRollback {
        let refusal = selected.err().ok_or("Hub opened a rolled-back floor")?;
        if refusal != "Owner Hub: managed observer enrollment or retained route does not match" {
            return Err("Hub rollback check failed outside floor selection".into());
        }
        return channel::write(&mut socket, &Reply::Fenced).await;
    }
    let (link, source) = selected?;
    let current = source.current()?;
    channel::write(&mut socket, &Reply::Selected(current.checkpoint_id)).await?;
    if launch.selection == Selection::Commission {
        return Ok(());
    }

    let floor = Arc::new(ObservedFloor {
        source,
        current_reads: AtomicUsize::new(0),
        forbidden_reads: AtomicUsize::new(0),
    });
    let checks = Arc::new(AtomicUsize::new(0));
    let denied = Arc::new(AtomicUsize::new(0));
    let live = Arc::new(AtomicBool::new(true));
    let grants = Grant {
        inner: ExactGrant {
            fingerprint: node_key_fingerprint(&launch.phone.public_key)
                .ok_or("fixture phone pin")?,
            checks: Arc::clone(&checks),
            grant: CallerGrant {
                tenant: launch.scope.tenant.clone(),
                device_id: "dev-test-1".into(),
                authenticated_node: launch.phone.node_id.to_string(),
                policy_revision: 1,
                session_id: launch.session.to_string(),
                may_observe: true,
                may_control: false,
            },
        },
        live: Arc::clone(&live),
        denied: Arc::clone(&denied),
    };
    let allowed_owner = owner.clone();
    let routes = HubOwnerRoutes::new(
        OwnerDirectory::open(&root.join("fixture-owners"))?,
        move |peer: &str| (peer == allowed_owner).then_some(NonZeroU64::MIN),
    );
    let monitored: Arc<dyn ManagedStatusSource> = floor.clone();
    let ingress = Arc::new(
        HubTransportIngress::new(routes, grants)
            .with_owner_process_trust(OwnerProcessTrustSet::new(vec![pin])?)
            .with_owner_direct_links(OwnerDirectLinks::new(vec![link])?)
            .with_managed_status_sources(BTreeMap::from([(owner.clone(), monitored)])),
    );
    let mut peers = pinned(&launch.phone)?;
    peers.pin_identity(&launch.owner)?;
    let transport = NodeTransportServer::new(
        hub.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(peers)),
        ServerOptions::default(),
    )?;
    let exchange = Arc::new(Exchange {
        live,
        withdraw: AtomicBool::new(false),
        inner: ObservedExchange {
            pinned: PinnedOwnerPlacementProofExchange::new_onion(hub.local, client),
            attempts: AtomicUsize::new(0),
            opened: AtomicUsize::new(0),
            errors: AtomicUsize::new(0),
        },
    });
    let proof = Arc::clone(&exchange);
    let config = OnionServerConfig::new(
        root.join("fixture-hub-tor/state"),
        root.join("fixture-hub-tor/cache"),
    );
    let (stop, closed) = tokio::sync::oneshot::channel::<()>();
    let mut listener = tokio::spawn(async move {
        serve_owner_placement_onion(transport, config, &locator, ingress, exchange, async {
            let _ = closed.await;
        })
        .await
    });
    loop {
        let request = tokio::select! {
            result = &mut listener => {
                result??;
                return Err("supervised Hub stopped before shutdown".into());
            }
            command = channel::read::<Request>(&mut socket) => command?,
        };
        let response = match request {
            Request::Stop => break,
            Request::Stats => Reply::Stats(Stats {
                checks: checks.load(Ordering::Acquire),
                denied: denied.load(Ordering::Acquire),
                current: floor.current_reads.load(Ordering::Acquire),
                forbidden: floor.forbidden_reads.load(Ordering::Acquire),
                opened: proof.inner.opened.load(Ordering::Acquire),
                attempts: proof.inner.attempts.load(Ordering::Acquire),
            }),
            Request::WaitPrepared(millis) => {
                let budget = Duration::from_millis(millis).min(BUILD);
                let until = std::time::Instant::now() + budget;
                let result = proof.inner.pinned.wait_prepared(&owner, until).await;
                match result {
                    Ok(()) => Reply::Prepared(true),
                    Err(HubIngressError::Expired | HubIngressError::Unavailable) => {
                        Reply::Prepared(false)
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Request::WithdrawOnProof => {
                if proof.withdraw.swap(true, Ordering::AcqRel)
                    || !proof.live.load(Ordering::Acquire)
                {
                    return Err("withdrawal armed twice".into());
                }
                Reply::Armed
            }
        };
        channel::write(&mut socket, &response).await?;
    }
    stop.send(())
        .map_err(|_| "Hub stopped before the supervisor")?;
    listener.await??;
    channel::write(&mut socket, &Reply::Stopped).await
}

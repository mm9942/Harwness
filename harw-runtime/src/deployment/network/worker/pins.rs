//! Own signed address pins of a worker, so that the next launch finds an
//! owner whose Onion address was changed meanwhile.
//!
//! During a job the worker only looks up signed records and stores them. It
//! never probes a candidate, stages, acknowledges or changes its target then,
//! because the address change of the owner ends every open attempt stream.
//! The address is chosen once per launch, from this journal and the
//! deployment only.
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    open_dir_nofollow, same_file_at, write_atomic_at_with_outcome,
};
use harw_node_transport::{LocalNode, NodeIdentity};
use harw_onion::{
    OnionClient, OnionLocator,
    rotation::{LocatorGeneration, LocatorVersion},
};
use harw_protocol::{
    internal_probe::runtime::{ResultBody, Route, WorkerOperation},
    onion_rollover::{
        DecisionKind, Digest, HandoverProgress, HandoverState, MAX_RETAINED_DECISIONS, RouteScope,
        RouteVersion, SignedDecision, SignedOffer, VERSION,
    },
};
use harw_session_remote::{
    ConnectCancellation, ConnectionProfile,
    internal_probe::{AttemptChannel, InternalProbeDialer, InternalRecipient},
    rollover::{
        CheckpointOwner, LocatorAuthority, PinCheckpoint, PinMount, RecoveryBundle,
        RolloverEnrollment, RolloverError,
    },
};
use harw_types::{ContentDigest, cancel::CancelToken};
use serde::{Deserialize, Serialize};

use super::super::directory;
use super::{
    BOOT, DIAL, Lease, Owner,
    identity::{Credentials, Destination, Rollover, Settings},
    messages::{RETRY, usable},
};

/// Pause while the owner has no newer record.
const AGAIN: Duration = Duration::from_secs(60);
/// One rollover visit, also the limit of the visit itself.
const VISIT: Duration = Duration::from_secs(120);
/// Repeated lookup of an acknowledgment that an earlier process left open.
const CONFIRM: Duration = Duration::from_secs(20);
const VISIT_PAUSE: Duration = Duration::from_secs(2);
const RECORD: &str = "internal-checkpoint-v1.json";
const LOCK: &str = "internal-checkpoint.lock";
const RECORD_LIMIT: u64 = 2048;

type Row = (SignedOffer, SignedDecision);

/// The canonical spelling only, as everywhere in the signed chain.
pub(super) fn version(route: &RouteVersion) -> Option<LocatorVersion> {
    let locator: OnionLocator = route.locator.parse().ok()?;
    if locator.to_string() != route.locator {
        return None;
    }
    Some(LocatorVersion::new(
        LocatorGeneration::new(route.generation).ok()?,
        locator,
    ))
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        for nibble in [byte >> 4, byte & 15] {
            text.extend(char::from_digit(u32::from(nibble), 16));
        }
    }
    text
}

fn content(digest: Digest) -> Option<ContentDigest> {
    blake3::Hash::from_bytes(digest).to_string().parse().ok()
}

/// The newer of the verified journal and the deployment. The same generation
/// with another address is a contradiction and refuses the launch.
fn choose(
    active: &LocatorVersion,
    deployed: &LocatorVersion,
    own_inlet: Option<&OnionLocator>,
) -> Option<LocatorVersion> {
    let chosen = if active.generation() < deployed.generation() {
        deployed
    } else if active.generation() > deployed.generation() || active == deployed {
        active
    } else {
        return None;
    };
    (own_inlet != Some(chosen.locator())).then(|| chosen.clone())
}

/// Time for the visits of one `settle` call. Once a signed Commit waits for
/// its proof, the job depends on the new address and may use all of it. Every
/// other visit before the job is optional: a candidate that was aborted
/// meanwhile never answers, and only a running job can look up that Abort.
fn allowance(budget: Duration, before_job: bool, recovering: bool) -> Duration {
    if before_job && !recovering {
        budget.min(BOOT) / 4
    } else {
        budget.min(VISIT)
    }
}

/// Journal and checkpoint are private, independent of each other and of
/// every directory the runtime writes. A copy of one never replaces both.
fn separate(rollover: &Rollover, config: &Settings) -> Option<()> {
    let own = [
        rollover.journal_directory.parent()?,
        rollover.checkpoint_directory.as_path(),
    ];
    let mut roots = vec![config.directory.as_path()];
    roots.extend(config.peer.as_ref().map(|peer| peer.directory.as_path()));
    apart(own, &roots).then_some(())?;
    let mut all: Vec<PathBuf> = own.iter().map(|path| path.to_path_buf()).collect();
    for root in roots {
        all.extend([root.to_owned(), root.join("state"), root.join("cache")]);
    }
    all.push(config.directory.join("session"));
    if rollover.journal_directory.try_exists().ok()? {
        all.push(rollover.journal_directory.clone());
    }
    let mut ids = HashSet::new();
    for path in &all {
        if !ids.insert(directory(path)?) {
            return None;
        }
    }
    Some(())
}

fn apart(own: [&Path; 2], roots: &[&Path]) -> bool {
    let nested = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    !nested(own[0], own[1])
        && roots
            .iter()
            .all(|root| own.iter().all(|path| !nested(path, root)))
}

fn enrollment(
    rollover: &Rollover,
    genesis: &LocatorVersion,
    owner_transport: &[u8],
    authority: Vec<u8>,
    recipient: &NodeIdentity,
) -> Option<RolloverEnrollment> {
    let scope = &rollover.scope;
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version": 1,
            "label": "Internal rollover",
            "server_node_id": scope.node,
            "server_public_key_hex": hex(owner_transport),
            "onion": genesis.locator().to_string(),
        })
        .to_string(),
    )
    .ok()?;
    if profile.onion() != Some(genesis.locator()) {
        return None;
    }
    let authority = LocatorAuthority::from_trusted_key(
        scope.authority_id.clone(),
        scope.authority_version,
        authority,
    )
    .ok()?;
    RolloverEnrollment::from_trusted_profile_at_floor(
        scope.clone(),
        &profile,
        recipient,
        authority,
        genesis.generation(),
        rollover.high_water(genesis.generation())?,
        genesis.generation(),
    )
    .ok()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FloorRecord {
    version: u16,
    scope: Digest,
    floor: PinCheckpoint,
}

/// Rollback floor of the journal, kept in its own directory with an
/// exclusive writer. An unreadable floor is never treated as a missing one.
struct Floor {
    path: PathBuf,
    identity: (u64, u64),
    dir: File,
    writer: File,
    scope: Digest,
    cas: Mutex<()>,
}

impl Floor {
    fn open(path: &Path, scope: &RouteScope, provision: bool) -> Result<Self, RolloverError> {
        let failed = |_| RolloverError::Checkpoint;
        let identity = directory(path).ok_or(RolloverError::Checkpoint)?;
        let dir = File::from(open_dir_nofollow(path).map_err(failed)?);
        let writer = match open_beneath(dir.as_fd(), Path::new(LOCK), OpenMode::read_write()) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound && provision => open_beneath(
                dir.as_fd(),
                Path::new(LOCK),
                OpenMode {
                    read: true,
                    ..OpenMode::write_create_new(0o600)
                },
            )
            .map_err(failed)?,
            Err(_) => return Err(RolloverError::Checkpoint),
        };
        ensure_private_regular(&writer).map_err(failed)?;
        writer.try_lock().map_err(|_| RolloverError::Conflict)?;
        writer.sync_all().map_err(failed)?;
        dir.sync_all().map_err(failed)?;
        let floor = Self {
            path: path.to_owned(),
            identity,
            dir,
            writer,
            scope: scope.commitment()?,
            cas: Mutex::new(()),
        };
        floor.authorize(scope)?;
        Ok(floor)
    }

    fn authorize(&self, scope: &RouteScope) -> Result<(), RolloverError> {
        let failed = |_| RolloverError::Checkpoint;
        let opened = self.dir.metadata().map_err(failed)?;
        if scope.commitment()? != self.scope
            || directory(&self.path) != Some(self.identity)
            || (opened.dev(), opened.ino()) != self.identity
            || !same_file_at(self.dir.as_fd(), Path::new(LOCK), &self.writer).map_err(failed)?
        {
            return Err(RolloverError::Checkpoint);
        }
        Ok(())
    }
}

impl CheckpointOwner for Floor {
    fn current(&self, scope: &RouteScope) -> Result<Option<PinCheckpoint>, RolloverError> {
        let failed = |_| RolloverError::Checkpoint;
        self.authorize(scope)?;
        let file = match open_beneath(self.dir.as_fd(), Path::new(RECORD), OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(RolloverError::Checkpoint),
        };
        ensure_private_regular(&file).map_err(failed)?;
        let mut bytes = Vec::new();
        (&file)
            .take(RECORD_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(failed)?;
        if bytes.len() as u64 > RECORD_LIMIT {
            return Err(RolloverError::Checkpoint);
        }
        let record: FloorRecord =
            serde_json::from_slice(&bytes).map_err(|_| RolloverError::Checkpoint)?;
        if record.version != VERSION
            || record.scope != self.scope
            || !same_file_at(self.dir.as_fd(), Path::new(RECORD), &file).map_err(failed)?
        {
            return Err(RolloverError::Checkpoint);
        }
        // A rename whose sync result was lost must be durable before use.
        file.sync_all().map_err(failed)?;
        self.dir.sync_all().map_err(failed)?;
        Ok(Some(record.floor))
    }

    fn compare_and_set(
        &self,
        scope: &RouteScope,
        expected: Option<PinCheckpoint>,
        next: PinCheckpoint,
    ) -> Result<(), RolloverError> {
        let _guard = self.cas.lock().map_err(|_| RolloverError::Checkpoint)?;
        if self.current(scope)? != expected {
            return Err(RolloverError::Checkpoint);
        }
        let bytes = serde_json::to_vec(&FloorRecord {
            version: VERSION,
            scope: self.scope,
            floor: next,
        })
        .map_err(|_| RolloverError::Checkpoint)?;
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(RECORD),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => self.authorize(scope),
            _ => Err(RolloverError::Checkpoint),
        }
    }
}

/// The mounted journal of this worker's recipient role.
pub(super) struct Pins {
    recipient: InternalRecipient,
    deployed: LocatorVersion,
    genesis: LocatorGeneration,
}

impl Pins {
    /// `Some(None)` without a configured role. A configured but unusable
    /// journal refuses the launch and never falls back to the deployed address.
    pub(super) fn open(
        config: &Settings,
        keys: &Credentials,
        local: &LocalNode,
    ) -> Option<Option<Self>> {
        let Some(rollover) = &config.rollover else {
            return Some(None);
        };
        separate(rollover, config)?;
        Self::mount(
            rollover,
            &config.outbound,
            &keys.owner_transport,
            keys.locator_authority.clone()?,
            &local.identity,
        )
        .map(Some)
    }

    fn mount(
        rollover: &Rollover,
        outbound: &Destination,
        owner_transport: &[u8],
        authority: Vec<u8>,
        recipient: &NodeIdentity,
    ) -> Option<Self> {
        let (_, deployed) = outbound.version()?;
        let genesis = rollover.genesis(outbound)?;
        let enrollment = enrollment(rollover, &genesis, owner_transport, authority, recipient)?;
        let floor = Floor::open(
            &rollover.checkpoint_directory,
            &rollover.scope,
            rollover.provision,
        )
        .ok()?;
        let mode = match floor.current(&rollover.scope).ok()? {
            Some(_) => PinMount::ReconcileExisting,
            None if rollover.provision => PinMount::ProvisionIfAbsent,
            None => return None,
        };
        let recipient = InternalRecipient::mount(
            &rollover.journal_directory,
            enrollment,
            Arc::new(floor),
            mode,
        )
        .ok()?;
        Some(Self {
            recipient,
            deployed,
            genesis: genesis.generation(),
        })
    }

    /// The one owner address of this launch.
    pub(super) fn destination(&self, config: &Settings) -> Option<LocatorVersion> {
        let inlet = match &config.peer {
            Some(peer) => Some(peer.publication.version()?.1),
            None => None,
        };
        let snapshot = self.recipient.current().ok()?;
        choose(
            snapshot.active(),
            &self.deployed,
            inlet.as_ref().map(LocatorVersion::locator),
        )
    }

    /// Stages, recovers and acknowledges signed changes. Only allowed before
    /// the first attempt stream (`before_job`) and after a successful handoff.
    /// `budget` is the whole time that is left, `allowance` takes its part. A
    /// failure leaves the durable state for the next visit.
    pub(super) async fn settle(
        &mut self,
        onion: &OnionClient,
        local: &LocalNode,
        budget: Duration,
        before_job: bool,
        current: impl Fn() -> bool,
    ) {
        let started = Instant::now();
        let dialer = InternalProbeDialer::Onion(onion);
        // An earlier process may have stopped before its acknowledgment.
        let mut lookup = before_job;
        let mut unconfirmed = false;
        let mut visited = false;
        loop {
            let Ok(snapshot) = self.recipient.current() else {
                return;
            };
            let recovering = snapshot.is_recovering();
            let open = snapshot.pending().is_some() || recovering;
            lookup &= snapshot.active().generation() > self.genesis;
            // An expired offer can no longer be staged. One visit still finds
            // its Commit, any other decision comes with a later lookup.
            let over = visited
                && !recovering
                && snapshot.pending().is_some_and(|signed| {
                    super::now_ms().is_none_or(|now| now >= signed.offer.expires_at_ms)
                });
            let left = allowance(budget, before_job, recovering).saturating_sub(started.elapsed());
            if !(open || lookup || unconfirmed) || over || left.is_zero() || !current() {
                return;
            }
            let limit = if open { VISIT } else { CONFIRM };
            let visit = self
                .recipient
                .synchronize(
                    &dialer,
                    local,
                    left.min(limit),
                    &ConnectCancellation::new(),
                )
                .await;
            if matches!(visit, Err(RolloverError::Expired)) {
                return;
            }
            visited = true;
            lookup = false;
            unconfirmed = visit.is_err() && (open || unconfirmed);
            tokio::time::sleep(VISIT_PAUSE).await;
        }
    }

    /// The lineage to continue from. `None` while a stored change still waits
    /// for its proof on the new address, which only `settle` may obtain.
    fn held(&self) -> Result<Option<ContentDigest>, RolloverError> {
        let snapshot = self.recipient.current()?;
        if snapshot.is_recovering() {
            return Ok(None);
        }
        content(snapshot.lineage())
            .map(Some)
            .ok_or(RolloverError::Invalid)
    }

    /// Stores the whole decided chain as one plan, then an open offer. The
    /// journal verifies every signature with the pinned authority. A chain
    /// that ends before the deployed address writes nothing.
    fn accept(&mut self, rows: &[Row], open: Option<SignedOffer>) -> Result<(), RolloverError> {
        let snapshot = self.recipient.current()?;
        let commit = rows
            .iter()
            .rev()
            .find(|(_, signed)| matches!(signed.decision.kind, DecisionKind::Commit { .. }));
        let newest = match commit {
            Some((signed, _)) => {
                version(&signed.offer.candidate).ok_or(RolloverError::Invalid)?
            }
            None => snapshot.active().clone(),
        };
        if newest.generation() < self.deployed.generation()
            || newest.generation() == self.deployed.generation() && newest != self.deployed
        {
            return Ok(());
        }
        if !rows.is_empty() {
            let plan = RecoveryBundle::from_json(&RecoveryBundle::to_json(rows)?)?;
            self.recipient.recover(&plan)?;
        }
        let Some(offer) = open else {
            return Ok(());
        };
        let known = snapshot
            .pending()
            .is_some_and(|pending| pending.offer == offer.offer);
        if commit.is_none() && !known {
            self.recipient.ingest(&HandoverState {
                offer,
                decision: None,
                progress: HandoverProgress {
                    required: 1,
                    staged: 0,
                    committed: 0,
                },
            })?;
        }
        Ok(())
    }
}

/// Looks up signed address records until `stop` and stores them for the next
/// launch. It never touches the lease, the turn or the present target.
pub(super) async fn follow(
    owner: Arc<Owner>,
    lease: Arc<Lease>,
    nonce: ContentDigest,
    pins: Arc<tokio::sync::Mutex<Pins>>,
    stop: CancelToken,
) {
    let refused = || tracing::warn!("worker address lookup ended, its records were not accepted");
    loop {
        let after = match pins.lock().await.held() {
            Ok(Some(after)) => after,
            Ok(None) => return,
            Err(_) => return refused(),
        };
        let pause = match owner.address_chain(&lease, nonce, after, &stop).await {
            Some((rows, open)) => {
                if lease.current_time().is_none() {
                    return;
                }
                match pins.lock().await.accept(&rows, open) {
                    Ok(()) | Err(RolloverError::Expired) => AGAIN,
                    Err(_) => return refused(),
                }
            }
            // Nothing is known about a lost lookup, so ask again.
            None => RETRY,
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            () = tokio::time::sleep(pause) => {}
        }
    }
}

impl Owner {
    /// Every decided step after `after`, in order, and the open offer behind
    /// them. `None` if any lookup was lost, because a partial chain could end
    /// at an address that no longer exists.
    async fn address_chain(
        &self,
        lease: &Lease,
        nonce: ContentDigest,
        mut after: ContentDigest,
        stop: &CancelToken,
    ) -> Option<(Vec<Row>, Option<SignedOffer>)> {
        // The pause between two chains is longer than a stream may idle.
        let mut stream = None;
        let mut rows = Vec::new();
        while rows.len() < MAX_RETAINED_DECISIONS {
            match self
                .address_step(&mut stream, lease, nonce, after, stop)
                .await?
            {
                ResultBody::Address {
                    offer,
                    decision: Some(decision),
                } => {
                    after = content(decision.decision.commitment().ok()?)?;
                    rows.push((*offer, *decision));
                }
                ResultBody::Address {
                    offer,
                    decision: None,
                } => return Some((rows, Some(*offer))),
                ResultBody::Unknown => return Some((rows, None)),
                _ => return None,
            }
        }
        Some((rows, None))
    }

    /// One lookup. The stream is kept only after a complete exchange.
    async fn address_step(
        &self,
        stream: &mut Option<AttemptChannel>,
        lease: &Lease,
        nonce: ContentDigest,
        after: ContentDigest,
        stop: &CancelToken,
    ) -> Option<ResultBody> {
        // Without the grant this ends before any dial.
        let request = self
            .settings
            .policy
            .worker_request(self.scope, WorkerOperation::Address { nonce, after })?;
        let mut channel = match stream.take().filter(usable) {
            Some(channel) => channel,
            None => tokio::select! {
                biased;
                () = stop.cancelled() => return None,
                channel = self.connect(Route::Artifacts, lease, DIAL) => channel?,
            },
        };
        let body = self.quiet(&mut channel, lease, request, stop).await?;
        *stream = Some(channel);
        Some(body)
    }
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU64, os::unix::fs::DirBuilderExt as _};

    use aws_lc_rs::signature::{KeyPair as _, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_protocol::onion_rollover::{
        ML_DSA_87_SIGNATURE_BYTES, RolloverPlane, RouteDecision, RouteOffer,
    };
    use harw_types::NodeId;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const A: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const B: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const C: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:65535";
    const OWNER_KEY: [u8; 1952] = [1; 1952];
    const WORKER_KEY: [u8; 1952] = [2; 1952];

    fn route(generation: u64, locator: &str) -> RouteVersion {
        RouteVersion {
            generation,
            locator: locator.into(),
        }
    }

    fn at(generation: u64, locator: &str) -> TestResult<LocatorVersion> {
        Ok(version(&route(generation, locator)).ok_or("locator version")?)
    }

    fn private(path: &Path) -> TestResult {
        Ok(std::fs::DirBuilder::new().mode(0o700).create(path)?)
    }

    struct Fixture {
        root: tempfile::TempDir,
        signer: PqdsaKeyPair,
        rollover: Rollover,
        outbound: Destination,
    }

    impl Fixture {
        /// A fresh worker enrolled at A and deployed with this address.
        fn new(generation: u64, locator: &str) -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            private(&root.path().join("pins"))?;
            private(&root.path().join("floor"))?;
            let signer = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
            let rollover = Rollover {
                scope: RouteScope {
                    deployment: "deployment".into(),
                    service: "agents".into(),
                    plane: RolloverPlane::Internal,
                    node: "owner".into(),
                    transport_fingerprint: *ContentDigest::of(&OWNER_KEY).as_bytes(),
                    tenant: "tenant".into(),
                    recipient_node: "worker".into(),
                    recipient_fingerprint: *ContentDigest::of(&WORKER_KEY).as_bytes(),
                    enrollment_revision: 1,
                    policy_revision: 1,
                    authority_id: "locator-authority".into(),
                    authority_version: 1,
                },
                genesis: Some(route(1, A)),
                genesis_high_water: None,
                authority_key: ContentDigest::of(signer.public_key().as_ref()),
                journal_directory: root.path().join("pins/journal"),
                checkpoint_directory: root.path().join("floor"),
                provision: true,
            };
            Ok(Self {
                root,
                signer,
                rollover,
                outbound: Destination {
                    service: "agents".into(),
                    locator: locator.into(),
                    generation: NonZeroU64::new(generation).ok_or("generation")?,
                },
            })
        }

        fn mount(&self) -> TestResult<Option<Pins>> {
            let recipient = NodeIdentity {
                node_id: NodeId::try_from_str("worker")?,
                public_key: WORKER_KEY.to_vec(),
                key_ref: "test-worker".into(),
            };
            Ok(Pins::mount(
                &self.rollover,
                &self.outbound,
                &OWNER_KEY,
                self.signer.public_key().as_ref().to_vec(),
                &recipient,
            ))
        }

        fn sign(&self, data: &[u8]) -> TestResult<Vec<u8>> {
            let mut buffer = vec![0; ML_DSA_87_SIGNATURE_BYTES];
            let length = self.signer.sign(data, &mut buffer)?;
            buffer.truncate(length);
            Ok(buffer)
        }
    }

    /// The controller side of one recipient chain.
    struct Chain<'a> {
        fixture: &'a Fixture,
        scope: RouteScope,
        active: RouteVersion,
        record: Digest,
        lineage: Digest,
        high_water: u64,
        now: u64,
    }

    impl<'a> Chain<'a> {
        fn new(fixture: &'a Fixture, pins: &Pins) -> TestResult<Self> {
            let snapshot = pins.recipient.current()?;
            Ok(Self {
                fixture,
                scope: fixture.rollover.scope.clone(),
                active: route(1, A),
                record: snapshot.active_record(),
                lineage: snapshot.lineage(),
                high_water: 1,
                now: super::super::now_ms().ok_or("clock")?,
            })
        }

        fn offer(&mut self, locator: &str) -> TestResult<SignedOffer> {
            let generation = self.high_water + 1;
            let offer = RouteOffer {
                version: VERSION,
                scope: self.scope.clone(),
                prior: self.active.clone(),
                prior_record: self.record,
                prior_lineage: self.lineage,
                prior_high_water: self.high_water,
                candidate: route(generation, locator),
                rotation_id: [u8::try_from(generation)?; 16],
                probe_nonce: [4; 32],
                not_before_ms: self.now - 1_000,
                expires_at_ms: self.now + 3_600_000,
            };
            self.high_water = generation;
            let signature = self.fixture.sign(&offer.transcript()?)?;
            Ok(SignedOffer { offer, signature })
        }

        fn decide(&mut self, locator: &str, commit: bool) -> TestResult<Row> {
            let offer = self.offer(locator)?;
            let decision = RouteDecision {
                version: VERSION,
                offer_digest: offer.offer.commitment()?,
                rotation_id: offer.offer.rotation_id,
                candidate_generation: offer.offer.candidate.generation,
                decided_at_ms: self.now - 500,
                decision_epoch: offer.offer.candidate.generation,
                kind: if commit {
                    DecisionKind::Commit {
                        drain_until_ms: self.now,
                    }
                } else {
                    DecisionKind::Abort
                },
            };
            self.lineage = decision.commitment()?;
            if commit {
                self.record = self.lineage;
                self.active = offer.offer.candidate.clone();
            }
            let signature = self.fixture.sign(&decision.transcript()?)?;
            Ok((
                offer,
                SignedDecision {
                    decision,
                    signature,
                },
            ))
        }
    }

    #[test]
    fn the_launch_address_is_the_newer_of_journal_and_deployment() -> TestResult {
        let (a, b) = (at(2, A)?, at(3, B)?);
        assert_eq!(choose(&a, &b, None), Some(b.clone()));
        assert_eq!(choose(&b, &a, None), Some(b.clone()));
        assert_eq!(choose(&a, &a, None), Some(a.clone()));
        assert_eq!(choose(&at(3, A)?, &b, None), None);
        // The inlet of this worker is never its owner's address.
        assert_eq!(choose(&b, &a, Some(b.locator())), None);
        assert_eq!(choose(&b, &a, Some(at(1, C)?.locator())), Some(b));
        Ok(())
    }

    #[test]
    fn an_undecided_change_leaves_most_of_the_time_to_the_job() {
        let [short, long] = [60, 3_600].map(Duration::from_secs);
        assert_eq!(allowance(short, true, false), short / 4);
        assert_eq!(allowance(long, true, false), BOOT / 4);
        // Without the proof of a stored Commit the job has no owner address.
        assert_eq!(allowance(short, true, true), short);
        assert_eq!(allowance(long, true, true), VISIT);
        assert_eq!(allowance(VISIT, false, false), VISIT);
    }

    #[test]
    fn pin_directories_never_nest_with_each_other_or_the_runtime() {
        let [pins, floor, worker] = ["/p/pins", "/p/floor", "/p/worker"].map(Path::new);
        assert!(apart([pins, floor], &[worker]));
        assert!(!apart([pins, pins], &[worker]));
        assert!(!apart([pins, Path::new("/p/pins/floor")], &[worker]));
        assert!(!apart([Path::new("/p/worker/pins"), floor], &[worker]));
        assert!(!apart([pins, Path::new("/p")], &[worker]));
    }

    #[test]
    fn only_a_fresh_worker_provisions_and_a_lost_half_is_refused() -> TestResult {
        let mut fixture = Fixture::new(1, A)?;
        fixture.rollover.provision = false;
        assert!(fixture.mount()?.is_none());
        assert!(!fixture.rollover.journal_directory.exists());
        fixture.rollover.provision = true;
        let pins = fixture.mount()?.ok_or("fresh mount")?;
        // A second launch on the same store is refused while this one runs.
        assert!(fixture.mount()?.is_none());
        drop(pins);
        fixture.rollover.provision = false;
        drop(fixture.mount()?.ok_or("existing mount")?);

        fixture.rollover.provision = true;
        let record = fixture.root.path().join("floor").join(RECORD);
        let kept = fixture.root.path().join("floor/kept");
        std::fs::rename(&record, &kept)?;
        assert!(fixture.mount()?.is_none());
        std::fs::rename(&kept, &record)?;
        drop(fixture.mount()?.ok_or("restored mount")?);
        std::fs::rename(
            &fixture.rollover.journal_directory,
            fixture.root.path().join("pins/kept"),
        )?;
        assert!(fixture.mount()?.is_none());
        assert!(!fixture.rollover.journal_directory.exists());
        Ok(())
    }

    #[test]
    fn the_floor_advances_only_by_an_exact_exchange() -> TestResult {
        let fixture = Fixture::new(1, A)?;
        let (path, scope) = (
            &fixture.rollover.checkpoint_directory,
            &fixture.rollover.scope,
        );
        assert!(Floor::open(path, scope, false).is_err());
        let floor = Floor::open(path, scope, true)?;
        assert!(Floor::open(path, scope, true).is_err());
        let [first, second] = [[1; 64], [2; 64]].map(PinCheckpoint::from_retained_bytes);
        assert!(floor.current(scope)?.is_none());
        assert!(floor.compare_and_set(scope, Some(first), second).is_err());
        floor.compare_and_set(scope, None, first)?;
        assert!(floor.compare_and_set(scope, None, second).is_err());
        assert!(floor.current(scope)? == Some(first));
        floor.compare_and_set(scope, Some(first), second)?;
        assert!(floor.current(scope)? == Some(second));

        let mut foreign = scope.clone();
        foreign.tenant = "other".into();
        assert!(floor.current(&foreign).is_err());
        drop(floor);
        assert!(
            Floor::open(path, &foreign, false)?
                .current(&foreign)
                .is_err()
        );
        // A damaged record is an error and never an absent floor.
        std::fs::write(path.join(RECORD), b"{}")?;
        assert!(Floor::open(path, scope, true)?.current(scope).is_err());
        Ok(())
    }

    #[test]
    fn a_chain_that_ends_before_the_deployed_address_writes_nothing() -> TestResult {
        let fixture = Fixture::new(3, C)?;
        let mut pins = fixture.mount()?.ok_or("mount")?;
        let before = pins.recipient.current()?.checkpoint();
        let mut chain = Chain::new(&fixture, &pins)?;
        let older = chain.decide(B, true)?;
        let open = chain.offer(C)?;
        pins.accept(std::slice::from_ref(&older), Some(open.clone()))?;
        pins.accept(&[], Some(open))?;
        pins.accept(&[], None)?;
        assert!(pins.recipient.current()?.checkpoint() == before);

        // The same generation at another address is a contradiction.
        let mut chain = Chain::new(&fixture, &pins)?;
        let aborted = chain.decide(B, false)?;
        let mut elsewhere = chain.decide(C, true)?;
        elsewhere.0.offer.candidate.locator = B.into();
        pins.accept(&[aborted, elsewhere], None)?;
        assert!(pins.recipient.current()?.checkpoint() == before);
        Ok(())
    }

    #[test]
    fn a_wrong_signature_or_foreign_scope_writes_nothing() -> TestResult {
        let fixture = Fixture::new(1, A)?;
        let mut pins = fixture.mount()?.ok_or("mount")?;
        let before = pins.recipient.current()?.checkpoint();
        let (offer, decision) = Chain::new(&fixture, &pins)?.decide(B, true)?;

        let mut forged = offer.clone();
        forged.signature[0] ^= 1;
        assert!(
            pins.accept(&[(forged.clone(), decision.clone())], None)
                .is_err()
        );
        assert!(pins.accept(&[], Some(forged)).is_err());
        let mut undecided = decision.clone();
        undecided.signature[0] ^= 1;
        assert!(pins.accept(&[(offer, undecided)], None).is_err());

        // Correctly signed by the same authority, but for another recipient.
        let mut chain = Chain::new(&fixture, &pins)?;
        chain.scope.recipient_node = "other-worker".into();
        let foreign = chain.decide(B, true)?;
        assert!(pins.accept(std::slice::from_ref(&foreign), None).is_err());
        assert!(pins.accept(&[], Some(foreign.0)).is_err());
        assert!(pins.recipient.current()?.checkpoint() == before);
        Ok(())
    }

    #[test]
    fn an_abort_is_replayed_before_the_open_offer() -> TestResult {
        let fixture = Fixture::new(1, A)?;
        let mut pins = fixture.mount()?.ok_or("mount")?;
        let mut chain = Chain::new(&fixture, &pins)?;
        let aborted = chain.decide(B, false)?;
        let open = chain.offer(C)?;
        let after = chain.lineage;
        pins.accept(&[aborted], Some(open.clone()))?;
        let snapshot = pins.recipient.current()?;
        assert_eq!(snapshot.active(), &at(1, A)?);
        assert!(snapshot.pending() == Some(&open) && !snapshot.is_recovering());
        assert_eq!(pins.held()?, content(after));
        // The open offer is returned again until it is decided.
        let stored = snapshot.checkpoint();
        pins.accept(&[], Some(open))?;
        assert!(pins.recipient.current()?.checkpoint() == stored);
        Ok(())
    }

    #[test]
    fn two_commits_are_one_plan_and_leave_the_address_until_the_live_proof() -> TestResult {
        let fixture = Fixture::new(1, A)?;
        let mut pins = fixture.mount()?.ok_or("mount")?;
        let mut chain = Chain::new(&fixture, &pins)?;
        let rows = [chain.decide(B, true)?, chain.decide(C, true)?];
        pins.accept(&rows, None)?;
        let snapshot = pins.recipient.current()?;
        assert!(snapshot.is_recovering());
        assert_eq!(snapshot.active(), &at(1, A)?);
        // No further lookup until a visit proved the new address.
        assert!(pins.held()?.is_none());
        drop(pins);
        let pins = fixture.mount()?.ok_or("remount")?;
        assert!(pins.recipient.current()?.is_recovering());
        Ok(())
    }
}

//! Descriptor-bound retention for the independently authenticated Hub observer.

use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
    sync::Mutex,
};

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use harw_cloud_gateway::owner_process_proof::hub_observer::VerifiedHubSuccessor;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, open_beneath, write_atomic_at_with_outcome,
};
use harw_onion::OnionLocator;
use harw_protocol::onion_rollover::hub_observer::{HubObserverCheckpoint, HubObserverScope};
use harw_protocol::onion_rollover::{Digest, ML_DSA_87_SIGNATURE_BYTES, digest};
use harw_session_remote::rollover::VerifiedHubClientHistory;
use serde::{Deserialize, Serialize};

use crate::onion_rollover::PrivateDirectory;

const AUTHORITY_KEY_BYTES: usize = 2592;
// JSON can use four bytes per signature byte, including its delimiter.
pub(super) const RECORD_LIMIT: u64 = 24 * 1024;
const LOCK: &str = "observer-floor.lock";
const RECORD: &str = "observer-floor-v1.json";
const GENESIS_CLOSED: &str = "observer-genesis-closed-v1.json";
const STORAGE: &str = "Hub observer retained floor is unavailable or invalid";
const STALE: &str = "Hub observer retained floor differs from the expected checkpoint";

type Result<T> = std::result::Result<T, &'static str>;

/// Wire bytes alone cannot authorize a route. The floor verifies the
/// independent observer authority and exact Client history before any move.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignedHubObserverCheckpoint {
    pub(crate) checkpoint: HubObserverCheckpoint,
    pub(crate) signature: Vec<u8>,
}

impl SignedHubObserverCheckpoint {
    /// Verify the selected destination before it can even be dialed. A
    /// valid observer signature alone cannot advance the independent floor.
    pub(super) fn verified_target(
        &self,
        scope: &HubObserverScope,
        key: &[u8],
        history: &VerifiedHubClientHistory,
    ) -> Result<Digest> {
        let authority = observer_authority(scope, key)?;
        let digest = verify_signed(scope, &authority, self)?;
        history
            .matches_latest(scope, &self.checkpoint)
            .map_err(|_| STALE)?;
        Ok(digest)
    }
}

enum LockMode {
    Create,
    Existing,
}

/// The retention root must be protected independently of the runtime's
/// journal and backups. Restoring both roots together is outside this store's
/// rollback guarantee. An ambiguous write fences this handle until restart
/// with an independently reconciled expected commitment.
pub(crate) struct HubObserverFloor {
    runtime: PrivateDirectory,
    retention: PrivateDirectory,
    writer: File,
    scope: HubObserverScope,
    authority: ParsedPublicKey,
    active: Mutex<Option<Digest>>,
}

impl HubObserverFloor {
    /// Open an already provisioned independent floor. A missing, different,
    /// or partially provisioned record cannot be recreated through startup.
    pub(crate) fn open_existing(
        runtime: &Path,
        retention: &Path,
        scope: HubObserverScope,
        key: &[u8],
        expected: Digest,
    ) -> Result<Self> {
        let authority = observer_authority(&scope, key)?;
        let floor = Self::open(runtime, retention, scope, authority, LockMode::Existing)?;
        floor.load_exact(expected)?;
        *floor.active.lock().map_err(|_| STORAGE)? = Some(expected);
        Ok(floor)
    }

    /// Explicit operator enrollment. Both roots already exist, neither is
    /// created automatically. The record starts at a verified current Client
    /// route with a live independently pinned Owner proof.
    pub(crate) fn provision(
        runtime: &Path,
        retention: &Path,
        scope: HubObserverScope,
        key: &[u8],
        initial: &SignedHubObserverCheckpoint,
        history: &VerifiedHubClientHistory,
        proof: &VerifiedHubSuccessor<'_>,
    ) -> Result<Self> {
        if initial.checkpoint.prior.is_some() {
            return Err(STALE);
        }
        let authority = observer_authority(&scope, key)?;
        verify_signed(&scope, &authority, initial)?;
        history
            .matches_latest(&scope, &initial.checkpoint)
            .map_err(|_| STALE)?;
        proof
            .authorizes(&scope, &initial.checkpoint)
            .map_err(|_| STALE)?;
        let floor = Self::open(runtime, retention, scope, authority, LockMode::Create)?;
        floor.install_initial(initial, || {
            proof
                .authorizes(&floor.scope, &initial.checkpoint)
                .map_err(|_| STALE)
        })?;
        Ok(floor)
    }

    /// Read the existing committed route only against that exact independent
    /// Client history. A newer Client head fences this route until CAS.
    pub(crate) fn current(
        &self,
        history: &VerifiedHubClientHistory,
    ) -> Result<HubObserverCheckpoint> {
        self.current_signed(history)
            .map(|(record, _)| record.checkpoint)
    }

    pub(super) fn current_signed(
        &self,
        history: &VerifiedHubClientHistory,
    ) -> Result<(SignedHubObserverCheckpoint, Digest)> {
        let active = self.active.lock().map_err(|_| STORAGE)?;
        let id = active.ok_or(STORAGE)?;
        let record = self.load_exact(id)?;
        history
            .matches_latest(&self.scope, &record.checkpoint)
            .map_err(|_| STALE)?;
        Ok((record, id))
    }

    /// Advance the generation and active route in one atomic independent file.
    /// Both the observer authority and the currently pinned Owner must agree
    /// with the independently verified Client successor.
    pub(crate) fn compare_and_set(
        &self,
        expected: Digest,
        next: &SignedHubObserverCheckpoint,
        history: &VerifiedHubClientHistory,
        proof: &VerifiedHubSuccessor<'_>,
    ) -> Result<()> {
        self.commit_successor(expected, next, |old, candidate| {
            history.contains(&self.scope, old).map_err(|_| STALE)?;
            history
                .matches_latest(&self.scope, candidate)
                .map_err(|_| STALE)?;
            proof.authorizes(&self.scope, candidate).map_err(|_| STALE)
        })
    }

    fn open(
        runtime: &Path,
        retention: &Path,
        scope: HubObserverScope,
        authority: ParsedPublicKey,
        mode: LockMode,
    ) -> Result<Self> {
        if runtime.starts_with(retention) || retention.starts_with(runtime) {
            return Err(STORAGE);
        }
        let runtime = PrivateDirectory::open(runtime)?;
        let retention = PrivateDirectory::open(retention)?;
        let runtime_stat = runtime.dir.metadata().map_err(|_| STORAGE)?;
        let retained_stat = retention.dir.metadata().map_err(|_| STORAGE)?;
        if (runtime_stat.dev(), runtime_stat.ino()) == (retained_stat.dev(), retained_stat.ino()) {
            return Err(STORAGE);
        }
        if matches!(mode, LockMode::Create) && retention.file(RECORD)?.is_some() {
            return Err(STALE);
        }
        let options = match mode {
            LockMode::Create => OpenMode {
                read: true,
                ..OpenMode::write_create_new(0o600)
            },
            LockMode::Existing => OpenMode::read_write(),
        };
        let writer =
            open_beneath(retention.dir.as_fd(), Path::new(LOCK), options).map_err(|_| STORAGE)?;
        retention.require_file(&writer)?;
        writer.try_lock().map_err(|_| STORAGE)?;
        writer.sync_all().map_err(|_| STORAGE)?;
        retention.dir.sync_all().map_err(|_| STORAGE)?;
        let floor = Self {
            runtime,
            retention,
            writer,
            scope,
            authority,
            active: Mutex::new(None),
        };
        floor.authorize()?;
        Ok(floor)
    }

    fn install_initial(
        &self,
        initial: &SignedHubObserverCheckpoint,
        require_fresh: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut active = self.active.lock().map_err(|_| STORAGE)?;
        if active.is_some()
            || initial.checkpoint.prior.is_some()
            || self.retention.file(RECORD)?.is_some()
        {
            return Err(STALE);
        }
        let id = verify_signed(&self.scope, &self.authority, initial)?;
        self.authorize()?;
        require_fresh()?;
        self.write_record(initial)?;
        *active = Some(id);
        Ok(())
    }

    fn commit_successor(
        &self,
        expected: Digest,
        next: &SignedHubObserverCheckpoint,
        require_fresh: impl FnOnce(&HubObserverCheckpoint, &HubObserverCheckpoint) -> Result<()>,
    ) -> Result<()> {
        let mut active = self.active.lock().map_err(|_| STORAGE)?;
        if *active != Some(expected) {
            return Err(STALE);
        }
        let old = self.load_exact(expected)?;
        let id = verify_signed(&self.scope, &self.authority, next)?;
        next.checkpoint
            .follows(&old.checkpoint, &self.scope)
            .map_err(|_| STALE)?;
        self.authorize()?;
        require_fresh(&old.checkpoint, &next.checkpoint)?;
        if let Err(error) = self.write_record(next) {
            *active = None;
            return Err(error);
        }
        *active = Some(id);
        Ok(())
    }

    fn authorize(&self) -> Result<()> {
        self.runtime.still_owned()?;
        self.retention.still_owned()?;
        self.retention.require_file(&self.writer)?;
        if !self.retention.same_file(LOCK, &self.writer)? {
            return Err(STORAGE);
        }
        Ok(())
    }

    fn load_exact(&self, expected: Digest) -> Result<SignedHubObserverCheckpoint> {
        let (record, id) = self.load()?;
        if expected != id {
            return Err(STALE);
        }
        Ok(record)
    }

    fn load(&self) -> Result<(SignedHubObserverCheckpoint, Digest)> {
        self.authorize()?;
        let file = self.retention.file(RECORD)?.ok_or(STORAGE)?;
        let mut bytes = Vec::new();
        (&file)
            .take(RECORD_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| STORAGE)?;
        if bytes.len() as u64 > RECORD_LIMIT {
            return Err(STORAGE);
        }
        let record = serde_json::from_slice(&bytes).map_err(|_| STORAGE)?;
        let id = verify_signed(&self.scope, &self.authority, &record)?;
        file.sync_all().map_err(|_| STORAGE)?;
        self.retention.dir.sync_all().map_err(|_| STORAGE)?;
        self.retention.require_file(&file)?;
        if !self.retention.same_file(RECORD, &file)? {
            return Err(STORAGE);
        }
        self.authorize()?;
        Ok((record, id))
    }

    fn write_record(&self, record: &SignedHubObserverCheckpoint) -> Result<()> {
        let bytes = serde_json::to_vec(record).map_err(|_| STORAGE)?;
        if bytes.len() as u64 > RECORD_LIMIT {
            return Err(STORAGE);
        }
        self.authorize()?;
        match write_atomic_at_with_outcome(
            self.retention.dir.as_fd(),
            OsStr::new(RECORD),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => self.authorize(),
            _ => Err(STORAGE),
        }
    }
}

/// Only the marker's presence is authoritative. The content documents which
/// Commit ended the genesis lane.
#[derive(Serialize)]
struct GenesisClosed {
    version: u16,
    scope: Digest,
    first_commit: Digest,
}

/// The genesis lane exists only before the first signed Commit. Any retained
/// floor, even an unreadable one, already belongs to the managed lane.
pub(super) fn require_genesis_open(retention: &Path) -> Result<()> {
    let retention = PrivateDirectory::open(retention)?;
    for name in [GENESIS_CLOSED, RECORD, LOCK] {
        if retention.file(name)?.is_some() {
            return Err(STALE);
        }
    }
    Ok(())
}

/// Close the genesis lane durably before a first Commit is acted on. No code
/// path removes the marker again.
pub(super) fn close_genesis(
    retention: &Path,
    scope: &HubObserverScope,
    first_commit: Digest,
) -> Result<()> {
    let retention = PrivateDirectory::open(retention)?;
    if let Some(marker) = retention.file(GENESIS_CLOSED)? {
        // An earlier write may have become visible without being durable.
        marker.sync_all().map_err(|_| STORAGE)?;
        return retention.dir.sync_all().map_err(|_| STORAGE);
    }
    let marker = GenesisClosed {
        version: 1,
        scope: scope.commitment().map_err(|_| STALE)?,
        first_commit,
    };
    let bytes = serde_json::to_vec(&marker).map_err(|_| STORAGE)?;
    match write_atomic_at_with_outcome(
        retention.dir.as_fd(),
        OsStr::new(GENESIS_CLOSED),
        &bytes,
        AtomicWriteOptions::private(),
    ) {
        Ok(AtomicWriteOutcome::Committed) => Ok(()),
        _ => Err(STORAGE),
    }
}

pub(super) fn observer_authority(scope: &HubObserverScope, key: &[u8]) -> Result<ParsedPublicKey> {
    scope.commitment().map_err(|_| STALE)?;
    if key.len() != AUTHORITY_KEY_BYTES || digest(key) != scope.observer_authority_key {
        return Err(STALE);
    }
    ParsedPublicKey::new(&ML_DSA_87, key).map_err(|_| STALE)
}

fn verify_signed(
    scope: &HubObserverScope,
    authority: &ParsedPublicKey,
    signed: &SignedHubObserverCheckpoint,
) -> Result<Digest> {
    let checkpoint = &signed.checkpoint;
    let locator = checkpoint
        .owner_route
        .locator
        .parse::<OnionLocator>()
        .map_err(|_| STALE)?;
    let hub = scope.hub_onion.parse::<OnionLocator>().map_err(|_| STALE)?;
    if locator.to_string() != checkpoint.owner_route.locator
        || hub.to_string() != scope.hub_onion
        || signed.signature.len() != ML_DSA_87_SIGNATURE_BYTES
    {
        return Err(STALE);
    }
    let transcript = checkpoint.transcript(scope).map_err(|_| STALE)?;
    authority
        .verify_sig(&transcript, &signed.signature)
        .map_err(|_| STALE)?;
    Ok(digest(&transcript))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::DirBuilderExt};

    use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_protocol::onion_rollover::RouteVersion;

    use crate::test_support::{TestError, TestResult, ctx};

    use harw_protocol::onion_rollover::hub_observer::HUB_OBSERVER_VERSION;

    use super::*;

    const HUB: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:65535";
    const INITIAL: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const NEXT: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";

    struct Fixture {
        _root: tempfile::TempDir,
        runtime: std::path::PathBuf,
        retention: std::path::PathBuf,
        scope: HubObserverScope,
        signer: PqdsaKeyPair,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir().map_err(ctx("fixture root"))?;
            let runtime = root.path().join("runtime");
            let retention = root.path().join("retention");
            for path in [&runtime, &retention] {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(path)
                    .map_err(ctx("fixture directory"))?;
            }
            let signer =
                PqdsaKeyPair::generate(&ML_DSA_87_SIGNING).map_err(ctx("observer signer"))?;
            let scope = HubObserverScope {
                deployment: "deployment".into(),
                client_scope: [1; 32],
                client_authority_key: [2; 32],
                owner_node: "owner".into(),
                owner_transport_key: [3; 32],
                owner_process_key: [4; 32],
                hub_node: "hub".into(),
                hub_transport_key: [5; 32],
                hub_onion: HUB.into(),
                observer_authority_id: "observer".into(),
                observer_authority_version: 1,
                observer_authority_key: digest(signer.public_key().as_ref()),
            };
            Ok(Self {
                _root: root,
                runtime,
                retention,
                scope,
                signer,
            })
        }

        fn checkpoint(&self, prior: Option<Digest>) -> TestResult<SignedHubObserverCheckpoint> {
            let checkpoint = HubObserverCheckpoint {
                version: HUB_OBSERVER_VERSION,
                scope: self.scope.commitment().map_err(ctx("observer scope"))?,
                prior,
                owner_route: RouteVersion {
                    generation: if prior.is_some() { 2 } else { 1 },
                    locator: if prior.is_some() { NEXT } else { INITIAL }.into(),
                },
                client_record: if prior.is_some() { [8; 32] } else { [7; 32] },
            };
            let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
            let message = checkpoint
                .transcript(&self.scope)
                .map_err(ctx("checkpoint transcript"))?;
            let size = self
                .signer
                .sign(&message, &mut signature)
                .map_err(ctx("checkpoint signature"))?;
            signature.truncate(size);
            Ok(SignedHubObserverCheckpoint {
                checkpoint,
                signature,
            })
        }

        fn seed(&self, initial: &SignedHubObserverCheckpoint) -> TestResult<HubObserverFloor> {
            let authority = observer_authority(&self.scope, self.signer.public_key().as_ref())
                .map_err(ctx("fixture authority"))?;
            let floor = HubObserverFloor::open(
                &self.runtime,
                &self.retention,
                self.scope.clone(),
                authority,
                LockMode::Create,
            )
            .map_err(ctx("floor seed lock"))?;
            floor
                .install_initial(initial, || Ok(()))
                .map_err(ctx("floor seed"))?;
            Ok(floor)
        }

        fn reopen(&self, expected: Digest) -> Result<HubObserverFloor> {
            HubObserverFloor::open_existing(
                &self.runtime,
                &self.retention,
                self.scope.clone(),
                self.signer.public_key().as_ref(),
                expected,
            )
        }

        fn id(&self, signed: &SignedHubObserverCheckpoint) -> TestResult<Digest> {
            signed
                .checkpoint
                .commitment(&self.scope)
                .map_err(ctx("checkpoint id"))
        }
    }

    #[test]
    fn hub_observer_floor_bound_fits_largest_json_signature() -> TestResult {
        let fixture = Fixture::new()?;
        let mut record = fixture.checkpoint(Some([u8::MAX; 32]))?;
        record.signature.fill(u8::MAX);
        record.checkpoint.owner_route.generation = u64::MAX;
        let encoded = serde_json::to_vec(&record).map_err(ctx("serialize bounded floor"))?;
        assert!(encoded.len() as u64 <= RECORD_LIMIT);
        Ok(())
    }

    #[test]
    fn first_commit_closes_genesis_durably_and_idempotently() -> TestResult {
        let fixture = Fixture::new()?;
        let marker = fixture.retention.join(GENESIS_CLOSED);
        require_genesis_open(&fixture.retention).map_err(ctx("empty retention"))?;
        close_genesis(&fixture.retention, &fixture.scope, [8; 32]).map_err(ctx("close genesis"))?;
        assert!(require_genesis_open(&fixture.retention).is_err());
        let closed = fs::read(&marker).map_err(ctx("genesis marker"))?;
        close_genesis(&fixture.retention, &fixture.scope, [9; 32]).map_err(ctx("close again"))?;
        assert_eq!(fs::read(&marker).map_err(ctx("kept marker"))?, closed);

        fs::write(&marker, b"corrupt").map_err(ctx("corrupt marker"))?;
        assert!(require_genesis_open(&fixture.retention).is_err());
        close_genesis(&fixture.retention, &fixture.scope, [8; 32])
            .map_err(ctx("corrupt marker stays closed"))?;
        assert_eq!(
            fs::read(&marker).map_err(ctx("unchanged corrupt marker"))?,
            b"corrupt"
        );
        Ok(())
    }

    #[test]
    fn an_existing_floor_never_reopens_genesis() -> TestResult {
        let fixture = Fixture::new()?;
        let floor = fixture.seed(&fixture.checkpoint(None)?)?;
        assert!(require_genesis_open(&fixture.retention).is_err());
        drop(floor);
        fs::remove_file(fixture.retention.join(RECORD)).map_err(ctx("remove retained record"))?;
        assert!(require_genesis_open(&fixture.retention).is_err());
        Ok(())
    }

    #[test]
    fn hub_observer_restart_cannot_provision_missing_floor() -> TestResult {
        let fixture = Fixture::new()?;
        let initial = fixture.checkpoint(None)?;
        let id = fixture.id(&initial)?;
        assert!(fixture.reopen(id).is_err());
        assert!(!fixture.retention.join(LOCK).exists());
        let floor = fixture.seed(&initial)?;
        assert!(fixture.reopen(id).is_err());
        drop(floor);
        fs::remove_file(fixture.retention.join(RECORD)).map_err(ctx("remove retained record"))?;
        assert!(fixture.reopen(id).is_err());
        assert!(!fixture.retention.join(RECORD).exists());
        Ok(())
    }

    #[test]
    fn hub_observer_floor_cas_refuses_old_writer_and_restored_runtime_checkpoint() -> TestResult {
        let fixture = Fixture::new()?;
        let initial = fixture.checkpoint(None)?;
        let id = fixture.id(&initial)?;
        let floor = fixture.seed(&initial)?;
        let next = fixture.checkpoint(Some(id))?;
        let next_id = fixture.id(&next)?;
        assert!(
            floor
                .commit_successor(id, &next, |_, _| Err("fresh proof unavailable"))
                .is_err()
        );
        assert!(floor.load().map_err(ctx("unchanged floor"))?.0.checkpoint == initial.checkpoint);
        floor
            .commit_successor(id, &next, |_, _| Ok(()))
            .map_err(ctx("advance floor"))?;
        assert!(floor.commit_successor(id, &next, |_, _| Ok(())).is_err());
        drop(floor);
        assert!(fixture.reopen(id).is_err());
        let floor = fixture.reopen(next_id).map_err(ctx("reopen exact floor"))?;
        assert!(
            floor
                .load()
                .map_err(ctx("retained checkpoint"))?
                .0
                .checkpoint
                == next.checkpoint
        );
        Ok(())
    }

    #[test]
    fn hub_observer_floor_rejects_replaced_record_and_invalid_signature() -> TestResult {
        let fixture = Fixture::new()?;
        let mut initial = fixture.checkpoint(None)?;
        let id = fixture.id(&initial)?;
        let floor = fixture.seed(&initial)?;
        drop(floor);
        *initial
            .signature
            .first_mut()
            .ok_or(TestError::Missing("fixture signature"))? ^= 1;
        let bytes = serde_json::to_vec(&initial).map_err(ctx("invalid floor encoding"))?;
        fs::write(fixture.retention.join(RECORD), bytes).map_err(ctx("corrupt floor"))?;
        assert!(fixture.reopen(id).is_err());
        Ok(())
    }
}

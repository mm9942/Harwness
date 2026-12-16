//! Two independently rooted nodes. The source retains a single approved
//! ciphertext. Only the target owns the live job attempt and the transcript.

use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write as _,
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::PathBuf,
    sync::Mutex,
};

use bytes::Bytes;
use harw_node_listener::internal_probe::SealedChildInfoReceiptOutcome;
use harw_node_transport::LocalNode;
use harw_session_remote::endpoint_credentials::{ChildInfoEvidence, SealedDeliveryLedger};
use harw_types::{ContentDigest, SessionId, WorkId};
use http::StatusCode;

use super::{ChildInfoOwner, GrantDeadline, Recipient};
use credentials::Materials;
use owner::Owner;

#[path = "authorized_read/archive.rs"]
mod archive;
#[path = "authorized_read/channel.rs"]
mod channel;
#[path = "authorized_read/credentials.rs"]
mod credentials;
#[path = "authorized_read/owner.rs"]
mod owner;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Paths {
    source: PathBuf,
    target: PathBuf,
}

struct Identity {
    root: SessionId,
    child: SessionId,
    parent: SessionId,
    work: WorkId,
    attempt: NonZeroU32,
    epoch: NonZeroU64,
    lease_epoch: NonZeroU64,
    valid_until_ms: NonZeroU64,
    now_ms: u64,
}

fn time_ms() -> TestResult<u64> {
    Ok(jiff::Timestamp::now().as_millisecond().try_into()?)
}

impl Paths {
    fn new(root: &tempfile::TempDir) -> TestResult<Self> {
        let path = root.path().canonicalize()?;
        let source = path.join("source");
        let target = path.join("target");
        for name in [&source, &target] {
            DirBuilder::new().mode(0o700).create(name)?;
        }
        Ok(Self { source, target })
    }

    // Only the scope commitment (including the attempt and both endpoint
    // credentials) and frame are retained here. The lease stays at target.
    fn keep_selection(&self, materials: &Materials) -> TestResult {
        let context = materials
            .grant
            .context()
            .commitment()
            .map_err(|_| "scope")?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.source.join("selected"))?;
        file.write_all(context.as_bytes())?;
        file.write_all(&materials.frame)?;
        file.sync_all()?;
        fs::File::open(&self.source)?.sync_all()?;
        Ok(())
    }

    fn selected(&self, materials: &Materials) -> TestResult<Bytes> {
        let context = materials
            .grant
            .context()
            .commitment()
            .map_err(|_| "scope")?;
        let retained = fs::read(self.source.join("selected"))?;
        let original = retained
            .strip_prefix(context.as_bytes().as_slice())
            .ok_or("wrong scope")?;
        if ContentDigest::of(original) != ContentDigest::of(&materials.frame) {
            return Err("wrong local frame".into());
        }
        Ok(Bytes::copy_from_slice(original))
    }
}

async fn prepare(
    paths: &Paths,
    source: &LocalNode,
    target: &LocalNode,
) -> TestResult<(Owner, Materials)> {
    let (owner, ids) = owner::claim(paths)?;
    let materials = credentials::issue(paths, &ids, &source.identity, &target.identity)?;
    paths.keep_selection(&materials)?;
    let proof = archive::stage(paths, &materials, ids.now_ms).await?;
    assert!(matches!(
        owner.has_committed(&materials.grant, &proof).await,
        Ok(true)
    ));
    assert!(owner.is_current(&materials.grant));
    let (mut different, _) = materials.target()?;
    different.attempt = NonZeroU32::new(2).ok_or("wrong attempt")?;
    assert!(!owner.is_current(&different));
    assert!(owner.with_live_attempt(&different, || ()).is_none());
    assert!(owner.is_current(&materials.grant));
    owner.verify_unchanged()?;
    Ok((owner, materials))
}

fn reopen(materials: &Materials, owner: Owner) -> TestResult<Recipient<Owner>> {
    let (grant, keys) = materials.target()?;
    let scope = grant.context().commitment().map_err(|_| "scope")?;
    let ledger = SealedDeliveryLedger::reopen(&grant.journal, &grant.checkpoint_floor, scope)?;
    Ok(Recipient {
        deadline: GrantDeadline::observe(grant.valid_until_ms.get()),
        grant,
        keys,
        ledger,
        owner,
        io: Mutex::new(()),
    })
}

async fn archived_reply(paths: &Paths, materials: &Materials, owner: &Owner) -> TestResult<Bytes> {
    let wire = paths.selected(materials)?;
    let receiver = reopen(materials, owner.clone())?;
    let proof = receiver
        .ledger
        .child_info_reference(&wire, time_ms()?)?
        .ok_or("archive row")?;
    if !matches!(owner.has_committed(&receiver.grant, &proof).await, Ok(true)) {
        return Err("unconfirmed archive".into());
    }
    let evidence = ChildInfoEvidence::Transcript(proof);
    let response = receiver.sign_fenced(&wire, &evidence, || true, false);
    let SealedChildInfoReceiptOutcome::Found(signed) = response else {
        return Err("missing fenced reply".into());
    };
    credentials::verify(materials, &signed)?;
    Ok(signed)
}

#[tokio::test]
async fn retained_attempt_reply_survives_reopen_but_cannot_outlive_the_lease() -> TestResult {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(&root)?;
    let (source, target) = channel::identities()?;
    let (owner, materials) = prepare(&paths, &source, &target).await?;
    let lost = archived_reply(&paths, &materials, &owner).await?;
    assert!(archived_reply(&paths, &materials, &owner).await? == lost);
    let wire = paths.selected(&materials)?;
    let receiver = reopen(&materials, owner.clone())?;
    let mut mismatch = receiver
        .ledger
        .child_info_reference(&wire, time_ms()?)?
        .ok_or("missing proof")?;
    let proof = ChildInfoEvidence::Transcript(mismatch.clone());
    mismatch.result_digest = ContentDigest::of(b"not the approved result");
    assert!(matches!(
        receiver.sign_fenced(
            &wire,
            &ChildInfoEvidence::Transcript(mismatch),
            || true,
            false
        ),
        SealedChildInfoReceiptOutcome::Unavailable
    ));
    owner.verify_unchanged()?;
    owner.withdraw()?;
    assert!(matches!(
        receiver.sign_fenced(&wire, &proof, || true, false),
        SealedChildInfoReceiptOutcome::Unavailable
    ));
    archive::verify_unchanged(&paths, &materials, time_ms()?)
}

async fn remote_read(
    paths: &Paths,
    source: &LocalNode,
    target: &LocalNode,
    channel: &channel::Channel,
) -> TestResult {
    let (owner, materials) = prepare(paths, source, target).await?;
    let (grant, keys) = materials.target()?;
    let selected = paths.selected(&materials)?;
    let _registration = super::register(
        channel.intake(),
        grant,
        source.identity.public_key.clone(),
        keys,
        owner.clone(),
        Some(ContentDigest::of(&selected)),
    )?;
    let (status, lost) = channel.lookup(source, &selected).await?;
    assert_eq!(status, StatusCode::OK);
    credentials::verify(&materials, &lost)?;
    // Both frames have real archive rows. Only the selected one can be read,
    // and no new delivery is authorized, even for that exact ciphertext.
    for (status, body) in [
        channel.lookup(source, &materials.other_frame).await?,
        channel.submit(source, &selected).await?,
    ] {
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.is_empty());
    }
    let original = paths.selected(&materials)?;
    let (status, recovered) = channel.lookup(source, &original).await?;
    assert_eq!(status, StatusCode::OK);
    credentials::verify(&materials, &recovered)?;
    assert!(recovered == lost);
    assert!(archived_reply(paths, &materials, &owner).await? == lost);
    owner.verify_unchanged()?;
    owner.withdraw()?;
    let (status, body) = channel.lookup(source, &original).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.is_empty());
    archive::verify_unchanged(paths, &materials, time_ms()?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires HARW_TEST_LIVE_INTERNAL_ONION=1 and access to Tor"]
async fn live_internal_onion_reads_only_the_selected_receipt_until_attempt_withdrawal() -> TestResult
{
    let root = tempfile::tempdir()?;
    let paths = Paths::new(&root)?;
    let (source, target) = channel::identities()?;
    let channel = channel::launch(&paths, &source, &target).await?;
    let result = remote_read(&paths, &source, &target, &channel).await;
    channel.stop().await;
    result
}

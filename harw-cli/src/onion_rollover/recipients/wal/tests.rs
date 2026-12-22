use super::*;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
use serde_json::json;
use std::os::unix::fs::PermissionsExt as _;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const CURRENT: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
const TARGET: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";

#[derive(Serialize)]
struct Staged {
    version: u16,
    anchor: Digest,
    history: Vec<()>,
    pending: SignedOffer,
    staged: Evidence,
}

#[derive(Serialize)]
struct Evidence {
    publication: u64,
    challenge: Digest,
    checkpoint: Digest,
    observed_at_ms: u64,
}

fn private(root: &Path, name: &str) -> TestResult<PathBuf> {
    let path = root.join(name);
    std::fs::create_dir(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

fn participant(root: &Path, id: u8, joined: Digest) -> TestResult<(Participant, Prepared)> {
    let authority_directory = private(root, &format!("authority-{id}"))?;
    let journal_directory = private(root, &format!("journal-{id}"))?;
    let recovery_directory = private(root, &format!("export-{id}"))?;
    let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let public = key.public_key().as_ref().to_vec();
    harw_fsutil::write_atomic(
        &authority_directory.join(KEY_FILE),
        key.to_pkcs8v1()?.as_ref(),
        AtomicWriteOptions::private(),
    )?;
    let peer = vec![id; ML_DSA_65_PUBLIC_KEY_LEN];
    let scope = RouteScope {
        deployment: "deployment".into(),
        service: CLIENT_ONION_SERVICE.into(),
        plane: RolloverPlane::Client,
        node: "server".into(),
        tenant: "tenant".into(),
        recipient_node: format!("device-{id}"),
        recipient_fingerprint: node_key_fingerprint(&peer).ok_or("fingerprint")?,
        transport_fingerprint: [93; 32],
        enrollment_revision: u64::from(id),
        policy_revision: u64::from(id),
        authority_id: format!("authority-{id}"),
        authority_version: 1,
    };
    let genesis = RouteVersion {
        generation: 1,
        locator: CURRENT.into(),
    };
    let anchor = genesis.anchor(&scope, digest(&public))?;
    let floor = store::checkpoint(anchor, anchor, anchor, 1, None);
    let signer = LocatorSigner::open(&authority_directory, scope.clone(), public.clone())?;
    let pending = signer.offer(RouteOffer {
        version: VERSION,
        scope: scope.clone(),
        prior: genesis.clone(),
        prior_record: anchor,
        prior_lineage: anchor,
        prior_high_water: 1,
        candidate: RouteVersion {
            generation: 2,
            locator: TARGET.into(),
        },
        rotation_id: [id; 16],
        probe_nonce: [id; 32],
        not_before_ms: 100,
        expires_at_ms: 200,
    })?;
    let decision = signer.decision(
        &pending,
        RouteDecision {
            version: VERSION,
            offer_digest: pending.offer.commitment()?,
            rotation_id: pending.offer.rotation_id,
            candidate_generation: 2,
            decided_at_ms: 150,
            decision_epoch: 1,
            kind: DecisionKind::Commit {
                drain_until_ms: 180,
            },
        },
    )?;
    let journal = Journal::open(&journal_directory, signer, genesis.clone(), floor, true)?;
    let staged = Evidence {
        publication: 7,
        challenge: [id; 32],
        checkpoint: pending.offer.staged_checkpoint(anchor)?,
        observed_at_ms: 125,
    };
    write(
        journal.directory(),
        "controller-v1.json",
        &Staged {
            version: VERSION,
            anchor,
            history: Vec::new(),
            pending,
            staged,
        },
    )?;
    let revision = journal.current()?.revision;
    Ok((
        Participant {
            scope,
            recipient_public_key_hex: data_encoding::HEXLOWER.encode(&peer),
            authority_public_key_hex: data_encoding::HEXLOWER.encode(&public),
            authority_directory,
            journal_directory,
            recovery_directory,
            genesis,
            joined_record: joined,
            genesis_high_water: 1,
            joined_lineage: joined,
            retained_checkpoint: floor,
            provision: false,
            reconcile: false,
        },
        Prepared {
            anchor,
            revision,
            decision,
        },
    ))
}

struct Fixture {
    _root: tempfile::TempDir,
    main: Participant,
    second: Participant,
    remote: PathBuf,
    intent: Intent,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let remote = private(root.path(), "remote")?;
        let (main, primary) = participant(root.path(), 1, [0; 32])?;
        let (second, additional) = participant(root.path(), 2, primary.anchor)?;
        let mut rows = Vec::new();
        let mut pins = String::new();
        for role in [&main, &second] {
            let node = &role.scope.recipient_node;
            let record = DeviceRecord::parse(&format!("{node}|{node}|tenant|operator|active|Test"))
                .ok_or("device")?;
            DeviceRegistry::new(&remote).enroll(&record)?;
            rows.push(json!({
                "user":"u_11111111111111111111111111111111",
                "device":{"node":node,"device":node,"tenant":"tenant","fingerprint":role.scope.recipient_fingerprint},
                "issued_revision":role.scope.enrollment_revision,"revoked_revision":null,
            }));
            pins.push_str(&format!("{node}|{}\n", role.recipient_public_key_hex));
        }
        let directory = PrivateDirectory::open(&remote)?;
        harw_fsutil::write_atomic(
            &remote.join(crate::session_listener::PEERS_FILE),
            pins.as_bytes(),
            AtomicWriteOptions::private(),
        )?;
        write(&directory, "user-device-membership-v1.lock", &1)?;
        write(
            &directory,
            "user-device-membership-v1.json",
            &json!({"version":1,"revision":2,"bindings":rows}),
        )?;
        let controller = PrivateDirectory::open(&main.journal_directory)?;
        let (roster, _guard) = policy::Roster::proposed(
            &controller,
            &directory,
            &main.scope,
            primary.anchor,
            std::slice::from_ref(&second),
        )?;
        roster.install(&controller)?;
        let intent = Intent {
            version: VERSION,
            candidate: RouteVersion {
                generation: 2,
                locator: TARGET.into(),
            },
            primary,
            participants: vec![additional],
        };
        write(&controller, NAME, &intent)?;
        Ok(Self {
            _root: root,
            main,
            second,
            remote,
            intent,
        })
    }

    fn reopen(&self) -> TestResult<(Journal, Group)> {
        let mut main = self.main.clone().open()?.journal;
        let peers = std::fs::read_to_string(self.remote.join(crate::session_listener::PEERS_FILE))?;
        let (verifier, _) = crate::session_listener::parse_peers(&peers);
        let group = Group::open(vec![self.second.clone()], &mut main, &verifier)?;
        Ok((main, group))
    }

    fn commit_primary(&self) -> TestResult {
        let mut main = self.main.clone().open()?.journal;
        let record = &self.intent.primary;
        main.finalize_group_commit(record.revision, &record.decision, || Ok(()))?;
        Ok(())
    }
}

#[test]
fn fresh_join_binds_the_last_signed_abort_to_the_original_live_route() -> TestResult {
    let fixture = Fixture::new()?;
    let (main, _group) = fixture.reopen()?;
    let view = main.current()?;
    let anchor = main.anchor()?;
    let mut role = fixture.second.clone();
    role.genesis_high_water = 2;
    assert!(role.verify_join(&view, anchor).is_err());
    role.joined_lineage = view.completed[0]
        .decision
        .as_ref()
        .ok_or("missing")?
        .decision
        .commitment()?;
    role.verify_join(&view, anchor)?;
    let root = role
        .genesis
        .anchor_at_floor(&role.scope, digest(&role.key()?), 2)?;
    assert_ne!(root, fixture.intent.participants[0].anchor);
    role.genesis_high_water = 3;
    assert!(role.verify_join(&view, anchor).is_err());
    role.genesis_high_water = 2;
    role.joined_lineage[0] ^= 1;
    assert!(role.verify_join(&view, anchor).is_err());
    Ok(())
}

#[test]
fn crash_before_primary_cas_aborts_both_and_never_uses_prepared_signatures() -> TestResult {
    let fixture = Fixture::new()?;
    let (main, group) = fixture.reopen()?;
    for journal in [&main, &group.members[0].journal] {
        let view = journal.current()?;
        assert_eq!(view.active.generation, 1);
        assert!(view.pending.is_none());
        assert_eq!(view.next_generation()?, 3);
        assert!(
            view.completed[0]
                .decision
                .as_ref()
                .is_some_and(|row| row.decision.kind == DecisionKind::Abort)
        );
    }
    assert!(main.directory().file(NAME)?.is_none());
    Ok(())
}

#[test]
fn crash_after_primary_cas_completes_exact_secondary_only_and_reopens_idempotently() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.commit_primary()?;
    for _ in 0..2 {
        let (mut main, group) = fixture.reopen()?;
        let view = group.members[0].journal.current()?;
        assert_eq!(view.active.generation, 2);
        assert_eq!(view.completed.len(), 1);
        assert!(
            view.completed[0].decision.as_ref() == Some(&fixture.intent.participants[0].decision)
        );
        assert!(main.directory().file(NAME)?.is_none());
        assert_eq!(group.progress()?, (1, 1, 0));
        assert!(
            Group::open(
                Vec::new(),
                &mut main,
                &harw_node_transport::PinnedPeers::new()
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn late_ack_after_signed_abort_tracks_only_the_original_commit() -> TestResult {
    use harw_protocol::onion_rollover::CommittedAck;

    let fixture = Fixture::new()?;
    fixture.commit_primary()?;
    let target: OnionLocator =
        "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443".parse()?;
    let receipt = |journal: &Journal| -> TestResult<CommittedAck> {
        let view = journal.current()?;
        let row = view.active_handover().ok_or("missing commit")?;
        Ok(CommittedAck::from_transition(
            &row.offer.offer,
            &row.decision.as_ref().ok_or("missing decision")?.decision,
            journal.anchor()?,
        )?)
    };
    let (primary_ack, peer_ack) = {
        let (mut main, group) = fixture.reopen()?;
        let receipts = (receipt(&main)?, receipt(&group.members[0].journal)?);
        // Crash before the additional recipient reserves generation three.
        main.fixture_abort_at(&target, 300)?;
        receipts
    };
    {
        let (_main, mut group) = fixture.reopen()?;
        assert_eq!(group.members[0].skipped_aborts.len(), 1);
        assert_eq!(group.progress()?, (1, 1, 0));
        group.members[0].journal.fixture_abort_at(&target, 300)?;
    }
    {
        let (_main, mut group) = fixture.reopen()?;
        assert!(group.members[0].skipped_aborts.is_empty());
        let peer = &mut group.members[0].journal;
        let before = peer.current()?;
        assert_eq!(before.active.generation, 2);
        assert_eq!(before.next_generation()?, 4);
        assert!(
            before
                .completed
                .last()
                .and_then(|row| row.decision.as_ref())
                .is_some_and(|row| row.decision.kind == DecisionKind::Abort)
        );
        assert!(peer.confirm_committed(&primary_ack).is_err());
        assert!(peer.confirm_committed(&peer_ack)? == peer_ack);
        assert_eq!(peer.current()?.checkpoint, before.checkpoint);
        assert_eq!(group.progress()?, (1, 1, 1));
    }
    let (_main, group) = fixture.reopen()?;
    let peer = &group.members[0].journal;
    assert!(peer.read_confirmation(peer_ack.commitment()?)? == Some(peer_ack));
    assert_eq!(group.progress_for(Some(2))?, (1, 1, 1));
    assert_eq!(group.progress_for(Some(3))?, (1, 0, 0));
    assert_eq!(group.progress_for(Some(4))?, (1, 0, 0));
    Ok(())
}

#[test]
fn unchanged_members_can_review_a_new_policy_revision_without_touching_a_prepared_commit()
-> TestResult {
    let fixture = Fixture::new()?;
    fixture.commit_primary()?;
    let directory = PrivateDirectory::open(&fixture.main.journal_directory)?;
    let owner = PrivateDirectory::open(&fixture.remote)?;
    let memberships = "user-device-membership-v1.json";
    let mut state: serde_json::Value =
        read(&owner, memberships, 256 * 1024)?.ok_or("membership")?;
    state["revision"] = json!(3);
    state["bindings"]
        .as_array_mut()
        .ok_or("bindings")?
        .push(json!({
            "user":"u_22222222222222222222222222222222",
            "device":{"node":"other","device":"other","tenant":"tenant","fingerprint":vec![3u8;32]},
            "issued_revision":3,"revoked_revision":null,
        }));
    write(&owner, memberships, &state)?;
    assert!(fixture.reopen().is_err());
    let snapshot = std::fs::read(fixture.main.journal_directory.join(NAME))?;
    let inspect = |roles: &[Participant]| {
        policy::Roster::refresh(
            &directory,
            &owner,
            &fixture.main.scope,
            fixture.intent.primary.anchor,
            roles,
        )
    };
    let mut changed = fixture.second.clone();
    changed.scope.authority_version += 1;
    assert!(inspect(&[changed]).is_err());
    assert!(inspect(&[]).is_err());
    {
        let main = fixture.main.clone().open()?.journal;
        let group = Group {
            authorization: None,
            members: vec![fixture.second.clone().open()?],
        };
        assert!(
            group
                .reviewed_decision(&main)?
                .is_some_and(|(_, commit)| commit)
        );
        assert!(
            group.members[0]
                .verify_for_refresh(&main.current()?, false)
                .is_err()
        );
        let prior = group.members[0].verify_for_refresh(&main.current()?, true)?;
        assert_eq!(prior.active.generation, 1);
        let (old, next, _guard) = inspect(std::slice::from_ref(&fixture.second))?;
        assert_eq!((old, next.revision), (2, 3));
        next.install(&directory)?;
        assert_eq!(
            std::fs::read(fixture.main.journal_directory.join(NAME))?,
            snapshot
        );
        assert!(group.members[0].journal.current()?.pending.is_some());
    }
    let (main, group) = fixture.reopen()?;
    assert_eq!(main.current()?.active.generation, 2);
    assert_eq!(group.members[0].journal.current()?.active.generation, 2);
    state["bindings"][1]["user"] = json!("u_33333333333333333333333333333333");
    write(&owner, memberships, &state)?;
    assert!(inspect(std::slice::from_ref(&fixture.second)).is_err());
    Ok(())
}

#[test]
fn changed_membership_or_corrupt_preparation_cannot_release_another_decision() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.commit_primary()?;
    let controller = PrivateDirectory::open(&fixture.main.journal_directory)?;
    fixture.intent.participants[0].decision.signature[0] ^= 1;
    write(&controller, NAME, &fixture.intent)?;
    assert!(fixture.reopen().is_err());
    fixture.intent.participants[0].decision.signature[0] ^= 1;
    write(&controller, NAME, &fixture.intent)?;
    let registry = DeviceRegistry::new(&fixture.remote);
    let text = std::fs::read_to_string(registry.path())?;
    std::fs::write(
        registry.path(),
        text.replace("operator|active", "operator|revoked"),
    )?;
    assert!(fixture.reopen().is_err());
    assert!(controller.file(NAME)?.is_some());
    assert_eq!(
        fixture
            .second
            .clone()
            .open()?
            .journal
            .current()?
            .active
            .generation,
        1
    );
    Ok(())
}

use super::*;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, Ordering};

use harw_fsutil::{AtomicWriteOptions, write_atomic};
use harw_node_transport::{
    AuthHubSign, ML_DSA_65_PUBLIC_KEY_LEN, NodeIdentity, SignFuture, SignerError,
};
use harw_onion::OnionServiceId;
use harw_onion::rotation::LocatorVersion;
use harw_protocol::onion_rollover::CommittedAck;
use harw_types::ContentDigest;
use serde_json::json;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const FIRST: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
const SECOND: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
const THIRD: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";
const SERVICE: &str = "agent-internal";
const PRIMARY: u8 = 1;
const LAST: u8 = 6;

/// No test opens a connection, so the service key never signs.
struct NoSigner;

impl AuthHubSign for NoSigner {
    fn sign_with_key<'a>(&'a self, _: &'a str, _: &'a str, _: Vec<u8>) -> SignFuture<'a> {
        Box::pin(std::future::ready(Err(SignerError::new("unused"))))
    }
}

/// The journal image of one undecided offer, as the controller writes it.
#[derive(Serialize)]
struct Image {
    version: u16,
    anchor: Digest,
    history: Vec<()>,
    pending: SignedOffer,
    staged: Option<Evidence>,
}

#[derive(Serialize)]
struct Evidence {
    publication: u64,
    challenge: Digest,
    checkpoint: Digest,
    observed_at_ms: u64,
}

fn identity(name: &str, id: u8) -> TestResult<NodeIdentity> {
    Ok(NodeIdentity {
        node_id: NodeId::try_from_str(name)?,
        public_key: vec![id; ML_DSA_65_PUBLIC_KEY_LEN],
        key_ref: "fixture".into(),
    })
}

fn genesis() -> RouteVersion {
    RouteVersion {
        generation: 1,
        locator: FIRST.into(),
    }
}

/// Write one offer that was reserved at `start` and, with `staged`, proven at
/// the same time. Returns its private Commit.
fn reserve(
    journal: &Journal,
    signer: &LocatorSigner,
    start: u64,
    staged: bool,
) -> TestResult<wal::Prepared> {
    let anchor = journal.anchor()?;
    let pending = signer.offer(RouteOffer {
        version: VERSION,
        scope: journal.scope().clone(),
        prior: genesis(),
        prior_record: anchor,
        prior_lineage: anchor,
        prior_high_water: 1,
        candidate: RouteVersion {
            generation: 2,
            locator: SECOND.into(),
        },
        rotation_id: [9; 16],
        probe_nonce: [9; 32],
        not_before_ms: start - 25,
        expires_at_ms: start + 75,
    })?;
    let decision = signer.decision(
        &pending,
        RouteDecision {
            version: VERSION,
            offer_digest: pending.offer.commitment()?,
            rotation_id: pending.offer.rotation_id,
            candidate_generation: 2,
            decided_at_ms: start + 25,
            decision_epoch: 1,
            kind: DecisionKind::Commit {
                drain_until_ms: start + 55,
            },
        },
    )?;
    let evidence = Evidence {
        publication: 7,
        challenge: [7; 32],
        checkpoint: pending.offer.staged_checkpoint(anchor)?,
        observed_at_ms: start,
    };
    wal::write(
        journal.directory(),
        "controller-v1.json",
        &Image {
            version: VERSION,
            anchor,
            history: Vec::new(),
            pending,
            staged: staged.then_some(evidence),
        },
    )?;
    Ok(wal::Prepared {
        anchor,
        revision: journal.current()?.revision,
        decision,
    })
}

struct Fixture {
    root: tempfile::TempDir,
    intake: InternalProbeIntake,
    keys: HashMap<u8, Vec<u8>>,
    current: Arc<AtomicBool>,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let mut keys = HashMap::new();
        let mut pins = Vec::new();
        for id in PRIMARY..=LAST {
            for kind in ["authority", "journal", "exchange"] {
                let path = root.path().join(format!("{kind}-{id}"));
                std::fs::create_dir(&path)?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
            }
            let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
            write_atomic(
                &root.path().join(format!("authority-{id}")).join(KEY_FILE),
                key.to_pkcs8v1()?.as_ref(),
                AtomicWriteOptions::private(),
            )?;
            keys.insert(id, key.public_key().as_ref().to_vec());
            let peer = identity(&format!("peer-{id}"), id)?;
            pins.push((peer.node_id, peer.public_key));
        }
        let intake = InternalProbeIntake::new(
            OnionServiceId::new(SERVICE)?,
            LocatorVersion::new(LocatorGeneration::FIRST, FIRST.parse()?),
            identity("owner", 90)?,
            Arc::new(NoSigner),
            &identity("gateway", 91)?,
            pins,
            |_, _| true,
        )?;
        Ok(Self {
            root,
            intake,
            keys,
            current: Arc::new(AtomicBool::new(true)),
        })
    }

    fn path(&self, kind: &str, id: u8) -> PathBuf {
        self.root.path().join(format!("{kind}-{id}"))
    }

    fn scope(&self, id: u8) -> TestResult<RouteScope> {
        Ok(RouteScope {
            deployment: "deployment".into(),
            service: SERVICE.into(),
            plane: RolloverPlane::Internal,
            node: "owner".into(),
            transport_fingerprint: self.intake.local_key_fingerprint(),
            tenant: "tenant".into(),
            recipient_node: format!("peer-{id}"),
            recipient_fingerprint: node_key_fingerprint(&vec![id; ML_DSA_65_PUBLIC_KEY_LEN])
                .ok_or("fingerprint")?,
            enrollment_revision: u64::from(id),
            policy_revision: 10 + u64::from(id),
            authority_id: format!("authority-{id}"),
            authority_version: 1,
        })
    }

    fn signer(&self, id: u8) -> TestResult<LocatorSigner> {
        Ok(LocatorSigner::open_scoped(
            &self.path("authority", id),
            self.scope(id)?,
            self.keys[&id].clone(),
            RolloverPlane::Internal,
            SERVICE,
        )?)
    }

    fn primary(&self) -> TestResult<Journal> {
        let anchor = genesis().anchor(&self.scope(PRIMARY)?, digest(&self.keys[&PRIMARY]))?;
        let path = self.path("journal", PRIMARY);
        let provision = !path.join("controller.lock").exists();
        Ok(Journal::open(
            &path,
            self.signer(PRIMARY)?,
            genesis(),
            store::checkpoint(anchor, anchor, anchor, 1, None),
            provision,
        )?)
    }

    fn policy(&self, ids: &[u8]) -> TestResult<ProbePolicy> {
        let additional = ids
            .iter()
            .map(|id| {
                json!({
                    "recipient": format!("peer-{id}"),
                    "enrollment_revision": id,
                    "policy_revision": 10 + id,
                })
            })
            .collect::<Vec<_>>();
        Ok(serde_json::from_value(json!({
            "deployment": "deployment", "tenant": "tenant", "recipient": "peer-1",
            "enrollment_revision": 1, "policy_revision": 11,
            "peer_registry_digest": ContentDigest::of(b"registry"),
            "additional": additional,
        }))?)
    }

    /// A known role names its checkpoint, a new one asks to be provisioned.
    fn role(&self, id: u8, checkpoint: Option<Digest>) -> TestResult<Role> {
        let mut role = json!({
            "scope": self.scope(id)?,
            "recipient_public_key_hex": HEXLOWER.encode(&[id; ML_DSA_65_PUBLIC_KEY_LEN]),
            "authority_public_key_hex": HEXLOWER.encode(&self.keys[&id]),
            "authority_directory": self.path("authority", id),
            "journal_directory": self.path("journal", id),
            "exchange_directory": self.path("exchange", id),
        });
        match checkpoint {
            Some(floor) => role["retained_checkpoint"] = json!(floor),
            None => role["provision"] = true.into(),
        }
        Ok(serde_json::from_value(role)?)
    }

    fn review(&self, roles: Vec<Role>, policy: &ProbePolicy) -> TestResult<Reviewed> {
        let scope = self.scope(PRIMARY)?;
        let exchange = self.path("exchange", PRIMARY);
        Ok(Reviewed::check(
            roles,
            policy,
            &self.intake,
            &Site {
                scope: &scope,
                genesis: &genesis(),
                authority: &self.keys[&PRIMARY],
                authority_directory: &self.path("authority", PRIMARY),
                journal_directory: &self.path("journal", PRIMARY),
                storage: vec![&exchange],
                plan: None,
            },
        )?)
    }

    /// Start with these additional recipients, in this order.
    fn open(&self, ids: &[(u8, Option<Digest>)]) -> TestResult<(Journal, Group<Peer>)> {
        let roles = ids
            .iter()
            .map(|(id, floor)| self.role(*id, *floor))
            .collect::<TestResult<Vec<_>>>()?;
        let nodes = ids.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let reviewed = self.review(roles, &self.policy(&nodes)?)?;
        let mut primary = self.primary()?;
        let current = Arc::clone(&self.current);
        let group = Group::open_internal(
            reviewed,
            &mut primary,
            Box::new(move || current.load(Ordering::SeqCst)),
        )?;
        Ok((primary, group))
    }

    /// Enroll at the first generation and return each retained checkpoint.
    fn enroll(&self, ids: &[u8]) -> TestResult<Vec<(u8, Option<Digest>)>> {
        let new = ids.iter().map(|id| (*id, None)).collect::<Vec<_>>();
        let (_primary, group) = self.open(&new)?;
        ids.iter()
            .zip(&group.members)
            .map(|(id, member)| Ok((*id, Some(member.journal.current()?.checkpoint))))
            .collect()
    }

    fn roster(&self) -> PathBuf {
        self.path("journal", PRIMARY).join(ROSTER)
    }

    fn intent(&self) -> PathBuf {
        self.path("journal", PRIMARY).join(wal::NAME)
    }

    /// Stop after the group intent was written, before the primary decided.
    fn interrupt(&self, known: &[(u8, Option<Digest>)]) -> TestResult<wal::Intent> {
        let (primary, group) = self.open(known)?;
        let intent = wal::Intent {
            version: VERSION,
            candidate: RouteVersion {
                generation: 2,
                locator: SECOND.into(),
            },
            primary: reserve(&primary, &self.signer(PRIMARY)?, 125, true)?,
            participants: group
                .members
                .iter()
                .map(|member| reserve(&member.journal, &member.link.signer, 125, true))
                .collect::<TestResult<_>>()?,
        };
        assert!(!intent.verify(&primary, &group)?);
        wal::write(primary.directory(), wal::NAME, &intent)?;
        Ok(intent)
    }

    /// One cutover of the primary and both members that only the first of
    /// them has confirmed.
    fn cut_over(&self, known: &[(u8, Option<Digest>)]) -> TestResult<(u16, u16, u16)> {
        let (mut primary, mut group) = self.open(known)?;
        let target = THIRD.parse()?;
        primary.backup_fixture_cutover(&target)?;
        for member in &mut group.members {
            member.journal.backup_fixture_cutover(&target)?;
        }
        let journal = &mut group.members[0].journal;
        let view = journal.current()?;
        let state = view.active_handover().ok_or("missing commit")?;
        let ack = CommittedAck::from_transition(
            &state.offer.offer,
            &state.decision.as_ref().ok_or("missing decision")?.decision,
            journal.anchor()?,
        )?;
        journal.confirm_committed(&ack)?;
        Ok(group.progress()?)
    }

    fn held(&self, generation: u64) -> TestResult<bool> {
        let primary = self.primary()?;
        Ok(retention::load(primary.directory(), primary.anchor()?)?.is_held(generation))
    }
}

#[test]
fn a_single_recipient_keeps_its_policy_and_gets_no_roster() -> TestResult {
    let fixture = Fixture::new()?;
    let policy: ProbePolicy = serde_json::from_value(json!({
        "deployment": "deployment", "tenant": "tenant", "recipient": "peer-1",
        "enrollment_revision": 1, "policy_revision": 11,
        "peer_registry_digest": ContentDigest::of(b"registry"),
    }))?;
    assert!(!policy.has_additional());
    assert!(policy.requires(&NodeId::try_from_str("peer-1")?));
    assert!(!policy.requires(&NodeId::try_from_str("peer-2")?));
    let (primary, group) = fixture.open(&[])?;
    assert!(group.is_empty());
    assert_eq!(group.progress()?, (0, 0, 0));
    assert_eq!(group.pending_exports("none".into()), "none");
    assert_eq!(group.pending_exports("exchange".into()), "exchange");
    assert!(primary.directory().file(ROSTER)?.is_none());
    Ok(())
}

#[test]
fn roles_have_to_match_the_independent_peer_policy() -> TestResult {
    let fixture = Fixture::new()?;
    let roles = |ids: &[u8]| {
        ids.iter()
            .map(|id| fixture.role(*id, None))
            .collect::<TestResult<Vec<_>>>()
    };
    fixture.review(roles(&[2, 3])?, &fixture.policy(&[2, 3])?)?;
    fixture.review(roles(&[2, 3, 4])?, &fixture.policy(&[2, 3, 4])?)?;
    let mismatched: [(&[u8], &[u8]); 6] = [
        (&[2], &[2, 3]),
        (&[2, 3], &[2]),
        (&[3, 2], &[2, 3]),
        (&[2, 2], &[2, 2]),
        (&[1], &[1]),
        (&[2, 3, 4, 5], &[2, 3, 4, 5]),
    ];
    for (configured, required) in mismatched {
        assert!(
            fixture
                .review(roles(configured)?, &fixture.policy(required)?)
                .is_err()
        );
    }
    let policy = fixture.policy(&[2])?;
    let refused = |change: &dyn Fn(&mut Role)| -> TestResult<bool> {
        let mut role = fixture.role(2, None)?;
        change(&mut role);
        Ok(fixture.review(vec![role], &policy).is_err())
    };
    assert!(!refused(&|_| {})?);
    assert!(refused(&|role| role.scope.enrollment_revision += 1)?);
    assert!(refused(&|role| role.scope.policy_revision += 1)?);
    assert!(refused(&|role| role.scope.plane = RolloverPlane::Client)?);
    assert!(refused(&|role| role.scope.tenant = "other".into())?);
    assert!(refused(&|role| role.scope.transport_fingerprint[0] ^= 1)?);
    assert!(refused(
        &|role| role.recipient_public_key_hex = "03".repeat(ML_DSA_65_PUBLIC_KEY_LEN)
    )?);
    assert!(refused(&|role| {
        role.authority_public_key_hex = HEXLOWER.encode(&fixture.keys[&PRIMARY]);
    })?);
    assert!(refused(&|role| {
        role.authority_public_key_hex = role.authority_public_key_hex.to_uppercase();
    })?);
    assert!(refused(
        &|role| role.exchange_directory = fixture.path("exchange", PRIMARY)
    )?);
    assert!(refused(
        &|role| role.journal_directory = fixture.path("journal", PRIMARY).join("nested")
    )?);
    Ok(())
}

#[test]
fn a_peer_outside_the_pinned_registry_is_refused() -> TestResult {
    let fixture = Fixture::new()?;
    let id = LAST + 1;
    let mut policy = json!({
        "deployment": "deployment", "tenant": "tenant", "recipient": "peer-1",
        "enrollment_revision": 1, "policy_revision": 11,
        "peer_registry_digest": ContentDigest::of(b"registry"),
    });
    policy["additional"] = json!([{
        "recipient": format!("peer-{id}"), "enrollment_revision": 2, "policy_revision": 12,
    }]);
    let mut role = fixture.role(2, None)?;
    role.scope.recipient_node = format!("peer-{id}");
    role.scope.recipient_fingerprint =
        node_key_fingerprint(&vec![id; ML_DSA_65_PUBLIC_KEY_LEN]).ok_or("fingerprint")?;
    role.recipient_public_key_hex = HEXLOWER.encode(&[id; ML_DSA_65_PUBLIC_KEY_LEN]);
    assert!(
        fixture
            .review(vec![role], &serde_json::from_value(policy)?)
            .is_err()
    );
    Ok(())
}

#[test]
fn an_interrupted_enrollment_resumes_and_a_finished_one_needs_its_checkpoint() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2])?;
    let roster = std::fs::read(fixture.roster())?;
    let commitment = fixture.scope(2)?.commitment()?;
    let role: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture
            .path("exchange", 2)
            .join(format!("agent-role-{}.json", HEXLOWER.encode(&commitment))),
    )?)?;
    assert_eq!(role["genesis_high_water"], 1);
    assert_eq!(role["scope"]["recipient_node"], "peer-2");

    // The journal exists, but the process ended before the roster did.
    std::fs::remove_file(fixture.roster())?;
    assert!(fixture.open(&known).is_err());
    assert_eq!(fixture.enroll(&[2])?, known);
    assert_eq!(std::fs::read(fixture.roster())?, roster);

    // A recorded role is never provisioned again and never dropped silently.
    assert!(fixture.open(&[(2, None)]).is_err());
    assert!(fixture.open(&[(2, Some([4; 32]))]).is_err());
    assert!(fixture.open(&[]).is_err());
    let (_primary, group) = fixture.open(&known)?;
    assert_eq!(group.progress_for(Some(2))?, (1, 0, 0));
    assert_eq!(std::fs::read(fixture.roster())?, roster);
    Ok(())
}

#[test]
fn a_roster_change_is_either_an_addition_or_a_removal() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2, 3])?;
    let roster = std::fs::read(fixture.roster())?;
    assert!(fixture.open(&[known[1], known[0]]).is_err());
    assert!(fixture.open(&[known[0], (4, None)]).is_err());
    assert!(fixture.open(&[(4, None), known[0], known[1]]).is_err());
    assert_eq!(std::fs::read(fixture.roster())?, roster);

    {
        let (_primary, group) = fixture.open(&[known[0], known[1], (4, None)])?;
        assert_eq!(group.members.len(), 3);
    }
    let retained: Roster = serde_json::from_slice(&std::fs::read(fixture.roster())?)?;
    assert_eq!(retained.required.len(), 3);
    assert!(retained.required.iter().all(|role| !role.provision));
    Ok(())
}

/// Enroll one peer on the current route, then restart it with its retained
/// checkpoint and compare it with the primary.
fn joins_at(fixture: &Fixture, active: u64, floor: u64) -> TestResult {
    let known = fixture.enroll(&[2])?;
    let commitment = fixture.scope(2)?.commitment()?;
    let role: serde_json::Value = serde_json::from_slice(&std::fs::read(
        fixture
            .path("exchange", 2)
            .join(format!("agent-role-{}.json", HEXLOWER.encode(&commitment))),
    )?)?;
    assert_eq!(role["genesis"]["generation"], active);
    assert_eq!(role["genesis_high_water"], floor);
    let (primary, group) = fixture.open(&known)?;
    assert_eq!(group.members.len(), 1);
    let main = primary.current()?;
    let view = group.members[0].journal.current()?;
    assert!(view.active == main.active);
    assert_eq!(view.active.generation, active);
    assert!(view.pending.is_none());
    assert_eq!(view.next_generation()?, floor + 1);
    assert_eq!(main.next_generation()?, floor + 1);
    // A peer that joined on this route had no part in its Commit.
    assert_eq!(group.progress()?, (0, 0, 0));
    assert!(fixture.roster().exists());
    Ok(())
}

#[test]
fn a_peer_joins_at_the_reserved_floor_after_an_abort() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.primary()?.fixture_abort_at(&SECOND.parse()?, 100)?;
    joins_at(&fixture, 1, 2)
}

#[test]
fn a_peer_joins_at_the_reserved_floor_after_a_committed_cutover() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.primary()?.backup_fixture_cutover(&THIRD.parse()?)?;
    joins_at(&fixture, 3, 3)
}

#[test]
fn one_missing_confirmation_counts_and_survives_the_removal() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2, 3])?;
    assert_eq!(fixture.cut_over(&known)?, (2, 2, 1));
    let (_, group) = fixture.open(&known[..1])?;
    assert_eq!(group.progress()?, (1, 1, 1));
    drop(group);
    assert!(fixture.held(1)?);

    // A confirmed handover needs no hold.
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2, 3])?;
    fixture.cut_over(&known)?;
    drop(fixture.open(&known[1..])?);
    assert!(!fixture.held(1)?);

    // An unreadable history proves no confirmation.
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2, 3])?;
    fixture.cut_over(&known)?;
    write_atomic(
        &fixture.path("journal", 2).join("controller-v1.json"),
        b"{}",
        AtomicWriteOptions::private(),
    )?;
    drop(fixture.open(&known[1..])?);
    assert!(fixture.held(1)?);
    Ok(())
}

#[test]
fn a_crash_before_the_primary_decision_aborts_every_recipient() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2, 3])?;
    fixture.interrupt(&known)?;
    assert!(fixture.open(&[known[0], known[1], (4, None)]).is_err());
    assert!(fixture.open(&known[..1]).is_err());
    let (primary, group) = fixture.open(&known)?;
    for journal in
        std::iter::once(&primary).chain(group.members.iter().map(|member| &member.journal))
    {
        let view = journal.current()?;
        assert_eq!(view.active.generation, 1);
        assert!(view.pending.is_none());
        assert_eq!(view.next_generation()?, 3);
    }
    assert!(!fixture.intent().exists());
    Ok(())
}

#[test]
fn a_crash_after_the_primary_decision_completes_every_recipient() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2, 3])?;
    let intent = fixture.interrupt(&known)?;
    fixture.primary()?.finalize_group_commit(
        intent.primary.revision,
        &intent.primary.decision,
        || Ok(()),
    )?;
    for _ in 0..2 {
        let (_primary, group) = fixture.open(&known)?;
        for (member, prepared) in group.members.iter().zip(&intent.participants) {
            let view = member.journal.current()?;
            assert_eq!(view.active.generation, 2);
            let state = view.active_handover().ok_or("missing commit")?;
            assert!(state.decision.as_ref() == Some(&prepared.decision));
        }
        assert_eq!(group.progress()?, (2, 2, 0));
        assert!(!fixture.intent().exists());
    }
    Ok(())
}

#[test]
fn a_corrupted_intent_releases_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2])?;
    let mut intent = fixture.interrupt(&known)?;
    intent.participants[0].decision.signature[0] ^= 1;
    write_atomic(
        &fixture.intent(),
        &serde_json::to_vec(&intent)?,
        AtomicWriteOptions::private(),
    )?;
    assert!(fixture.open(&known).is_err());
    assert!(fixture.intent().exists());
    assert!(fixture.primary()?.current()?.pending.is_some());
    Ok(())
}

#[test]
fn the_quorum_waits_for_every_current_stage() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2, 3])?;
    let (mut primary, mut group) = fixture.open(&known)?;
    let now = now_ms()?;
    reserve(&primary, &fixture.signer(PRIMARY)?, now, true)?;
    let write = |group: &Group<Peer>, index: usize, start: u64, staged: bool| {
        let member = &group.members[index];
        reserve(&member.journal, &member.link.signer, start, staged)
    };
    write(&group, 0, now, true)?;
    write(&group, 1, now, false)?;
    assert!(group.staged()?.is_none());
    assert_eq!(group.progress_for(Some(2))?, (2, 1, 0));
    write(&group, 1, now, true)?;
    assert_eq!(group.staged()?.map(|offers| offers.len()), Some(2));
    write(&group, 1, now - STAGE_FRESHNESS_MS - 1_000, true)?;
    assert_eq!(group.staged().err(), Some(EXPIRED));

    // A member is only aborted after the primary closed the attempt.
    assert!(group.settle(&mut primary).is_err());
    assert!(group.members[0].journal.current()?.pending.is_some());
    let revision = primary.current()?.revision;
    primary.abort(revision)?;
    group.settle(&mut primary)?;
    for member in &group.members {
        assert!(member.journal.current()?.pending.is_none());
    }
    Ok(())
}

#[test]
fn a_changed_policy_or_roster_fences_the_group() -> TestResult {
    let fixture = Fixture::new()?;
    let known = fixture.enroll(&[2])?;
    let (_primary, group) = fixture.open(&known)?;
    group.guard()?;
    fixture.current.store(false, Ordering::SeqCst);
    assert_eq!(group.guard().err(), Some(DENIED));
    fixture.current.store(true, Ordering::SeqCst);
    group.guard()?;
    let mut changed = std::fs::read(fixture.roster())?;
    changed.push(b'\n');
    write_atomic(&fixture.roster(), &changed, AtomicWriteOptions::private())?;
    assert_eq!(group.guard().err(), Some(DENIED));
    Ok(())
}

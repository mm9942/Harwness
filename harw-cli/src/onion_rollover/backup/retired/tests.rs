//! Disposable keystores and a real signed cutover from generation 1 to 3.
//! Generation 2 was aborted.
use super::super::tests::{TestResult, publication};
use super::*;
use crate::onion_identity::{private_dirs, write_private};
use harw_protocol::onion_rollover::CommittedAck;
use serde_json::Value;
use std::{fs, os::unix::fs::symlink};

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    scope: RouteScope,
    public: Vec<u8>,
    one: Storage,
    three: Storage,
    genesis: RouteVersion,
    anchor: Digest,
    checkpoint: Digest,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let home = root.path().to_path_buf();
        for path in ["", "authority", "journal", "marker", "encrypted"] {
            private_dirs(&home.join(path))?;
        }
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let public = key.public_key().as_ref().to_vec();
        write_private(
            &home.join("authority").join(KEY_FILE),
            key.to_pkcs8v1()?.as_ref(),
        )?;
        let scope = RouteScope {
            deployment: "deployment".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: "host".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: "peer".into(),
            recipient_fingerprint: [2; 32],
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: "controller".into(),
            authority_version: 1,
        };
        let one = publication(&home, "first")?;
        let three = publication(&home, "third")?;
        let genesis = RouteVersion {
            generation: 1,
            locator: one.locator.clone(),
        };
        let anchor = genesis.anchor(&scope, digest(&public))?;
        let mut fixture = Self {
            _root: root,
            home,
            scope,
            public,
            one,
            three,
            genesis,
            anchor,
            checkpoint: store::checkpoint(anchor, anchor, anchor, 1, None),
        };
        let mut owner = fixture.journal(true)?;
        let view = owner.backup_fixture_cutover(&fixture.three.locator.parse()?)?;
        fixture.checkpoint = view.checkpoint;
        ClientPublicationFence::managed(&fixture.home.join("marker"), anchor)?
            .retain_active(view.active_record, |old| old == anchor)?;
        Ok(fixture)
    }

    fn signer(&self) -> Result<LocatorSigner> {
        LocatorSigner::open(
            &self.home.join("authority"),
            self.scope.clone(),
            self.public.clone(),
        )
    }

    fn journal(&self, provision: bool) -> Result<Journal> {
        Journal::open(
            &self.home.join("journal"),
            self.signer()?,
            self.genesis.clone(),
            self.checkpoint,
            provision,
        )
    }

    fn confirm(&self) -> TestResult {
        let mut owner = self.journal(false)?;
        let view = owner.current()?;
        let state = view.active_handover().ok_or("missing commit")?;
        let decision = state.decision.as_ref().ok_or("missing decision")?;
        let ack =
            CommittedAck::from_transition(&state.offer.offer, &decision.decision, self.anchor)?;
        let _recorded = owner.confirm_committed(&ack)?;
        Ok(())
    }

    fn call(&self, operation: Operation, generation: u64, confirm: Option<&str>) -> Result<Value> {
        let marker = self.home.join("marker");
        let options = Arguments {
            config: self.home.join("controller.json"),
            internal_probe: None,
            plane: Plane::Client,
            service: CLIENT_ONION_SERVICE.into(),
            generation,
            backup_directory: (operation == Operation::ArchiveRetired)
                .then(|| self.home.join("encrypted")),
            initialize: false,
            confirm: confirm.map(str::to_owned),
            operation,
        };
        let inventory = Inventory {
            signer: self.signer()?,
            genesis: self.genesis.clone(),
            checkpoint: self.checkpoint,
            journal: self.home.join("journal"),
            marker: marker.clone(),
            exchange: None,
            recipients: Vec::new(),
            plan: None,
            publications: vec![self.one.clone(), self.three.clone()],
        };
        execute(&options, &self.home, &marker, inventory, || Ok(()))
    }

    fn apply(&self, operation: Operation) -> Result<Value> {
        let preview = self.call(operation, 1, None)?;
        assert_eq!(preview["applied"], false);
        let review = preview["review"].as_str().ok_or("review missing")?;
        self.call(operation, 1, Some(review))
    }

    fn listed(&self) -> Result<(String, String)> {
        let report = self.call(Operation::ListRetired, 3, None)?;
        assert_eq!(report["active_generation"], 3);
        assert_eq!(report["generations"].as_array().map(Vec::len), Some(1));
        let row = &report["generations"][0];
        assert_eq!(row["generation"], 1);
        assert_eq!(row["superseded_by"], 3);
        let text = |name: &str| row[name].as_str().map(str::to_owned).ok_or("missing field");
        Ok((text("state")?, text("key_directory")?))
    }

    fn seed(&self) -> Result<Digest> {
        let profile = self.home.join("marker").components().collect::<PathBuf>();
        hash((
            "harw.retired-onion-key.slot/v1",
            &profile,
            RolloverPlane::Client,
            CLIENT_ONION_SERVICE,
            1_u64,
        ))
    }
}

fn keys(storage: &Storage) -> PathBuf {
    storage.state.join("keystore/hss").join(&storage.nickname)
}

fn expect(listed: (String, String), state: &str, keys: &str) {
    assert_eq!((listed.0.as_str(), listed.1.as_str()), (state, keys));
}

#[test]
fn archive_needs_a_confirmed_exact_generation_and_its_unchanged_review() -> TestResult {
    let fixture = Fixture::new()?;
    let old = keys(&fixture.one);
    expect(fixture.listed()?, "unconfirmed", "present");
    for operation in [Operation::ArchiveRetired, Operation::DeleteRetired] {
        assert!(fixture.call(operation, 1, None).is_err());
    }
    fixture.confirm()?;
    expect(fixture.listed()?, "retired", "present");
    // The active, the aborted and an unknown generation stay untouched.
    for generation in [0, 2, 3, 4] {
        for operation in [Operation::ArchiveRetired, Operation::DeleteRetired] {
            assert!(fixture.call(operation, generation, None).is_err());
        }
    }
    assert!(fixture.call(Operation::ListRetired, 1, None).is_err());
    let raw = Zeroizing::new(fs::read(old.join(ARTI_KEY))?);
    let deletion = fixture.call(Operation::DeleteRetired, 1, None)?;
    assert!(
        fixture
            .call(Operation::ArchiveRetired, 1, deletion["review"].as_str())
            .is_err()
    );
    assert!(old.join(ARTI_KEY).exists());
    let owner = fixture.journal(false)?;
    assert!(fixture.call(Operation::ArchiveRetired, 1, None).is_err());
    drop(owner);

    let applied = fixture.apply(Operation::ArchiveRetired)?;
    assert_eq!(applied["applied"], true);
    let name = applied["archive"].as_str().ok_or("archive missing")?;
    let saved = fs::read(fixture.home.join("encrypted").join(name))?;
    let _: harw_secrets::SecretRecord = serde_json::from_slice(&saved)?;
    assert!(!saved.windows(raw.len()).any(|part| part == raw.as_slice()));
    assert!(!old.exists());
    assert!(keys(&fixture.three).join(ARTI_KEY).exists());
    expect(fixture.listed()?, "retired", "absent");
    // A repeated choice verifies the same archive again.
    assert_eq!(
        fixture.apply(Operation::ArchiveRetired)?["archive"],
        applied["archive"]
    );
    Ok(())
}

#[test]
fn interrupted_removal_resumes_without_reopening_the_generation() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.confirm()?;
    let old = keys(&fixture.one);
    let parked = old.with_file_name("first-retired-1");
    let nested = old.join("ipts");
    private_dirs(&nested)?;
    write_private(&nested.join("leftover"), b"key")?;
    fs::rename(&old, &parked)?;
    fs::remove_file(parked.join(ARTI_KEY))?;
    expect(fixture.listed()?, "retired", "removal_interrupted");
    // The key is gone and was never sealed. Only deletion can finish this.
    let preview = fixture.call(Operation::ArchiveRetired, 1, None)?;
    assert!(
        fixture
            .call(Operation::ArchiveRetired, 1, preview["review"].as_str())
            .is_err()
    );
    assert!(parked.exists());
    assert_eq!(fixture.apply(Operation::DeleteRetired)?["applied"], true);
    assert!(!parked.exists() && !old.exists());
    expect(fixture.listed()?, "retired", "absent");
    Ok(())
}

#[test]
fn interrupted_sealing_starts_over_in_a_new_custody_slot() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.confirm()?;
    let first = slot(fixture.seed()?, 0)?;
    let second = slot(fixture.seed()?, 1)?;
    drop(Vault::open(&fixture.home, &first, fixture.anchor, true)?);
    let applied = fixture.apply(Operation::ArchiveRetired)?;
    assert_eq!(applied["archive"], format!("retired-{second}-1.v3"));
    assert!(!keys(&fixture.one).exists());
    Ok(())
}

#[test]
fn links_refuse_the_removal_before_its_first_effect() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.confirm()?;
    let old = keys(&fixture.one);
    let active = keys(&fixture.three);
    symlink(&active, old.join("ipts"))?;
    assert!(fixture.apply(Operation::DeleteRetired).is_err());
    assert!(old.join(ARTI_KEY).exists());
    fs::remove_file(old.join("ipts"))?;

    write_private(&old.join("leftover"), b"key")?;
    fs::hard_link(old.join("leftover"), fixture.home.join("second-name"))?;
    assert!(fixture.apply(Operation::DeleteRetired).is_err());
    assert!(old.join(ARTI_KEY).exists());
    fs::remove_file(old.join("leftover"))?;

    let moved = fixture.home.join("moved");
    fs::rename(&old, &moved)?;
    symlink(&active, &old)?;
    assert!(fixture.apply(Operation::DeleteRetired).is_err());
    expect(fixture.listed()?, "retired", "unavailable");
    assert!(active.join(ARTI_KEY).exists() && moved.join(ARTI_KEY).exists());
    Ok(())
}

#[test]
fn every_required_recipient_must_confirm_the_same_cutover() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.confirm()?;
    let authority = fixture.home.join("second-authority");
    let directory = fixture.home.join("second-journal");
    for path in [&authority, &directory] {
        private_dirs(path)?;
    }
    let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let public = key.public_key().as_ref().to_vec();
    write_private(&authority.join(KEY_FILE), key.to_pkcs8v1()?.as_ref())?;
    let mut scope = fixture.scope.clone();
    scope.recipient_node = "second".into();
    scope.recipient_fingerprint = [3; 32];
    let anchor = fixture.genesis.anchor(&scope, digest(&public))?;
    let floor = store::checkpoint(anchor, anchor, anchor, 1, None);
    let open = |provision| -> Result<Journal> {
        Journal::open_recipient_at(
            &directory,
            LocatorSigner::open(&authority, scope.clone(), public.clone())?,
            fixture.genesis.clone(),
            1,
            floor,
            provision,
        )
    };
    let mut second = open(true)?;
    second.backup_fixture_cutover(&fixture.three.locator.parse()?)?;
    drop(second);
    let hex = public
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let participant: recipients::Participant = serde_json::from_value(serde_json::json!({
        "scope": scope, "recipient_public_key_hex": "", "authority_public_key_hex": hex,
        "authority_directory": authority, "journal_directory": directory,
        "recovery_directory": fixture.home.join("second-recovery"),
        "genesis": fixture.genesis, "joined_record": anchor, "genesis_high_water": 1,
        "joined_lineage": anchor, "retained_checkpoint": floor,
    }))?;
    let view = fixture.journal(false)?.current()?;
    let standing = |settled, now| -> Result<Standing> {
        let members = [Member::open(&participant, &fixture.scope)?];
        let rows = superseded(&view, &members, settled, now)?;
        rows.first().map(|row| row.standing).ok_or("missing row")
    };
    assert_eq!(standing(true, 399)?, Standing::Draining);
    assert_eq!(standing(true, 400)?, Standing::Unconfirmed);

    let mut second = open(false)?;
    let own = second.current()?;
    let state = own.active_handover().ok_or("missing commit")?;
    let decision = state.decision.as_ref().ok_or("missing decision")?;
    let ack = CommittedAck::from_transition(&state.offer.offer, &decision.decision, anchor)?;
    let _recorded = second.confirm_committed(&ack)?;
    drop(second);
    assert_eq!(standing(true, 400)?, Standing::Retired);
    assert_eq!(standing(false, 400)?, Standing::Held);
    Ok(())
}

//! An Internal service with one additional required peer. The backup only holds
//! the publisher key, but it must know every store the group depends on.
use super::*;
use harw_protocol::onion_rollover::CommittedAck;
use serde_json::{Value, json};
use std::cell::Cell;

const SERVICE: &str = "agent-internal";
const LATER: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";
const ROSTER: &str = "required-internal-recipients-v1.json";
const DECISION: &str = "required-decision-v1.pending";

/// One recipient with its own signer, journal and exchange directory.
struct Party {
    scope: RouteScope,
    public: Vec<u8>,
    authority: PathBuf,
    journal: PathBuf,
    exchange: PathBuf,
    genesis: RouteVersion,
    anchor: Digest,
    floor: Digest,
}

impl Party {
    fn new(home: &Path, id: u8, genesis: &RouteVersion) -> TestResult<Self> {
        let [authority, journal, exchange] =
            ["authority", "journal", "exchange"].map(|kind| home.join(format!("{kind}-{id}")));
        for path in [&authority, &journal, &exchange] {
            private_dirs(path)?;
        }
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let public = key.public_key().as_ref().to_vec();
        write_private(&authority.join(KEY_FILE), key.to_pkcs8v1()?.as_ref())?;
        let scope = RouteScope {
            deployment: "deployment".into(),
            service: SERVICE.into(),
            plane: RolloverPlane::Internal,
            node: "host".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: format!("peer-{id}"),
            recipient_fingerprint: [id; 32],
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: format!("controller-{id}"),
            authority_version: 1,
        };
        let anchor = genesis.anchor(&scope, digest(&public))?;
        let party = Self {
            scope,
            public,
            authority,
            journal,
            exchange,
            genesis: genesis.clone(),
            anchor,
            floor: store::checkpoint(anchor, anchor, anchor, 1, None),
        };
        drop(party.open(true)?);
        Ok(party)
    }

    fn signer(&self) -> Result<LocatorSigner> {
        LocatorSigner::open_scoped(
            &self.authority,
            self.scope.clone(),
            self.public.clone(),
            RolloverPlane::Internal,
            SERVICE,
        )
    }

    fn open(&self, provision: bool) -> Result<Journal> {
        Journal::open(
            &self.journal,
            self.signer()?,
            self.genesis.clone(),
            self.floor,
            provision,
        )
    }

    fn confirm(&self) -> TestResult {
        let mut owner = self.open(false)?;
        let view = owner.current()?;
        let state = view.active_handover().ok_or("missing commit")?;
        let decision = state.decision.as_ref().ok_or("missing decision")?;
        let ack =
            CommittedAck::from_transition(&state.offer.offer, &decision.decision, self.anchor)?;
        owner.confirm_committed(&ack)?;
        Ok(())
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    one: Storage,
    three: Storage,
    primary: Party,
    peer: Party,
    checkpoint: Digest,
}

impl Fixture {
    /// Both recipients are enrolled at generation one. No roster exists yet.
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let home = root.path().to_path_buf();
        for path in ["", "marker", "encrypted"] {
            private_dirs(&home.join(path))?;
        }
        let one = publication(&home, "first")?;
        let three = publication(&home, "third")?;
        let genesis = RouteVersion {
            generation: 1,
            locator: one.locator.clone(),
        };
        let primary = Party::new(&home, 1, &genesis)?;
        let peer = Party::new(&home, 2, &genesis)?;
        let fixture = Self {
            _root: root,
            home,
            one,
            three,
            checkpoint: primary.floor,
            primary,
            peer,
        };
        fixture.mark(fixture.primary.anchor)?;
        Ok(fixture)
    }

    /// The same service after one common cutover to generation three.
    fn cut_over() -> TestResult<Self> {
        let mut fixture = Self::new()?;
        fixture.enroll()?;
        let target = fixture.three.locator.parse()?;
        fixture.peer.open(false)?.backup_fixture_cutover(&target)?;
        fixture.advance()?;
        Ok(fixture)
    }

    fn advance(&mut self) -> TestResult {
        let target = self.three.locator.parse()?;
        let view = self.primary.open(false)?.backup_fixture_cutover(&target)?;
        self.checkpoint = view.checkpoint;
        self.mark(view.active_record)
    }

    fn mark(&self, active: Digest) -> TestResult {
        write_private(
            &self.home.join("marker").join("agent-onion-active-v1"),
            &[self.primary.anchor, active].concat(),
        )?;
        Ok(())
    }

    fn entry(&self) -> Value {
        json!({
            "scope": self.peer.scope, "recipient_public_key_hex": "",
            "authority_public_key_hex": data_encoding::HEXLOWER.encode(&self.peer.public),
            "authority_directory": self.peer.authority, "journal_directory": self.peer.journal,
            "recovery_directory": self.peer.exchange, "genesis": self.peer.genesis,
            "joined_record": self.primary.anchor, "genesis_high_water": 1,
            "joined_lineage": self.primary.anchor, "retained_checkpoint": self.peer.floor,
        })
    }

    fn roster(&self) -> PathBuf {
        self.primary.journal.join(ROSTER)
    }

    fn write_roster(&self, entry: Value) -> TestResult {
        let roster = json!({
            "version": VERSION, "anchor": self.primary.anchor, "required": [entry],
        });
        write_private(&self.roster(), &serde_json::to_vec(&roster)?)?;
        Ok(())
    }

    fn enroll(&self) -> TestResult {
        self.write_roster(self.entry())
    }

    fn recipients(&self) -> TestResult<Vec<recipients::Participant>> {
        Ok(vec![serde_json::from_value(self.entry())?])
    }

    fn options(&self, operation: Operation, generation: u64) -> Arguments {
        let sealed = !matches!(
            operation,
            Operation::ListRetired | Operation::DeleteRetired
        );
        Arguments {
            config: self.home.join("controller.json"),
            internal_probe: Some(self.home.join("probe.toml")),
            plane: Plane::Internal,
            service: SERVICE.into(),
            generation,
            backup_directory: sealed.then(|| self.home.join("encrypted")),
            initialize: false,
            confirm: None,
            operation,
        }
    }

    fn inventory(&self, recipients: Vec<recipients::Participant>) -> Result<Inventory> {
        Ok(Inventory {
            signer: self.primary.signer()?,
            genesis: self.primary.genesis.clone(),
            checkpoint: self.checkpoint,
            journal: self.primary.journal.clone(),
            marker: self.home.join("marker"),
            exchange: Some(self.primary.exchange.clone()),
            recipients,
            plan: None,
            publications: vec![self.one.clone(), self.three.clone()],
        })
    }

    fn run(&self, options: &Arguments, inputs: impl Fn() -> Result<()>) -> TestResult {
        let marker = self.home.join("marker");
        options.execute(
            &self.home,
            &marker,
            self.inventory(self.recipients()?)?,
            inputs,
        )?;
        Ok(())
    }

    /// The first backup of generation three.
    fn first(&self) -> Arguments {
        let mut options = self.options(Operation::Backup, 3);
        options.initialize = true;
        options
    }

    fn envelopes(&self) -> TestResult<usize> {
        Ok(fs::read_dir(self.home.join("encrypted"))?.count())
    }

    fn key(&self, storage: &Storage) -> PathBuf {
        storage
            .state
            .join("keystore/hss")
            .join(&storage.nickname)
            .join(ARTI_KEY)
    }

    /// Neither the archive, the custody nor the live key may change.
    fn refused(&self, case: &str, inputs: impl Fn() -> Result<()>) -> TestResult {
        let live = self.key(&self.three);
        let before = Zeroizing::new(fs::read(&live)?);
        assert!(self.run(&self.first(), inputs).is_err(), "{case}");
        assert_eq!(self.envelopes()?, 0, "{case}");
        assert!(!self.home.join(managed::DIRECTORY).exists(), "{case}");
        assert!(fs::read(&live)? == *before, "{case}");
        Ok(())
    }

    fn retired(&self, operation: Operation, confirm: Option<&str>) -> TestResult<Value> {
        let generation = if operation == Operation::ListRetired {
            3
        } else {
            1
        };
        let mut options = self.options(operation, generation);
        options.confirm = confirm.map(str::to_owned);
        Ok(retired::execute(
            &options,
            &self.home,
            &self.home.join("marker"),
            self.inventory(self.recipients()?)?,
            || Ok(()),
        )?)
    }

    fn standing(&self) -> TestResult<Value> {
        let report = self.retired(Operation::ListRetired, None)?;
        Ok(report["generations"][0]["state"].clone())
    }
}

#[test]
fn a_group_backup_restores_a_removed_key() -> TestResult {
    let fixture = Fixture::cut_over()?;
    fixture.run(&fixture.first(), || Ok(()))?;
    assert_eq!(fixture.envelopes()?, 1);
    let live = fixture.key(&fixture.three);
    let expected = Zeroizing::new(fs::read(&live)?);
    fs::remove_file(&live)?;
    let restore = fixture.options(Operation::Restore, 3);
    fs::rename(&fixture.peer.exchange, fixture.home.join("moved"))?;
    assert!(fixture.run(&restore, || Ok(())).is_err());
    assert!(!live.exists());
    fs::rename(fixture.home.join("moved"), &fixture.peer.exchange)?;
    fixture.run(&restore, || Ok(()))?;
    assert!(fs::read(&live)? == *expected);
    Ok(())
}

#[test]
fn a_missing_or_busy_peer_store_refuses_the_whole_backup() -> TestResult {
    let fixture = Fixture::cut_over()?;
    let peer = &fixture.peer;
    let moved = fixture.home.join("moved");
    for path in [
        &peer.exchange,
        &peer.journal,
        &peer.authority,
        &fixture.primary.exchange,
    ] {
        fs::rename(path, &moved)?;
        fixture.refused("missing directory", || Ok(()))?;
        fs::rename(&moved, path)?;
    }
    let owner = peer.open(false)?;
    fixture.refused("busy journal", || Ok(()))?;
    drop(owner);
    fixture.run(&fixture.first(), || Ok(()))
}

#[test]
fn an_unsettled_or_different_roster_refuses_the_whole_backup() -> TestResult {
    let fixture = Fixture::cut_over()?;
    let decision = fixture.primary.journal.join(DECISION);
    write_private(&decision, b"{}")?;
    fixture.refused("open group decision", || Ok(()))?;
    fs::remove_file(&decision)?;

    let mut changed = fixture.entry();
    changed["scope"]["enrollment_revision"] = 2.into();
    fixture.write_roster(changed.clone())?;
    fixture.refused("changed roster", || Ok(()))?;
    fs::remove_file(fixture.roster())?;
    fixture.refused("missing roster", || Ok(()))?;

    // The peer was dropped from the settings only.
    fixture.enroll()?;
    let marker = fixture.home.join("marker");
    let single = fixture.inventory(Vec::new())?;
    assert!(
        fixture
            .first()
            .execute(&fixture.home, &marker, single, || Ok(()))
            .is_err()
    );
    assert_eq!(fixture.envelopes()?, 0);

    let first = Cell::new(true);
    fixture.refused("roster changed during the call", || {
        if first.replace(false) {
            fixture
                .write_roster(changed.clone())
                .map_err(|_| "roster fixture")?;
        }
        Ok(())
    })?;
    fixture.enroll()?;
    let first = Cell::new(true);
    fixture.refused("exchange replaced during the call", || {
        if first.replace(false) {
            fs::rename(&fixture.peer.exchange, fixture.home.join("moved"))
                .map_err(|_| "exchange fixture")?;
            private_dirs(&fixture.peer.exchange).map_err(|_| "exchange fixture")?;
        }
        Ok(())
    })?;
    fixture.run(&fixture.first(), || Ok(()))
}

#[test]
fn a_peer_has_to_follow_every_commit_but_not_the_last_aborts() -> TestResult {
    let mut fixture = Fixture::new()?;
    fixture.enroll()?;
    fixture.advance()?;
    fixture.refused("missing commit", || Ok(()))?;

    let mut fixture = Fixture::cut_over()?;
    let mut owner = fixture.primary.open(false)?;
    owner.fixture_abort_at(&LATER.parse()?, 500)?;
    fixture.checkpoint = owner.current()?.checkpoint;
    drop(owner);
    fixture.run(&fixture.first(), || Ok(()))?;

    let fixture = Fixture::cut_over()?;
    fixture
        .peer
        .open(false)?
        .fixture_abort_at(&LATER.parse()?, 500)?;
    fixture.refused("foreign abort", || Ok(()))
}

#[test]
fn a_backup_from_before_the_peer_joined_stays_readable() -> TestResult {
    let fixture = Fixture::new()?;
    let mut options = fixture.options(Operation::Backup, 1);
    options.initialize = true;
    let marker = fixture.home.join("marker");
    // A single recipient needs neither a roster nor an exchange directory.
    let mut single = fixture.inventory(Vec::new())?;
    single.exchange = Some(fixture.home.join("absent"));
    options.execute(&fixture.home, &marker, single, || Ok(()))?;

    fixture.enroll()?;
    let live = fixture.key(&fixture.one);
    let expected = Zeroizing::new(fs::read(&live)?);
    fs::remove_file(&live)?;
    fixture.run(&fixture.options(Operation::Restore, 1), || Ok(()))?;
    assert!(fs::read(&live)? == *expected);
    fixture.run(&fixture.options(Operation::Backup, 1), || Ok(()))?;
    assert_eq!(fixture.envelopes()?, 1);
    Ok(())
}

#[test]
fn a_retired_key_waits_for_every_internal_peer() -> TestResult {
    let fixture = Fixture::cut_over()?;
    fixture.primary.confirm()?;
    assert_eq!(fixture.standing()?, "unconfirmed");
    for operation in [Operation::ArchiveRetired, Operation::DeleteRetired] {
        assert!(fixture.retired(operation, None).is_err());
    }
    assert!(fixture.key(&fixture.one).exists());
    fixture.peer.confirm()?;
    assert_eq!(fixture.standing()?, "retired");
    let preview = fixture.retired(Operation::DeleteRetired, None)?;
    let review = preview["review"].as_str().ok_or("missing review")?;
    let applied = fixture.retired(Operation::DeleteRetired, Some(review))?;
    assert_eq!(applied["applied"], true);
    assert!(!fixture.key(&fixture.one).exists());
    assert!(fixture.key(&fixture.three).exists());
    Ok(())
}

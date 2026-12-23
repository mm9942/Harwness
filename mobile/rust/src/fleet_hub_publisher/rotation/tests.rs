use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};

use super::*;
use crate::MobileFleetHubKeyPreparation;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const DRAIN: Duration = Duration::from_secs(600);

pub(in crate::fleet_hub_publisher) struct Fixture {
    _home: tempfile::TempDir,
    root: PathBuf,
    current: MobileFleetHubCandidate,
    pub(in crate::fleet_hub_publisher) local: PeerBinding,
}

impl Fixture {
    pub(in crate::fleet_hub_publisher) fn new(
        with_key: bool,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let root = home.path().join("no-backup");
        std::fs::create_dir(&root)?;
        let transport = vec![7; ML_DSA_65_PUBLIC_KEY_LEN];
        let fingerprint = node_key_fingerprint(&transport).ok_or("fingerprint")?;
        let pin = MobileFleetHubKeyPin {
            device_node_id: "enrolled-phone".into(),
            device_key_blake3: "11".repeat(32),
            hub_node_id: "independent-fleet-role".into(),
            transport_key_blake3: hex::encode(fingerprint),
            surrender_key_version: 1,
            surrender_key_blake3: "33".repeat(32),
        };
        let onion = local_identity::resolve_service(&root, GENESIS, None, &pin, true)?;
        if with_key {
            stored_key(&root, &pin, true)?;
        }
        let address_key = current_key(&root, &pin)?;
        Ok(Self {
            _home: home,
            root,
            local: PeerBinding {
                node: pin.hub_node_id.clone(),
                fingerprint,
                onion: onion.clone(),
            },
            current: MobileFleetHubCandidate {
                keys: MobileFleetHubKeyPreparation {
                    pin,
                    transport_public_key_hex: hex::encode(&transport),
                    surrender_public_key_hex: String::new(),
                },
                onion,
                address_key,
            },
        })
    }

    pub(in crate::fleet_hub_publisher) fn open(&self) -> Result<Option<Address>> {
        Address::open(&self.root, &self.current, "fleet", &self.local)
    }

    fn role(&self, name: &str) -> PathBuf {
        self.root.join(ROLE).join(name)
    }
}

fn candidate(address: &Address) -> Result<(LocatorGeneration, OnionLocator, [u8; 32])> {
    let offer = address.controller.pending()?.ok_or(RolloverError::Stale)?;
    Ok((
        LocatorGeneration::new(offer.offer.candidate.generation)
            .map_err(|_| RolloverError::Invalid)?,
        offer
            .offer
            .candidate
            .locator
            .parse()
            .map_err(|_| RolloverError::Invalid)?,
        offer.offer.commitment()?,
    ))
}

#[test]
fn without_an_address_key_the_role_has_no_rotation_state() -> TestResult {
    let fixture = Fixture::new(false)?;
    assert_eq!(fixture.current.address_key, None);
    assert!(fixture.open()?.is_none());
    assert!(!fixture.role(DIRECTORY).exists());
    assert!(!fixture.role(FLOOR_DIRECTORY).exists());
    Ok(())
}

#[test]
fn a_reserved_address_key_is_kept_and_never_generated_again() -> TestResult {
    let fixture = Fixture::new(true)?;
    let pin = &fixture.current.keys.pin;
    let original = fixture.current.address_key.clone().ok_or("key")?;
    let again = stored_key(&fixture.root, pin, true)?.ok_or("key")?;
    assert_eq!(public_key(&again), original);
    assert_ne!(
        original.public_key_hex,
        fixture.current.keys.transport_public_key_hex
    );

    std::fs::remove_file(fixture.role(DIRECTORY).join(KEY))?;
    for prepare in [false, true] {
        assert!(matches!(
            stored_key(&fixture.root, pin, prepare),
            Err(IdentityError::Unavailable)
        ));
    }
    assert!(fixture.open().is_err());
    Ok(())
}

#[test]
fn only_a_durable_change_moves_the_gate_and_a_marker_closes_the_old_address() -> TestResult {
    let fixture = Fixture::new(true)?;
    let address = fixture.open()?.ok_or("address")?;
    let genesis = address.active_route()?;
    assert_eq!(genesis.generation, LocatorGeneration::FIRST);
    assert_eq!(genesis.locator.to_string(), fixture.local.onion);
    assert_eq!(genesis.directory, fixture.role(GENESIS));
    assert!(address.replaced()?.is_none());

    address.prepare()?;
    let (generation, locator, digest) = candidate(&address)?;
    address.prepare()?;
    assert_eq!(candidate(&address)?.2, digest);
    assert_eq!(generation.get(), 2);
    assert_eq!(locator.port(), genesis.locator.port());
    assert_eq!(
        address.route(generation, locator.clone())?.directory,
        fixture.role("onion-g2")
    );
    assert!(address.serves(genesis.generation, &genesis.locator));
    assert!(!address.serves(generation, &locator));
    assert!(address.retire(genesis.generation).is_err());

    let revision = address.controller.snapshot()?.revision();
    address.controller.commit(revision, digest, DRAIN)?;
    assert!(address.serves(generation, &locator));
    assert!(address.serves(genesis.generation, &genesis.locator));
    assert!(!address.serves(genesis.generation, &locator));
    // The replaced address still runs, so no third one may start.
    assert!(matches!(address.prepare(), Err(RolloverError::Conflict)));

    address.retire(genesis.generation)?;
    assert!(!address.serves(genesis.generation, &genesis.locator));
    drop(address);

    // The drain time is not over yet, but the marker decides.
    let address = fixture.open()?.ok_or("address")?;
    assert_eq!(address.active_route()?.generation, generation);
    assert!(address.replaced()?.is_none());
    assert!(!address.serves(genesis.generation, &genesis.locator));
    assert!(matches!(
        address.route(genesis.generation, genesis.locator),
        Err(RolloverError::Stale)
    ));
    Ok(())
}

#[test]
fn a_restart_keeps_the_offer_and_an_aborted_address_never_returns() -> TestResult {
    let fixture = Fixture::new(true)?;
    let address = fixture.open()?.ok_or("address")?;
    address.prepare()?;
    let (generation, locator, digest) = candidate(&address)?;
    // The journal has one owner at a time.
    assert!(fixture.open().is_err());
    drop(address);

    let address = fixture.open()?.ok_or("address")?;
    assert_eq!(candidate(&address)?.2, digest);
    let revision = address.controller.snapshot()?.revision();
    address.controller.abort(revision, digest)?;
    address.retire(generation)?;
    assert!(matches!(
        address.route(generation, locator.clone()),
        Err(RolloverError::Stale)
    ));
    address.prepare()?;
    let (next, fresh, _) = candidate(&address)?;
    assert_eq!(next.get(), 3);
    assert_ne!(fresh, locator);
    Ok(())
}

#[test]
fn a_lost_floor_journal_or_identity_is_never_replaced() -> TestResult {
    for lost in [
        PathBuf::from(FLOOR_DIRECTORY).join(FLOOR),
        PathBuf::from(DIRECTORY).join(PINS),
    ] {
        let fixture = Fixture::new(true)?;
        let address = fixture.open()?.ok_or("address")?;
        address.prepare()?;
        drop(address);
        let lost = fixture.root.join(ROLE).join(lost);
        if lost.is_dir() {
            std::fs::remove_dir_all(&lost)?;
        } else {
            std::fs::remove_file(&lost)?;
        }
        assert!(fixture.open().is_err());
        assert!(!lost.exists());
    }

    let fixture = Fixture::new(true)?;
    let address = fixture.open()?.ok_or("address")?;
    address.prepare()?;
    let (generation, locator, _) = candidate(&address)?;
    std::fs::remove_dir_all(fixture.role("onion-g2").join("state"))?;
    assert!(address.route(generation, locator).is_err());
    Ok(())
}

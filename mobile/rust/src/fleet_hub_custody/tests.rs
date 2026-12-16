use harw_node_transport::{
    NodeVerifier, PinnedPeers, TRANSCRIPT_DOMAIN, TranscriptWrappedVerifier,
};

use super::*;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Default)]
struct MemoryVault(Mutex<VaultState>);

#[derive(Default)]
struct VaultState {
    record: Option<Vec<u8>>,
    material: Option<Zeroizing<Vec<u8>>>,
    create_attempts: usize,
    fail_creation: bool,
    fail_record: bool,
    fail_recovery: bool,
    fail_erasure: bool,
}

impl MobileFleetHubKeyStore for MemoryVault {
    fn read_record(&self) -> Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().record.clone())
    }

    fn write_record(&self, record: Vec<u8>) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        if state.fail_record {
            return Err(MobileFleetHubCustodyError::Storage);
        }
        state.record = Some(record);
        Ok(())
    }

    fn recover_material(&self, sink: Arc<MobileFleetHubKeyMaterialSink>) -> Result<()> {
        let state = self.0.lock().unwrap();
        if state.fail_recovery {
            return Err(MobileFleetHubCustodyError::Storage);
        }
        if let Some(material) = &state.material {
            sink.receive(material.to_vec())?;
        }
        Ok(())
    }

    fn create_material(&self, material: Vec<u8>) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        let material = Zeroizing::new(material);
        state.create_attempts += 1;
        if state.fail_creation {
            return Err(MobileFleetHubCustodyError::Storage);
        }
        if state.material.is_some() {
            return Err(MobileFleetHubCustodyError::Invalid);
        }
        state.material = Some(material);
        Ok(())
    }

    fn erase_material(&self) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        if state.fail_erasure {
            return Err(MobileFleetHubCustodyError::Storage);
        }
        state.material = None;
        Ok(())
    }
}

fn custody(vault: &Arc<MemoryVault>, device_seed: u8) -> TestResult<Arc<MobileFleetHubCustody>> {
    let (device, _) =
        crate::identity::restore_identity(&[device_seed; SEED_BYTES], "fixture".into())?;
    Ok(Arc::new(MobileFleetHubCustody {
        device: DevicePin::from_enrollment(&device)?,
        storage: vault.clone(),
    }))
}

fn prepared(custody: &MobileFleetHubCustody) -> TestResult<MobileFleetHubKeyPreparation> {
    let MobileFleetHubKeyState::KeysStored { preparation } = custody.prepare_keys()? else {
        return Err("public preparation unavailable".into());
    };
    Ok(preparation)
}

fn pinned_fixture(
    preparation: &MobileFleetHubKeyPreparation,
) -> TestResult<(PeerBinding, SurrenderVerifier)> {
    let transport = hex::decode(&preparation.transport_public_key_hex)?;
    let surrender = hex::decode(&preparation.surrender_public_key_hex)?;
    let binding = PeerBinding {
        node: preparation.pin.hub_node_id.clone(),
        fingerprint: node_key_fingerprint(&transport).ok_or("bad transport key")?,
        onion: "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into(),
    };
    Ok((
        binding,
        SurrenderVerifier::new(SURRENDER_VERSION, surrender)?,
    ))
}

#[test]
fn distinct_device_and_role_pins_survive_a_custody_restart() -> TestResult {
    let vault = Arc::new(MemoryVault::default());
    let core = MobileCore::new(vec![4; SEED_BYTES], "fixture".into())?;
    let first = core.fleet_hub_key_custody(vault.clone())?;
    assert_eq!(first.key_state()?, MobileFleetHubKeyState::Empty);
    let public = prepared(&first)?;
    assert_eq!(core.enrollment().node_id, public.pin.device_node_id);
    assert_ne!(
        core.enrollment().public_key_hex,
        public.transport_public_key_hex
    );
    assert_ne!(public.pin.device_node_id, public.pin.hub_node_id);
    assert_ne!(
        public.pin.device_key_blake3,
        public.pin.transport_key_blake3
    );
    assert_ne!(
        public.pin.surrender_key_blake3,
        public.pin.transport_key_blake3
    );
    assert_eq!(public.transport_public_key_hex.len(), 1952 * 2);
    assert_eq!(public.surrender_public_key_hex.len(), 2592 * 2);
    drop(first);
    drop(core);

    let restarted = custody(&vault, 4)?;
    assert_eq!(prepared(&restarted)?, public);
    assert_eq!(vault.0.lock().unwrap().create_attempts, 1);
    Ok(())
}

#[test]
fn changed_device_is_denied_without_rewriting_or_erasing_the_old_candidate() -> TestResult {
    let vault = Arc::new(MemoryVault::default());
    let old = custody(&vault, 7)?;
    let pin = prepared(&old)?.pin;
    let replacement = custody(&vault, 8)?;
    assert_eq!(
        replacement.key_state(),
        Err(MobileFleetHubCustodyError::DeviceChanged)
    );
    assert_eq!(
        replacement.prepare_keys(),
        Err(MobileFleetHubCustodyError::DeviceChanged)
    );
    assert_eq!(
        replacement.withdraw_keys(pin.clone()),
        Err(MobileFleetHubCustodyError::DeviceChanged)
    );
    assert_eq!(prepared(&old)?.pin, pin);
    assert_eq!(vault.0.lock().unwrap().create_attempts, 1);
    Ok(())
}

#[test]
fn missing_material_retires_the_original_pin_and_transient_errors_leave_it_alone() -> TestResult {
    let vault = Arc::new(MemoryVault::default());
    let original = custody(&vault, 3)?;
    let prior = prepared(&original)?;
    vault.0.lock().unwrap().fail_recovery = true;
    assert_eq!(
        original.key_state(),
        Err(MobileFleetHubCustodyError::Storage)
    );
    vault.0.lock().unwrap().fail_recovery = false;
    assert_eq!(prepared(&original)?, prior);

    vault.0.lock().unwrap().material = None;
    let retired = MobileFleetHubKeyState::Retired {
        pin: prior.pin,
        cause: MobileFleetHubKeyRetirement::KeyLost,
    };
    assert_eq!(original.key_state()?, retired);
    assert_eq!(custody(&vault, 3)?.prepare_keys()?, retired);
    assert_eq!(vault.0.lock().unwrap().create_attempts, 1);
    Ok(())
}

#[test]
fn failed_creation_keeps_exact_reservation_and_never_automatically_replaces_it() -> TestResult {
    let vault = Arc::new(MemoryVault::default());
    vault.0.lock().unwrap().fail_creation = true;
    let initial = custody(&vault, 9)?;
    assert_eq!(
        initial.prepare_keys(),
        Err(MobileFleetHubCustodyError::Storage)
    );
    let bytes = vault
        .0
        .lock()
        .unwrap()
        .record
        .clone()
        .ok_or("reservation missing")?;
    let reserved: Record = serde_json::from_slice(&bytes)?;
    vault.0.lock().unwrap().fail_creation = false;

    assert_eq!(
        custody(&vault, 9)?.prepare_keys()?,
        MobileFleetHubKeyState::Retired {
            pin: reserved.pin,
            cause: MobileFleetHubKeyRetirement::KeyLost,
        }
    );
    assert_eq!(vault.0.lock().unwrap().create_attempts, 1);
    Ok(())
}

#[test]
fn purpose_mismatch_and_old_device_seed_fail_before_use() -> TestResult {
    let vault = Arc::new(MemoryVault::default());
    let current = custody(&vault, 11)?;
    let mut device_material = Zeroizing::new(MATERIAL_TAG.to_vec());
    device_material.extend_from_slice(&[11; SEED_BYTES]);
    device_material.extend_from_slice(&[19; SEED_BYTES]);
    assert_eq!(
        RoleKeys::restore(&device_material)?.public(&current.device),
        Err(MobileFleetHubCustodyError::KeyLost)
    );

    let public = prepared(&current)?;
    assert_ne!(
        public.pin.surrender_key_blake3,
        public.pin.transport_key_blake3
    );
    vault.0.lock().unwrap().material = Some(Zeroizing::new(vec![
        99;
        MATERIAL_TAG.len()
            + 2 * SEED_BYTES
    ]));
    assert_eq!(
        current.key_state()?,
        MobileFleetHubKeyState::Retired {
            pin: public.pin,
            cause: MobileFleetHubKeyRetirement::KeyLost,
        }
    );
    Ok(())
}

#[test]
fn exact_withdrawal_can_erase_keys_when_the_marker_write_fails() -> TestResult {
    let vault = Arc::new(MemoryVault::default());
    let current = custody(&vault, 21)?;
    let pin = prepared(&current)?.pin;
    vault.0.lock().unwrap().fail_record = true;
    assert_eq!(
        current.withdraw_keys(pin.clone()),
        Err(MobileFleetHubCustodyError::Storage)
    );
    assert!(vault.0.lock().unwrap().material.is_none());
    vault.0.lock().unwrap().fail_record = false;
    assert_eq!(
        current.key_state()?,
        MobileFleetHubKeyState::Retired {
            pin,
            cause: MobileFleetHubKeyRetirement::KeyLost,
        }
    );
    Ok(())
}

#[tokio::test]
async fn enrolled_pin_binder_uses_transport_domain_and_retirement_fences_old_signers() -> TestResult
{
    let vault = Arc::new(MemoryVault::default());
    let current = custody(&vault, 13)?;
    let public = prepared(&current)?;
    let (binding, surrender) = pinned_fixture(&public)?;
    let empty = custody(&Arc::new(MemoryVault::default()), 13)?;
    assert!(matches!(
        empty.bind_candidate_keys(&binding, &surrender),
        Err(MobileFleetHubCustodyError::NotPrepared)
    ));
    let mut foreign_pin = binding.clone();
    foreign_pin.fingerprint[0] ^= 1;
    assert!(matches!(
        current.bind_candidate_keys(&foreign_pin, &surrender),
        Err(MobileFleetHubCustodyError::PinMismatch)
    ));
    let foreign_surrender = SurrenderVerifier::new(SURRENDER_VERSION, vec![7; 2592])?;
    assert!(matches!(
        current.bind_candidate_keys(&binding, &foreign_surrender),
        Err(MobileFleetHubCustodyError::PinMismatch)
    ));
    let signer = current.bind_candidate_keys(&binding, &surrender)?;
    assert_eq!(signer.local.node_id().as_str(), binding.node);
    assert_eq!(signer.surrender.key_version(), SURRENDER_VERSION);
    assert!(
        signer
            .local
            .signer
            .sign(b"artifact or enrollment data")
            .await
            .is_err()
    );
    let raw = [TRANSCRIPT_DOMAIN, b"fixture"].concat();
    let signature = signer.local.signer.sign(&raw).await?;
    let mut peers = PinnedPeers::new();
    peers.pin_identity(&signer.local.identity)?;
    assert!(
        TranscriptWrappedVerifier::for_service(peers.clone())
            .verify(signer.local.node_id(), &raw, &signature)
            .is_err()
    );
    TranscriptWrappedVerifier::new(peers).verify(signer.local.node_id(), &raw, &signature)?;

    let mut wrong = public.pin.clone();
    wrong.surrender_key_version += 1;
    assert_eq!(
        current.withdraw_keys(wrong),
        Err(MobileFleetHubCustodyError::PinMismatch)
    );
    vault.0.lock().unwrap().fail_erasure = true;
    assert_eq!(
        current.withdraw_keys(public.pin.clone()),
        Err(MobileFleetHubCustodyError::Storage)
    );
    assert!(signer.local.signer.sign(&raw).await.is_err());
    vault.0.lock().unwrap().fail_erasure = false;
    let retired = MobileFleetHubKeyState::Retired {
        pin: public.pin.clone(),
        cause: MobileFleetHubKeyRetirement::Withdrawn,
    };
    assert_eq!(custody(&vault, 13)?.key_state()?, retired);
    assert_eq!(current.withdraw_keys(public.pin)?, retired);
    assert!(vault.0.lock().unwrap().material.is_none());
    Ok(())
}

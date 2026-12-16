//! Dedicated Android fleet hub key custody. Publication, enrollment, and
//! candidate readiness belong to the independently authorized fleet runtime.

use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex, MutexGuard},
};

use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING, PqdsaKeyPair};
use harw_cloud_gateway::fleet::{
    FleetError, PeerBinding, SurrenderSignFuture, SurrenderSigner, SurrenderTranscript,
    SurrenderVerifier,
};
use harw_node_transport::{
    LocalNode, NodeIdentity, NodeSigner, SignFuture, SignerError, TranscriptWrappedSigner,
    node_key_fingerprint,
};
use harw_onion::OnionLocator;
use harw_types::NodeId;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{DeviceEnrollment, MobileCore, identity::sign_mobile_node};

const VERSION: u32 = 1;
const SURRENDER_VERSION: NonZeroU32 = NonZeroU32::MIN;
const MATERIAL_TAG: &[u8] = b"HARW-HUB-KEYS-1";
const SEED_BYTES: usize = 32;
const MAX_RECORD_BYTES: usize = 2048;
static CUSTODY: Mutex<()> = Mutex::new(());

type Result<T> = std::result::Result<T, MobileFleetHubCustodyError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MobileFleetHubCustodyError {
    #[error("The hub key store is unavailable")]
    Storage,
    #[error("The saved hub key record cannot be verified")]
    Invalid,
    #[error("The hub key material is no longer available")]
    KeyLost,
    #[error("No hub keys have been prepared")]
    NotPrepared,
    #[error("The saved hub keys belong to a different device identity")]
    DeviceChanged,
    #[error("These hub keys have been retired")]
    Retired,
    #[error("The independently pinned candidate keys do not match this device")]
    PinMismatch,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for MobileFleetHubCustodyError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Storage
    }
}

/// Internal platform custody adapter for exactly one fixed hub-role slot.
/// Only the public preparation is returned to the calling UI.
#[uniffi::export(with_foreign)]
pub trait MobileFleetHubKeyStore: Send + Sync {
    fn read_record(&self) -> Result<Option<Vec<u8>>>;
    fn write_record(&self, record: Vec<u8>) -> Result<()>;
    fn recover_material(&self, sink: Arc<MobileFleetHubKeyMaterialSink>) -> Result<()>;
    fn create_material(&self, material: Vec<u8>) -> Result<()>;
    fn erase_material(&self) -> Result<()>;
}

/// A receiver consumed by one custody read. Kotlin can wipe its temporary
/// plaintext immediately after depositing it. The sink never returns bytes.
#[derive(uniffi::Object)]
pub struct MobileFleetHubKeyMaterialSink {
    material: Mutex<MaterialDelivery>,
}

enum MaterialDelivery {
    Waiting,
    Received(Zeroizing<Vec<u8>>),
    Closed,
}

#[uniffi::export]
impl MobileFleetHubKeyMaterialSink {
    pub fn receive(&self, material: Vec<u8>) -> Result<()> {
        let material = Zeroizing::new(material);
        if material.len() != MATERIAL_TAG.len() + 2 * SEED_BYTES
            || !material.starts_with(MATERIAL_TAG)
        {
            return Err(MobileFleetHubCustodyError::KeyLost);
        }
        let mut slot = self
            .material
            .lock()
            .map_err(|_| MobileFleetHubCustodyError::Storage)?;
        if !matches!(*slot, MaterialDelivery::Waiting) {
            return Err(MobileFleetHubCustodyError::Invalid);
        }
        *slot = MaterialDelivery::Received(material);
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct MobileFleetHubKeyPin {
    pub device_node_id: String,
    pub device_key_blake3: String,
    pub hub_node_id: String,
    pub transport_key_blake3: String,
    pub surrender_key_version: u32,
    pub surrender_key_blake3: String,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubKeyPreparation {
    pub pin: MobileFleetHubKeyPin,
    pub transport_public_key_hex: String,
    pub surrender_public_key_hex: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum MobileFleetHubKeyRetirement {
    Withdrawn,
    KeyLost,
}

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Enum)]
pub enum MobileFleetHubKeyState {
    Empty,
    KeysStored {
        preparation: MobileFleetHubKeyPreparation,
    },
    Retired {
        pin: MobileFleetHubKeyPin,
        cause: MobileFleetHubKeyRetirement,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    pin: MobileFleetHubKeyPin,
    retired: Option<MobileFleetHubKeyRetirement>,
}

#[derive(Clone)]
struct DevicePin {
    node: String,
    fingerprint: String,
}

impl DevicePin {
    fn from_enrollment(enrollment: &DeviceEnrollment) -> Result<Self> {
        let public = hex::decode(&enrollment.public_key_hex)
            .map_err(|_| MobileFleetHubCustodyError::Invalid)?;
        let fingerprint =
            node_key_fingerprint(&public).ok_or(MobileFleetHubCustodyError::Invalid)?;
        Ok(Self {
            node: enrollment.node_id.clone(),
            fingerprint: hex::encode(fingerprint),
        })
    }

    fn owns(&self, pin: &MobileFleetHubKeyPin) -> bool {
        pin.device_node_id == self.node && pin.device_key_blake3 == self.fingerprint
    }
}

struct RoleKeys {
    transport: PqdsaKeyPair,
    surrender: PqdsaKeyPair,
}

impl RoleKeys {
    fn generate_material() -> Result<Zeroizing<Vec<u8>>> {
        let mut material = Zeroizing::new(vec![0; MATERIAL_TAG.len() + 2 * SEED_BYTES]);
        let (tag, seeds) = material.split_at_mut(MATERIAL_TAG.len());
        tag.copy_from_slice(MATERIAL_TAG);
        aws_lc_rs::rand::fill(seeds).map_err(|_| MobileFleetHubCustodyError::Storage)?;
        Ok(material)
    }

    fn restore(material: &[u8]) -> Result<Self> {
        let seeds = material
            .strip_prefix(MATERIAL_TAG)
            .filter(|seeds| seeds.len() == 2 * SEED_BYTES)
            .ok_or(MobileFleetHubCustodyError::KeyLost)?;
        let (transport, surrender) = seeds.split_at(SEED_BYTES);
        if transport == surrender
            || transport.iter().all(|byte| *byte == 0)
            || surrender.iter().all(|byte| *byte == 0)
        {
            return Err(MobileFleetHubCustodyError::KeyLost);
        }
        Ok(Self {
            transport: PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, transport)
                .map_err(|_| MobileFleetHubCustodyError::KeyLost)?,
            surrender: PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, surrender)
                .map_err(|_| MobileFleetHubCustodyError::KeyLost)?,
        })
    }

    fn public(&self, device: &DevicePin) -> Result<MobileFleetHubKeyPreparation> {
        let transport = self.transport.public_key().as_ref();
        let surrender = self.surrender.public_key().as_ref();
        let transport_fingerprint = hex::encode(
            node_key_fingerprint(transport).ok_or(MobileFleetHubCustodyError::KeyLost)?,
        );
        if transport_fingerprint == device.fingerprint {
            return Err(MobileFleetHubCustodyError::KeyLost);
        }
        Ok(MobileFleetHubKeyPreparation {
            pin: MobileFleetHubKeyPin {
                device_node_id: device.node.clone(),
                device_key_blake3: device.fingerprint.clone(),
                hub_node_id: hub_node_id(&transport_fingerprint),
                transport_key_blake3: transport_fingerprint,
                surrender_key_version: SURRENDER_VERSION.get(),
                surrender_key_blake3: blake3::hash(surrender).to_hex().to_string(),
            },
            transport_public_key_hex: hex::encode(transport),
            surrender_public_key_hex: hex::encode(surrender),
        })
    }
}

/// No runtime or role grant is installed by owning this object.
#[derive(uniffi::Object)]
pub struct MobileFleetHubCustody {
    device: DevicePin,
    storage: Arc<dyn MobileFleetHubKeyStore>,
}

#[uniffi::export]
impl MobileCore {
    pub fn fleet_hub_key_custody(
        &self,
        storage: Arc<dyn MobileFleetHubKeyStore>,
    ) -> Result<Arc<MobileFleetHubCustody>> {
        Ok(Arc::new(MobileFleetHubCustody {
            device: DevicePin::from_enrollment(&self.enrollment())?,
            storage,
        }))
    }
}

#[uniffi::export]
impl MobileFleetHubCustody {
    /// An explicit local action. The public pin is reserved before attempting
    /// the secret write, so an uncertain write can never rotate the candidate.
    pub fn prepare_keys(&self) -> Result<MobileFleetHubKeyState> {
        let _lock = custody_lock()?;
        let state = self.inspect()?;
        if state != MobileFleetHubKeyState::Empty {
            return Ok(state);
        }
        let material = RoleKeys::generate_material()?;
        let preparation = RoleKeys::restore(&material)?.public(&self.device)?;
        let record = Record {
            version: VERSION,
            pin: preparation.pin.clone(),
            retired: None,
        };
        self.persist(&record)?;
        self.storage.create_material(material.to_vec())?;
        self.inspect()
    }

    pub fn key_state(&self) -> Result<MobileFleetHubKeyState> {
        let _lock = custody_lock()?;
        self.inspect()
    }

    /// Withdraw this exact local pin. A durable retirement fences previously
    /// constructed signers even when erasing the ciphertext has to be retried.
    pub fn withdraw_keys(&self, expected: MobileFleetHubKeyPin) -> Result<MobileFleetHubKeyState> {
        let _lock = custody_lock()?;
        let mut record = self
            .record()?
            .ok_or(MobileFleetHubCustodyError::PinMismatch)?;
        if record.pin != expected {
            return Err(MobileFleetHubCustodyError::PinMismatch);
        }
        let cause = record
            .retired
            .unwrap_or(MobileFleetHubKeyRetirement::Withdrawn);
        let saved = if record.retired.is_none() {
            record.retired = Some(cause);
            self.persist(&record)
        } else {
            Ok(())
        };
        // A confirmed withdrawal can still erase the role keys if writing
        // the tombstone fails, just as a tombstone fences a failed erasure.
        let erased = self.storage.erase_material();
        saved?;
        erased?;
        Ok(MobileFleetHubKeyState::Retired {
            pin: record.pin,
            cause,
        })
    }
}

/// Inputs for the existing FleetRuntime hub constructor. The caller still
/// needs the exact HubStore, current trust and authenticated Onion carrier.
pub struct FleetHubRoleInputs {
    pub local: LocalNode,
    pub surrender: Arc<dyn SurrenderSigner>,
}

impl MobileFleetHubCustody {
    /// Native-only adapter for the independent, configured role pins. These
    /// checks bind custody to that configuration and provide no enrolled role.
    pub fn bind_candidate_keys(
        self: &Arc<Self>,
        binding: &PeerBinding,
        surrender_pin: &SurrenderVerifier,
    ) -> Result<FleetHubRoleInputs> {
        let preparation = match self.key_state()? {
            MobileFleetHubKeyState::KeysStored { preparation } => preparation,
            MobileFleetHubKeyState::Empty => return Err(MobileFleetHubCustodyError::NotPrepared),
            MobileFleetHubKeyState::Retired {
                cause: MobileFleetHubKeyRetirement::KeyLost,
                ..
            } => {
                return Err(MobileFleetHubCustodyError::KeyLost);
            }
            MobileFleetHubKeyState::Retired { .. } => {
                return Err(MobileFleetHubCustodyError::Retired);
            }
        };
        let locator: OnionLocator = binding
            .onion
            .parse()
            .map_err(|_| MobileFleetHubCustodyError::PinMismatch)?;
        let transport = hex::decode(&preparation.transport_public_key_hex)
            .map_err(|_| MobileFleetHubCustodyError::Invalid)?;
        let surrender = hex::decode(&preparation.surrender_public_key_hex)
            .map_err(|_| MobileFleetHubCustodyError::Invalid)?;
        if !binding.valid()
            || locator.to_string() != binding.onion
            || binding.node != preparation.pin.hub_node_id
            || node_key_fingerprint(&transport) != Some(binding.fingerprint)
            || surrender_pin.version() != SURRENDER_VERSION
            || surrender_pin.public_key() != surrender
        {
            return Err(MobileFleetHubCustodyError::PinMismatch);
        }
        let node = NodeId::try_from_str(&binding.node)
            .map_err(|_| MobileFleetHubCustodyError::PinMismatch)?;
        let signer = PinnedRoleSigner {
            custody: Arc::clone(self),
            pin: preparation.pin,
        };
        Ok(FleetHubRoleInputs {
            local: LocalNode::new(
                NodeIdentity {
                    node_id: node,
                    key_ref: "mobile-fleet-hub-role/v1".into(),
                    public_key: transport,
                },
                Arc::new(TranscriptWrappedSigner::new(signer.clone())),
            ),
            surrender: Arc::new(signer),
        })
    }

    fn inspect(&self) -> Result<MobileFleetHubKeyState> {
        let Some(mut record) = self.record()? else {
            if self.recover()?.is_some() {
                return Err(MobileFleetHubCustodyError::Invalid);
            }
            return Ok(MobileFleetHubKeyState::Empty);
        };
        if let Some(cause) = record.retired {
            return Ok(MobileFleetHubKeyState::Retired {
                pin: record.pin,
                cause,
            });
        }
        match self.keys(&mut record)? {
            Some((_, preparation)) => Ok(MobileFleetHubKeyState::KeysStored { preparation }),
            None => Ok(MobileFleetHubKeyState::Retired {
                pin: record.pin,
                cause: MobileFleetHubKeyRetirement::KeyLost,
            }),
        }
    }

    fn with_current<T>(
        &self,
        expected: &MobileFleetHubKeyPin,
        use_keys: impl FnOnce(RoleKeys) -> Result<T>,
    ) -> Result<T> {
        let _lock = custody_lock()?;
        let mut record = self
            .record()?
            .ok_or(MobileFleetHubCustodyError::PinMismatch)?;
        if &record.pin != expected {
            return Err(MobileFleetHubCustodyError::PinMismatch);
        }
        if record.retired.is_some() {
            return Err(MobileFleetHubCustodyError::Retired);
        }
        let (keys, _) = self
            .keys(&mut record)?
            .ok_or(MobileFleetHubCustodyError::KeyLost)?;
        use_keys(keys)
    }

    fn keys(
        &self,
        record: &mut Record,
    ) -> Result<Option<(RoleKeys, MobileFleetHubKeyPreparation)>> {
        let result = (|| {
            let material = self.recover()?.ok_or(MobileFleetHubCustodyError::KeyLost)?;
            let keys = RoleKeys::restore(&material)?;
            let preparation = keys.public(&self.device)?;
            if preparation.pin != record.pin {
                return Err(MobileFleetHubCustodyError::KeyLost);
            }
            Ok((keys, preparation))
        })();
        match result {
            Ok(keys) => Ok(Some(keys)),
            Err(MobileFleetHubCustodyError::KeyLost) => {
                record.retired = Some(MobileFleetHubKeyRetirement::KeyLost);
                self.persist(record)?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn record(&self) -> Result<Option<Record>> {
        let Some(bytes) = self.storage.read_record()? else {
            return Ok(None);
        };
        if bytes.is_empty() || bytes.len() > MAX_RECORD_BYTES {
            return Err(MobileFleetHubCustodyError::Invalid);
        }
        let record: Record =
            serde_json::from_slice(&bytes).map_err(|_| MobileFleetHubCustodyError::Invalid)?;
        if record.version != VERSION
            || !is_pin(&record.pin.device_key_blake3)
            || !is_pin(&record.pin.transport_key_blake3)
            || !is_pin(&record.pin.surrender_key_blake3)
            || record.pin.device_key_blake3 == record.pin.transport_key_blake3
            || record.pin.surrender_key_version != SURRENDER_VERSION.get()
            || record.pin.hub_node_id != hub_node_id(&record.pin.transport_key_blake3)
            || NodeId::try_from_str(&record.pin.device_node_id).is_err()
        {
            return Err(MobileFleetHubCustodyError::Invalid);
        }
        if !self.device.owns(&record.pin) {
            return Err(MobileFleetHubCustodyError::DeviceChanged);
        }
        Ok(Some(record))
    }

    fn persist(&self, record: &Record) -> Result<()> {
        let bytes = serde_json::to_vec(record).map_err(|_| MobileFleetHubCustodyError::Invalid)?;
        self.storage.write_record(bytes)
    }

    fn recover(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let sink = Arc::new(MobileFleetHubKeyMaterialSink {
            material: Mutex::new(MaterialDelivery::Waiting),
        });
        let result = self.storage.recover_material(Arc::clone(&sink));
        let mut slot = sink
            .material
            .lock()
            .map_err(|_| MobileFleetHubCustodyError::Storage)?;
        let delivery = std::mem::replace(&mut *slot, MaterialDelivery::Closed);
        result?;
        match delivery {
            MaterialDelivery::Waiting => Ok(None),
            MaterialDelivery::Received(material) => Ok(Some(material)),
            MaterialDelivery::Closed => Err(MobileFleetHubCustodyError::Invalid),
        }
    }
}

fn custody_lock() -> Result<MutexGuard<'static, ()>> {
    CUSTODY
        .lock()
        .map_err(|_| MobileFleetHubCustodyError::Storage)
}

fn hub_node_id(transport_fingerprint: &str) -> String {
    format!("fleet-hub-{}", &transport_fingerprint[..32])
}

fn is_pin(pin: &str) -> bool {
    pin.len() == 64
        && pin
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && pin.bytes().any(|byte| byte != b'0')
}

#[derive(Clone)]
struct PinnedRoleSigner {
    custody: Arc<MobileFleetHubCustody>,
    pin: MobileFleetHubKeyPin,
}

impl NodeSigner for PinnedRoleSigner {
    fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move {
            self.custody
                .with_current(&self.pin, |keys| {
                    sign_mobile_node(&keys.transport, transcript)
                        .map_err(|_| MobileFleetHubCustodyError::Storage)
                })
                .map_err(|_| SignerError::new("fleet hub transport key unavailable"))
        })
    }
}

impl SurrenderSigner for PinnedRoleSigner {
    fn key_version(&self) -> NonZeroU32 {
        SURRENDER_VERSION
    }

    fn sign<'a>(&'a self, transcript: &'a SurrenderTranscript) -> SurrenderSignFuture<'a> {
        Box::pin(async move {
            self.custody
                .with_current(&self.pin, |keys| {
                    transcript
                        .sign_in_process(&keys.surrender)
                        .map_err(|_| MobileFleetHubCustodyError::Storage)
                })
                .map_err(|error| match error {
                    MobileFleetHubCustodyError::Storage => FleetError::Unavailable,
                    _ => FleetError::Denied,
                })
        })
    }
}

#[cfg(test)]
mod tests;

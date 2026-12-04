//! Local custody and lifecycle for an explicitly provisioned ChildInfo grant.

use std::{
    fs::Metadata, future::Future, io::Read as _, os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf}, pin::Pin,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
};

use harw_node_listener::internal_probe::{ChildInfoAttemptRegistration, InternalProbeIntake};
use harw_protocol::e2ee::{child_info::SealedChildInfo, credential::MESSAGE_PUBLIC_KEY_BYTES};
use harw_session_driver::HarwCoreRuntime;
use harw_session_host::SessionHost;
use harw_session_remote::endpoint_credentials::{
    ChildInfoTranscriptReference, SealedMessageSigner, SealedRecipientKey,
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, WorkId};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{
    ConfigPin, MAX_CONFIG, owned_directory,
    child_info_recipient::{self, ChildInfoOwner, Grant, RecipientKeys},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    grant: Grant,
    job_root: PathBuf,
    lease_commitment: ContentDigest,
}

struct AttemptOwner {
    host: SessionHost,
    runtime: Arc<HarwCoreRuntime>,
    work_id: WorkId,
    jobs: JobStore,
    root_identity: (u64, u64),
    commitment: ContentDigest,
    settings_pin: Arc<ConfigPin>,
    pins: [ConfigPin; 7],
    withdrawn: AtomicBool,
}

impl AttemptOwner {
    fn custody_current(&self) -> bool {
        self.settings_pin.current()
            && directory_identity(self.jobs.root()).is_ok_and(|id| id == self.root_identity)
            && self.pins.iter().all(ConfigPin::current)
    }
}

impl ChildInfoOwner for AttemptOwner {
    fn is_current(&self, grant: &Grant) -> bool {
        if self.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        let current = self.host.admits_owner_epoch(grant.owner_epoch)
            && self.custody_current()
            && self.jobs.get(&self.work_id).is_ok_and(|job| {
                job.scope.tenant().as_str() == grant.tenant.as_str()
                    && job.scope.workspace().as_str() == grant.workspace.as_str()
                    && job.admits_endpoint_attempt(
                        grant.attempt.get(), grant.grant_revision.get(), self.commitment,
                        jiff::Timestamp::now(),
                    )
            })
            && directory_identity(self.jobs.root()).is_ok_and(|id| id == self.root_identity);
        if !current {
            self.withdrawn.store(true, Ordering::Release);
        }
        !self.withdrawn.load(Ordering::Acquire)
    }

    fn with_live_attempt<T>(&self, grant: &Grant, effect: impl FnOnce() -> T) -> Option<T> {
        if !self.is_current(grant) {
            return None;
        }
        self.host.with_live_owner_epoch(grant.owner_epoch, || {
            self.jobs.with_admitted_endpoint_attempt(
                &self.work_id, grant.attempt.get(), grant.grant_revision.get(), self.commitment,
                |job| {
                    (job.scope.tenant().as_str() == grant.tenant.as_str()
                        && job.scope.workspace().as_str() == grant.workspace.as_str()
                        && self.custody_current()).then(effect)
                },
            ).ok().flatten().flatten()
        }).flatten()
    }

    fn identify(&self, grant: &Grant, info: &SealedChildInfo<'_>) -> Option<ContentDigest> {
        self.runtime.sealed_child_info_digest(
            &grant.root, &grant.sender.session, &grant.recipient.session, info,
        )
    }

    fn enqueue(&self, grant: &Grant, info: &SealedChildInfo<'_>, expected: ContentDigest) -> bool {
        self.runtime.post_sealed_child_info(
            &grant.root, &grant.sender.session, &grant.recipient.session, info, expected,
        )
    }

    fn has_committed<'a>(
        &'a self, grant: &'a Grant, evidence: &'a ChildInfoTranscriptReference,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send + 'a>> {
        Box::pin(async move {
            self.runtime.has_committed_child_info(
                &grant.sender.session, &grant.recipient.session, &evidence.item,
                evidence.result_digest,
            ).await.map_err(|_| ())
        })
    }
}

pub(super) fn register(
    path: &Path, intake: &InternalProbeIntake, settings_pin: Arc<ConfigPin>,
    host: SessionHost, runtime: Arc<HarwCoreRuntime>,
) -> Result<ChildInfoAttemptRegistration, String> {
    let directory = path.parent().ok_or("ChildInfo settings need a private directory")?;
    owned_directory(directory)?;
    let (config_pin, raw) = read_pin(path, MAX_CONFIG)?;
    let settings: Settings = toml::from_str(
        std::str::from_utf8(&raw).map_err(|_| "invalid ChildInfo settings")?,
    ).map_err(|_| "invalid ChildInfo settings")?;
    let (sender_pin, sender_transport) = read_pin(
        &directory.join("sender-transport.pub"), harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN as u64,
    )?;
    let (issuer_pin, issuer) = read_pin(&directory.join("issuer.pub"), MESSAGE_PUBLIC_KEY_BYTES as u64)?;
    let (sender_credential_pin, sender_credential) = read_pin(&directory.join("sender.credential"), 8192)?;
    let (recipient_credential_pin, recipient_credential) = read_pin(&directory.join("recipient.credential"), 8192)?;
    let (signer_pin, signer_seed) = read_pin(&directory.join("recipient-signing.seed"), 32)?;
    let (recipient_pin, recipient_seed) = read_pin(&directory.join("recipient-encryption.seed"), 32)?;

    let grant = settings.grant;
    let keys = RecipientKeys {
        issuer: issuer.as_slice().try_into().map_err(|_| "invalid ChildInfo issuer key")?,
        sender_credential: sender_credential.to_vec(),
        recipient_credential: recipient_credential.to_vec(),
        signer: SealedMessageSigner::from_seed(
            grant.recipient.signing_version,
            signer_seed.as_slice().try_into().map_err(|_| "invalid ChildInfo signer seed")?,
        ).map_err(|_| "ChildInfo signer unavailable")?,
        recipient: SealedRecipientKey::from_seed(
            grant.recipient.recipient_version,
            recipient_seed.as_slice().try_into().map_err(|_| "invalid ChildInfo recipient seed")?,
        ).map_err(|_| "ChildInfo recipient unavailable")?,
    };

    let work_id = WorkId::try_from_str(&grant.work_id).map_err(|_| "invalid ChildInfo work identity")?;
    if settings.lease_commitment.as_bytes() == &[0; 32] {
        return Err("invalid ChildInfo lease commitment".into());
    }
    let owner = AttemptOwner {
        host, runtime, work_id, root_identity: directory_identity(&settings.job_root)?,
        jobs: JobStore::new(&settings.job_root), commitment: settings.lease_commitment,
        settings_pin,
        pins: [
            config_pin, sender_pin, issuer_pin, sender_credential_pin, recipient_credential_pin,
            signer_pin, recipient_pin,
        ],
        withdrawn: AtomicBool::new(false),
    };
    child_info_recipient::register(intake, grant, sender_transport.to_vec(), keys, owner)
}

fn read_pin(path: &Path, max: u64) -> Result<(ConfigPin, Zeroizing<Vec<u8>>), String> {
    let pin = ConfigPin::open(path)?;
    let mut bytes = Zeroizing::new(Vec::new());
    (&pin.file).take(max + 1).read_to_end(&mut bytes)
        .map_err(|_| "ChildInfo grant material unavailable")?;
    if bytes.len() as u64 > max || !pin.current() {
        return Err("ChildInfo grant material changed or exceeded its limit".into());
    }
    Ok((pin, bytes))
}

fn directory_identity(path: &Path) -> Result<(u64, u64), String> {
    owned_directory(path)?;
    path.metadata().map(|m: Metadata| (m.dev(), m.ino()))
        .map_err(|_| "ChildInfo job directory unavailable".into())
}

//! Local custody and lifecycle for an explicitly provisioned ChildInfo grant.

use std::{
    fs::Metadata,
    future::Future,
    io::Read as _,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_config::infrastructure_toml::InfrastructureSection;
use harw_node_listener::internal_probe::{ChildInfoAttemptRegistration, InternalProbeIntake};
use harw_protocol::e2ee::{
    child_info::SealedChildInfo,
    credential::{EndpointKeyReference, MESSAGE_PUBLIC_KEY_BYTES},
};
use harw_session_driver::HarwCoreRuntime;
use harw_session_host::SessionHost;
use harw_session_remote::endpoint_credentials::{
    ChildInfoTranscriptReference, EndpointUse, SealedMessageSigner, SealedRecipientKey,
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, WorkId};
use serde::Deserialize;
use zeroize::Zeroizing;

#[cfg(feature = "onion-child-info-broker")]
use harw_node_transport::{LocalNode, node_key_fingerprint};
#[cfg(feature = "onion-child-info-broker")]
use harw_onion::{
    OnionClient, OnionClientConfig, OnionLocator, OnionServiceId,
    rotation::{LocatorGeneration, LocatorVersion},
};
#[cfg(feature = "onion-child-info-broker")]
use harw_session_remote::internal_probe::{ChildInfoBrokerTarget, InternalProbeTarget};
#[cfg(feature = "onion-child-info-broker")]
use harw_types::NodeId;

use super::{
    ConfigPin, MAX_CONFIG,
    child_info_recipient::{self, ChildInfoOwner, Grant, RecipientKeys},
    owned_directory,
};

#[path = "child_info_local/live.rs"]
pub(super) mod live;
#[path = "child_info_local/maintenance.rs"]
mod maintenance;
pub(crate) use maintenance::recipient_journal;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    grant: Grant,
    job_root: PathBuf,
    lease_commitment: ContentDigest,
    #[serde(default)]
    channels: Option<PathBuf>,
    /// Restrict this direct registration to receipts for one exact sealed wire.
    #[serde(default)]
    receipt_only: Option<ContentDigest>,
    /// One exact AuthHub key that replaces `recipient-signing.seed`. Sealed
    /// route only. The decryption key stays in `recipient-encryption.seed`.
    #[serde(default)]
    signing_key: Option<EndpointKeyReference>,
    /// AuthHub access for `signing_key` and nothing else.
    #[serde(default)]
    infrastructure: Option<InfrastructureSection>,
    #[cfg(feature = "onion-child-info-broker")]
    #[serde(default)]
    broker: Option<BrokerSettings>,
}

impl Settings {
    fn parse(raw: &[u8]) -> Result<Self, String> {
        let settings: Self =
            toml::from_str(std::str::from_utf8(raw).map_err(|_| "invalid ChildInfo settings")?)
                .map_err(|_| "invalid ChildInfo settings")?;
        child_info_recipient::DirectAccess::new(settings.receipt_only)?;
        if settings.channels.is_none()
            && (settings.grant.journal.as_os_str().is_empty()
                || settings.grant.checkpoint_floor.as_os_str().is_empty())
        {
            return Err("sealed ChildInfo requires an independent ledger and checkpoint".into());
        }
        if settings.receipt_only.is_some() && settings.channels.is_some() {
            return Err("Internal attempt channels cannot extend receipt-only access".into());
        }
        if settings.signing_key.is_some() != settings.infrastructure.is_some()
            || settings
                .infrastructure
                .as_ref()
                .is_some_and(|section| section.auth_socket.is_none())
        {
            return Err("ChildInfo signing_key requires its own AuthHub socket".into());
        }
        if settings.signing_key.is_some() && settings.channels.is_some() {
            return Err("Internal attempt channels require a signing seed file".into());
        }
        #[cfg(feature = "onion-child-info-broker")]
        if (settings.receipt_only.is_some() || settings.channels.is_some())
            && settings.broker.is_some()
        {
            return Err(
                "ChildInfo receipt_only and attempt channels require direct registration".into(),
            );
        }
        Ok(settings)
    }
}

pub(in crate::session_listener) struct Registration {
    _guard: RegistrationGuard,
}

enum RegistrationGuard {
    Direct {
        _registration: ChildInfoAttemptRegistration,
    },
    #[cfg(feature = "onion-child-info-broker")]
    Broker {
        _task: child_info_recipient::broker::Recovery,
    },
}

impl Registration {
    pub(super) fn direct(registration: ChildInfoAttemptRegistration) -> Self {
        Self {
            _guard: RegistrationGuard::Direct {
                _registration: registration,
            },
        }
    }

    #[cfg(feature = "onion-child-info-broker")]
    pub(super) fn broker(task: child_info_recipient::broker::Recovery) -> Self {
        Self {
            _guard: RegistrationGuard::Broker { _task: task },
        }
    }
}

pub(super) enum PreparedRegistration {
    Direct(ChildInfoAttemptRegistration),
    #[cfg(feature = "onion-child-info-broker")]
    Broker(Box<PreparedBroker>),
}

#[cfg(feature = "onion-child-info-broker")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrokerSettings {
    service_id: String,
    locator: String,
    locator_generation: u64,
    node: NodeId,
    key_fingerprint: ContentDigest,
    mailbox: ContentDigest,
    outbound_directory: PathBuf,
}

#[cfg(feature = "onion-child-info-broker")]
pub(super) struct PreparedBroker {
    recipient: child_info_recipient::broker::BrokerRecipient<AttemptOwner>,
    target: ChildInfoBrokerTarget,
    tor: OnionClientConfig,
}

#[cfg(feature = "onion-child-info-broker")]
impl PreparedBroker {
    pub(super) async fn start(
        self: Box<Self>,
        identity: LocalNode,
    ) -> Result<child_info_recipient::broker::Recovery, String> {
        let Self {
            recipient,
            target,
            tor,
        } = *self;
        let client = tokio::task::spawn_blocking(move || OnionClient::launch(&tor))
            .await
            .map_err(|_| "ChildInfo broker outbound transport interrupted")?
            .map_err(|_| "ChildInfo broker outbound transport unavailable")?;
        recipient.start(client, target, identity)
    }
}

#[cfg(feature = "onion-child-info-broker")]
impl BrokerSettings {
    fn prepare(
        self,
        directory: &Path,
        grant: &Grant,
    ) -> Result<(ChildInfoBrokerTarget, OnionClientConfig, ConfigPin), String> {
        let (pin, key) = read_pin(
            &directory.join("broker-transport.pub"),
            harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN as u64,
        )?;
        let fingerprint = node_key_fingerprint(&key).ok_or("invalid ChildInfo broker key")?;
        if fingerprint != *self.key_fingerprint.as_bytes()
            || self.node == grant.sender.node
            || self.node == grant.recipient.node
            || self.key_fingerprint == grant.sender.transport_key
            || self.key_fingerprint == grant.recipient.transport_key
        {
            return Err("ChildInfo broker requires an independent transport pin".into());
        }
        let service =
            OnionServiceId::new(self.service_id).map_err(|_| "invalid ChildInfo broker service")?;
        let generation = LocatorGeneration::new(self.locator_generation)
            .map_err(|_| "invalid ChildInfo broker locator generation")?;
        let locator = self
            .locator
            .parse::<OnionLocator>()
            .map_err(|_| "invalid ChildInfo broker locator")?;
        let probe = InternalProbeTarget::new(
            service,
            LocatorVersion::new(generation, locator),
            self.node,
            key.to_vec(),
        )
        .map_err(|_| "invalid ChildInfo broker pin")?;
        let target = ChildInfoBrokerTarget::new(probe, *self.mailbox.as_bytes())
            .map_err(|_| "invalid ChildInfo broker mailbox")?;
        let (state, cache) = super::private_publisher_paths(&self.outbound_directory)?;
        Ok((target, OnionClientConfig::new(state, cache), pin))
    }
}

struct AttemptOwner {
    endpoint_approval: Option<harw_session_remote::endpoint_credentials::EndpointApprovalPin>,
    host: SessionHost,
    runtime: Arc<HarwCoreRuntime>,
    work_id: WorkId,
    jobs: JobStore,
    root_identity: (u64, u64),
    commitment: ContentDigest,
    channels: Option<child_info_recipient::Channels>,
    settings_pin: Arc<ConfigPin>,
    pins: Vec<ConfigPin>,
    #[cfg(feature = "onion-child-info-broker")]
    broker_pin: Option<ConfigPin>,
    withdrawn: AtomicBool,
}

impl AttemptOwner {
    fn custody_current(&self) -> bool {
        if self
            .endpoint_approval
            .as_ref()
            .is_some_and(|pin| !pin.current())
        {
            return false;
        }
        #[cfg(feature = "onion-child-info-broker")]
        if !self.broker_pin.as_ref().is_none_or(ConfigPin::current) {
            return false;
        }
        self.settings_pin.current()
            && directory_identity(self.jobs.root()).is_ok_and(|id| id == self.root_identity)
            && self.pins.iter().all(ConfigPin::current)
    }
}

impl ChildInfoOwner for AttemptOwner {
    fn channels(&self) -> Option<&child_info_recipient::Channels> {
        self.channels.as_ref()
    }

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
                        grant.attempt.get(),
                        grant.grant_revision.get(),
                        self.commitment,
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
        if !self.is_current(grant) || !crate::embedded_uia::gateway_mounted() {
            return None;
        }
        self.host
            .with_live_owner_epoch(grant.owner_epoch, || {
                self.jobs
                    .with_admitted_endpoint_attempt(
                        &self.work_id,
                        grant.attempt.get(),
                        grant.grant_revision.get(),
                        self.commitment,
                        |job| {
                            (job.scope.tenant().as_str() == grant.tenant.as_str()
                                && job.scope.workspace().as_str() == grant.workspace.as_str()
                                && self.custody_current())
                            .then(effect)
                        },
                    )
                    .ok()
                    .flatten()
                    .flatten()
            })
            .flatten()
    }

    fn identify(&self, grant: &Grant, info: &SealedChildInfo<'_>) -> Option<ContentDigest> {
        self.runtime.sealed_child_info_digest(
            &grant.root,
            &grant.sender.session,
            &grant.recipient.session,
            info,
        )
    }

    fn enqueue(&self, grant: &Grant, info: &SealedChildInfo<'_>, expected: ContentDigest) -> bool {
        self.runtime.post_sealed_child_info(
            &grant.root,
            &grant.sender.session,
            &grant.recipient.session,
            info,
            expected,
        )
    }

    fn has_committed<'a>(
        &'a self,
        grant: &'a Grant,
        evidence: &'a ChildInfoTranscriptReference,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send + 'a>> {
        Box::pin(async move {
            self.runtime
                .has_committed_child_info(
                    &grant.sender.session,
                    &grant.recipient.session,
                    &evidence.item,
                    evidence.result_digest,
                )
                .await
                .map_err(|_| ())
        })
    }
}

pub(super) fn prepare(
    path: &Path,
    intake: &InternalProbeIntake,
    settings_pin: Arc<ConfigPin>,
    host: SessionHost,
    runtime: Arc<HarwCoreRuntime>,
) -> Result<PreparedRegistration, String> {
    prepare_grant(path, intake, settings_pin, host, runtime, false)
}

fn prepare_grant(
    path: &Path,
    intake: &InternalProbeIntake,
    settings_pin: Arc<ConfigPin>,
    host: SessionHost,
    runtime: Arc<HarwCoreRuntime>,
    require_channels: bool,
) -> Result<PreparedRegistration, String> {
    let directory = path
        .parent()
        .ok_or("ChildInfo settings need a private directory")?;
    owned_directory(directory)?;
    let (config_pin, raw) = read_pin(path, MAX_CONFIG)?;
    let settings = Settings::parse(&raw)?;
    if require_channels
        && (settings.channels.is_none()
            || !runtime.admits_sealed_child_info(
                &settings.grant.root,
                &settings.grant.sender.session,
                &settings.grant.recipient.session,
            ))
    {
        return Err("dynamic registration requires a direct, active, channel-granted child".into());
    }
    let (sender_pin, sender_transport) = read_pin(
        &directory.join("sender-transport.pub"),
        harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN as u64,
    )?;
    let (issuer_pin, issuer) = read_pin(
        &directory.join("issuer.pub"),
        MESSAGE_PUBLIC_KEY_BYTES as u64,
    )?;
    let (sender_credential_pin, sender_credential) =
        read_pin(&directory.join("sender.credential"), 8192)?;
    let (recipient_credential_pin, recipient_credential) =
        read_pin(&directory.join("recipient.credential"), 8192)?;
    let grant = settings.grant;
    let signer_path = directory.join("recipient-signing.seed");
    let (signer_pin, signer) = match (&settings.signing_key, &settings.infrastructure) {
        (None, _) => {
            let (pin, seed) = read_pin(&signer_path, 32)?;
            let signer = SealedMessageSigner::from_seed(
                grant.recipient.signing_version,
                seed.as_slice()
                    .try_into()
                    .map_err(|_| "invalid ChildInfo signer seed")?,
            )
            .map_err(|_| "ChildInfo signer unavailable")?;
            (Some(pin), signer)
        }
        (Some(reference), Some(infrastructure)) => {
            // Two possible sources of one key would leave its custody unclear.
            if !std::fs::symlink_metadata(&signer_path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                return Err("ChildInfo signing_key excludes a signing seed file".into());
            }
            let signer = crate::admin::endpoint_credentials::service_signer(
                reference,
                grant.recipient.signing_version,
                infrastructure,
            )?;
            (None, signer)
        }
        (Some(_), None) => return Err("ChildInfo signer unavailable".into()),
    };
    #[cfg(feature = "onion-child-info-broker")]
    let (broker, broker_pin) = match settings.broker {
        Some(settings) => {
            let (target, tor, pin) = settings.prepare(directory, &grant)?;
            (Some((target, tor)), Some(pin))
        }
        None => (None, None),
    };
    let direct = child_info_recipient::DirectKeys {
        issuer: issuer
            .as_slice()
            .try_into()
            .map_err(|_| "invalid ChildInfo issuer key")?,
        sender_credential: sender_credential.to_vec(),
        recipient_credential: recipient_credential.to_vec(),
        signer,
    };

    let work_id =
        WorkId::try_from_str(&grant.work_id).map_err(|_| "invalid ChildInfo work identity")?;
    if settings.lease_commitment.as_bytes() == &[0; 32] {
        return Err("invalid ChildInfo lease commitment".into());
    }
    let channels = settings
        .channels
        .as_deref()
        .map(|path| {
            child_info_recipient::Channels::load(
                path,
                &grant,
                runtime.clone(),
                &settings.job_root,
                settings.lease_commitment,
            )
        })
        .transpose()?;
    let jobs = JobStore::new(&settings.job_root);
    let mut pins = vec![
        config_pin,
        sender_pin,
        issuer_pin,
        sender_credential_pin,
        recipient_credential_pin,
    ];
    pins.extend(signer_pin);
    let mut owner = AttemptOwner {
        endpoint_approval: None,
        channels,
        host,
        runtime,
        work_id,
        root_identity: directory_identity(jobs.root())?,
        jobs,
        commitment: settings.lease_commitment,
        settings_pin,
        pins,
        #[cfg(feature = "onion-child-info-broker")]
        broker_pin,
        withdrawn: AtomicBool::new(false),
    };
    if owner.channels.is_some() {
        return child_info_recipient::register_direct(
            intake,
            grant,
            sender_transport.to_vec(),
            direct,
            owner,
        )
        .map(PreparedRegistration::Direct);
    }
    owner.endpoint_approval = Some(maintenance::pin_pair(path, &grant, &direct)?);
    if settings.signing_key.is_some() {
        let now = u64::try_from(jiff::Timestamp::now().as_millisecond())
            .map_err(|_| "ChildInfo clock unavailable")?;
        let (_, recipient) = child_info_recipient::credentials_for(
            &grant,
            &direct.issuer,
            &direct.sender_credential,
            &direct.recipient_credential,
            now,
            EndpointUse::SealedControl,
        )?;
        if !direct.signer.matches_credential(&recipient) {
            return Err("ChildInfo signing_key differs from the recipient credential".into());
        }
    }
    let (recipient_pin, recipient_seed) =
        read_pin(&directory.join("recipient-encryption.seed"), 32)?;
    owner.pins.push(recipient_pin);
    let keys = RecipientKeys {
        issuer: direct.issuer,
        sender_credential: direct.sender_credential,
        recipient_credential: direct.recipient_credential,
        signer: direct.signer,
        recipient: SealedRecipientKey::from_seed(
            grant.recipient.recipient_version,
            recipient_seed
                .as_slice()
                .try_into()
                .map_err(|_| "invalid ChildInfo recipient seed")?,
        )
        .map_err(|_| "ChildInfo recipient unavailable")?,
    };
    #[cfg(feature = "onion-child-info-broker")]
    if let Some((target, tor)) = broker {
        let recipient = child_info_recipient::broker::BrokerRecipient::prepare(
            intake,
            grant,
            &sender_transport,
            keys,
            owner,
        )?;
        return Ok(PreparedRegistration::Broker(Box::new(PreparedBroker {
            recipient,
            target,
            tor,
        })));
    }
    child_info_recipient::register(
        intake,
        grant,
        sender_transport.to_vec(),
        keys,
        owner,
        settings.receipt_only,
    )
    .map(PreparedRegistration::Direct)
}

fn read_pin(path: &Path, max: u64) -> Result<(ConfigPin, Zeroizing<Vec<u8>>), String> {
    let pin = ConfigPin::open(path)?;
    let mut bytes = Zeroizing::new(Vec::new());
    (&pin.file)
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "ChildInfo grant material unavailable")?;
    if bytes.len() as u64 > max || !pin.current() {
        return Err("ChildInfo grant material changed or exceeded its limit".into());
    }
    Ok((pin, bytes))
}

fn directory_identity(path: &Path) -> Result<(u64, u64), String> {
    owned_directory(path)?;
    path.metadata()
        .map(|m: Metadata| (m.dev(), m.ino()))
        .map_err(|_| "ChildInfo job directory unavailable".into())
}

#[cfg(test)]
mod tests {
    use harw_protocol::e2ee::credential::EndpointKeyPurpose;

    use super::{ContentDigest, Settings};

    fn settings(options: &str) -> Result<Settings, String> {
        let digest = ContentDigest::of(b"fixture");
        let raw = format!(
            r#"
job_root = "jobs"
lease_commitment = "{digest}"
{options}
[grant]
issuer = "issuer"
issuer_version = 1
deployment = "deployment"
tenant = "tenant"
workspace = "workspace"
root = "parent"
context_id = "{digest}"
grant_revision = 1
policy_revision = 1
work_id = "work"
attempt = 1
owner_epoch = 1
valid_until_ms = 9
journal = "journal"
checkpoint_floor = "floor"
[grant.sender]
session = "child"
node = "source"
transport_key = "{digest}"
credential = "{digest}"
signing_version = 1
recipient_version = 1
revision = 1
role = {{ kind = "runtime", instance = "worker", work_id = "work", attempt = 1 }}
[grant.recipient]
session = "parent"
node = "target"
transport_key = "{digest}"
credential = "{digest}"
signing_version = 1
recipient_version = 1
revision = 1
role = {{ kind = "owner" }}
"#
        );
        Settings::parse(raw.as_bytes())
    }

    #[test]
    fn receipt_only_requires_an_explicit_nonzero_digest() -> Result<(), String> {
        let pin = ContentDigest::of(b"sealed frame");
        assert_eq!(settings("")?.receipt_only, None);
        assert_eq!(
            settings(&format!(r#"receipt_only = "{pin}""#))?.receipt_only,
            Some(pin)
        );
        for invalid in ["false", "true", "1", "[]", r#""""#, r#""short""#] {
            assert!(settings(&format!("receipt_only = {invalid}")).is_err());
        }
        assert!(settings(&format!(r#"receipt_only = "{:064}""#, 0)).is_err());
        Ok(())
    }

    #[test]
    fn a_signing_key_needs_its_version_an_auth_socket_and_the_sealed_route() -> Result<(), String> {
        let digest = ContentDigest::of(b"public key");
        let key = |purpose: &str, version: &str| {
            format!(
                "signing_key = {{ purpose = \"{purpose}\", key = \"owner\", \
                 {version} public_key = \"{digest}\" }}\n"
            )
        };
        let signing = "sealed-message-signing";
        let valid = key(signing, "version = 1,");
        let hub = "infrastructure = { auth_socket = \"/run/hub.sock\" }\n";
        let mounted = settings(&format!("{valid}{hub}"))?;
        assert!(mounted.signing_key.is_some_and(|key| {
            key.admits(
                EndpointKeyPurpose::SealedMessageSigning,
                std::num::NonZeroU32::MIN,
            )
        }));
        assert!(settings("")?.signing_key.is_none());
        for refused in [
            valid.clone(),
            hub.to_owned(),
            format!("{valid}infrastructure = {{}}\n"),
            format!("{valid}{hub}channels = \"/private/channels.toml\"\n"),
            format!("{}{hub}", key(signing, "")),
            format!("{}{hub}", key("node-identity", "version = 1,")),
            format!("{valid}{hub}recipient_key = \"owner\"\n"),
        ] {
            assert!(settings(&refused).is_err(), "{refused}");
        }
        Ok(())
    }

    #[test]
    fn receipt_only_cannot_be_combined_with_broker() {
        let pin = ContentDigest::of(b"sealed frame");
        let broker = format!(
            r#"
[broker]
service_id = "service"
locator = "locator"
locator_generation = 1
node = "broker"
key_fingerprint = "{pin}"
mailbox = "{pin}"
outbound_directory = "outbound"
"#
        );
        assert_eq!(
            settings(&broker).is_ok(),
            cfg!(feature = "onion-child-info-broker")
        );
        assert!(settings(&format!(r#"receipt_only = "{pin}"{broker}"#)).is_err());
    }
}

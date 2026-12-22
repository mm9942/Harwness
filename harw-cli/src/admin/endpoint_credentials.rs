//! Offline issuing of endpoint keys and credentials with separate purposes.
//! One key signs credentials, and every endpoint gets its own signing key and
//! its own recipient key. No private key is ever printed. This command
//! activates no attempt and approves no storage.
//!
//! [`service_signer`] is the second source of a message signing key: one exact
//! key version held by the AuthHub.

use std::{
    io::{Read as _, Write as _},
    num::{NonZeroU32, NonZeroU64},
    os::fd::AsFd as _,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use harw_config::infrastructure_toml::InfrastructureSection;
use harw_fsutil::{OpenMode, entry_type_at, mkdir_at, open_beneath};
use harw_infra_client::{AuthHubClient, KeyProfile, KeyRef, KeyState};
use harw_protocol::e2ee::{
    SealedControlPlane,
    credential::{
        EndpointKeyPurpose, EndpointKeyReference, EndpointPurposes, EndpointRole,
        MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS, MESSAGE_PUBLIC_KEY_BYTES, MESSAGE_SIGNING_NAMESPACE,
        issuer_scope_commitment,
    },
};
use harw_session_remote::endpoint_credentials::{
    EndpointEnrollment, EndpointIssue, EndpointIssuer, EndpointIssuerPin, EndpointScope,
    EndpointUse, SealedMessageKey, SealedMessageSigner, SealedRecipientKey,
};
use harw_types::{ContentDigest, NodeId, SessionId};
use rustix::fs::{RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::onion_rollover::PrivateDirectory;

const UNAVAILABLE: &str =
    "Endpunktschlüssel nicht verfügbar. Private Verzeichnisse und Dateirechte prüfen.";
const INVALID: &str = "Angaben für die Ausstellung sind ungültig. Nichts wurde veröffentlicht.";
const ISSUER_INVALID: &str = "Ausstellerverzeichnis ist unvollständig oder verändert.";
const NESTED: &str = "Ziel und Ausstellerverzeichnis müssen getrennt liegen.";
const EXISTS: &str = "Ziel besteht bereits. Nichts wurde geändert.";
const INTERRUPTED: &str = "Für dieses Ziel besteht ein unterbrochener Lauf. Vorläufiges Verzeichnis prüfen und ein neues Ziel wählen.";
const BUSY: &str = "Zielverzeichnis wird gerade verwendet.";
const CHANGED: &str =
    "Prüfkennung passt nicht zu den aktuellen Angaben. Die Vorschau erneut prüfen.";
const RANDOMNESS: &str = "Kein sicherer Zufall verfügbar.";
const SYNC: &str = "Dauerhaftes Speichern fehlgeschlagen. Vorläufiges Verzeichnis prüfen.";
const NOT_PUBLISHED: &str = "Veröffentlichung ohne Ersetzen fehlgeschlagen.";
const UNCONFIRMED: &str = "Veröffentlicht, aber nicht abschließend geprüft. Ziel prüfen, nicht löschen und nicht erneut ausstellen.";
const OUTPUT: &str = "Ausgabe fehlgeschlagen. Vor einem weiteren Lauf das Ziel prüfen.";

const PENDING: &str = ".harw-endpoint-pending-";
const ISSUER_SEED: &str = "issuer.seed";
const ISSUER_PUBLIC: &str = "issuer.pub";
const ISSUER_RECORD: &str = "issuer.json";
const SENDER: &str = "sender";
const RECIPIENT: &str = "recipient";
const SENDER_CREDENTIAL: &str = "sender.credential";
const RECIPIENT_CREDENTIAL: &str = "recipient.credential";
const SEED_BYTES: usize = 32;
const MAX_RECORD_BYTES: usize = 4096;
const MAX_CREDENTIAL_BYTES: usize = 8192;
const MAX_REQUEST_BYTES: usize = 64 * 1024;

const ISSUER_FORMAT: u32 = 1;
const PLANE: SealedControlPlane = SealedControlPlane::AgentInternal;
const PLANE_LABEL: &str = "agent-internal";
const ISSUER_CONFIRM_DOMAIN: &[u8] = b"harw.admin.endpoint-issuer/v1\0";
const PAIR_CONFIRM_DOMAIN: &[u8] = b"harw.admin.endpoint-pair/v1\0";
const BRIDGE_THREAD_NAME: &str = "endpoint-key-service";

type Result<T> = std::result::Result<T, &'static str>;
type Seed = Zeroizing<[u8; SEED_BYTES]>;

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct Arguments {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
enum Operation {
    /// Legt einen eigenen Ausstellerschlüssel für genau eine Installation und einen Mandanten an.
    Issuer(IssuerOptions),
    /// Erzeugt frische Schlüssel und Nachweise für Sender und Empfänger.
    Pair(PairOptions),
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
struct IssuerOptions {
    /// Absoluter Pfad des neuen Ausstellerverzeichnisses in einem privaten Verzeichnis.
    #[arg(long)]
    directory: PathBuf,
    /// Name des Ausstellers, wie ihn die Freigaben nennen.
    #[arg(long)]
    issuer: String,
    /// Version des Ausstellerschlüssels.
    #[arg(long)]
    issuer_version: NonZeroU32,
    /// Kennung der Installation.
    #[arg(long)]
    deployment: String,
    /// Kennung des Mandanten.
    #[arg(long)]
    tenant: String,
    /// Exakte Prüfkennung der Vorschau. Ohne sie wird nichts angelegt.
    #[arg(long)]
    confirm: Option<ContentDigest>,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
struct PairOptions {
    /// Absoluter Pfad des Ausstellerverzeichnisses.
    #[arg(long)]
    issuer_directory: PathBuf,
    /// Absoluter Pfad des neuen Zielverzeichnisses in einem privaten Verzeichnis.
    #[arg(long)]
    directory: PathBuf,
    /// Absoluter Pfad der privaten Anforderung im TOML-Format. Sie enthält nur öffentliche Angaben.
    #[arg(long)]
    request: PathBuf,
    /// Exakte Prüfkennung der Vorschau. Ohne sie wird nichts angelegt.
    #[arg(long)]
    confirm: Option<ContentDigest>,
}

impl Arguments {
    pub(super) fn run(self) -> std::result::Result<(), String> {
        let now_ms =
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| UNAVAILABLE)?;
        let report = self.operation.execute(now_ms)?;
        writeln!(std::io::stdout().lock(), "{report}").map_err(|_| OUTPUT)?;
        Ok(())
    }
}

impl Operation {
    fn execute(&self, now_ms: u64) -> Result<Value> {
        match self {
            Self::Issuer(options) => options.execute(),
            Self::Pair(options) => options.execute(now_ms),
        }
    }
}

/// Public description beside the issuer seed. The seed must reproduce it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssuerRecord {
    format: u32,
    issuer: String,
    issuer_version: NonZeroU32,
    deployment: String,
    tenant: String,
    plane: String,
    public_key: ContentDigest,
}

impl IssuerRecord {
    fn scope(&self) -> EndpointScope<'_> {
        scope(&self.deployment, &self.tenant)
    }

    fn pin<'a>(&'a self, key: &EndpointIssuer) -> Result<EndpointIssuerPin<'a>> {
        EndpointIssuerPin::from_public_key(
            self.scope(),
            &self.issuer,
            self.issuer_version,
            key.public_key(),
        )
        .map_err(|_| ISSUER_INVALID)
    }

    fn load(directory: &Directory) -> Result<(Self, EndpointIssuer)> {
        let record: Self =
            serde_json::from_slice(&directory.read(ISSUER_RECORD, MAX_RECORD_BYTES)?)
                .map_err(|_| ISSUER_INVALID)?;
        let key = EndpointIssuer::from_seed(
            record.scope(),
            &record.issuer,
            record.issuer_version,
            &*directory.seed(ISSUER_SEED)?,
        )
        .map_err(|_| ISSUER_INVALID)?;
        let public = directory.read(ISSUER_PUBLIC, MESSAGE_PUBLIC_KEY_BYTES)?;
        if record.format != ISSUER_FORMAT
            || record.plane != PLANE_LABEL
            || public.as_slice() != key.public_key()
            || record.public_key != ContentDigest::of(key.public_key())
        {
            return Err(ISSUER_INVALID);
        }
        Ok((record, key))
    }
}

impl IssuerOptions {
    fn execute(&self) -> Result<Value> {
        let destination = Destination::new(&self.directory)?;
        if ![&self.issuer, &self.deployment, &self.tenant]
            .into_iter()
            .all(|name| is_identifier(name))
        {
            return Err(INVALID);
        }
        let confirm = confirmation(
            ISSUER_CONFIRM_DOMAIN,
            &(
                &self.issuer,
                self.issuer_version,
                &self.deployment,
                &self.tenant,
                PLANE_LABEL,
                &destination.path,
            ),
        )?;
        destination.require_free(&Directory::open(&destination.parent)?)?;
        let mut report = json!({
            "operation": "issuer",
            "state": "review",
            "confirm": confirm,
            "issuer_version": self.issuer_version,
        });
        let Some(approved) = self.confirm else {
            return Ok(report);
        };
        if approved != confirm {
            return Err(CHANGED);
        }

        let seed = fresh_seed()?;
        let key = EndpointIssuer::from_seed(
            scope(&self.deployment, &self.tenant),
            &self.issuer,
            self.issuer_version,
            &seed,
        )
        .map_err(|_| INVALID)?;
        let record = IssuerRecord {
            format: ISSUER_FORMAT,
            issuer: self.issuer.clone(),
            issuer_version: self.issuer_version,
            deployment: self.deployment.clone(),
            tenant: self.tenant.clone(),
            plane: PLANE_LABEL.to_owned(),
            public_key: ContentDigest::of(key.public_key()),
        };
        let encoded = serde_json::to_vec(&record).map_err(|_| INVALID)?;
        destination.publish(
            |directory| {
                directory.write(ISSUER_SEED, &seed[..])?;
                directory.write(ISSUER_PUBLIC, key.public_key())?;
                directory.write(ISSUER_RECORD, &encoded)
            },
            |directory| {
                let (stored, _) = IssuerRecord::load(directory)?;
                if stored != record {
                    return Err(ISSUER_INVALID);
                }
                Ok(())
            },
            // Every input is an argument of this run and cannot change.
            || Ok(()),
        )?;
        report["state"] = json!("published");
        report["issuer_key"] = json!(record.public_key);
        Ok(report)
    }
}

/// Owner-reviewed public facts of both endpoints. It never carries a key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    purposes: Vec<Purpose>,
    owner_epoch: NonZeroU64,
    policy_revision: NonZeroU64,
    valid_from_ms: NonZeroU64,
    valid_until_ms: NonZeroU64,
    sender: Endpoint,
    recipient: Endpoint,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Purpose {
    SealedControl,
    Direct,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    session: SessionId,
    node: NodeId,
    transport_key: ContentDigest,
    signing_version: NonZeroU32,
    recipient_version: NonZeroU32,
    revision: NonZeroU64,
    serial: NonZeroU64,
    role: Role,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Role {
    Owner,
    Runtime {
        instance: String,
        work_id: String,
        attempt: NonZeroU32,
    },
}

impl Purpose {
    const fn bit(self) -> u8 {
        match self {
            Self::SealedControl => EndpointPurposes::SEALED_CONTROL,
            Self::Direct => EndpointPurposes::DIRECT,
        }
    }

    const fn use_case(self) -> EndpointUse {
        match self {
            Self::SealedControl => EndpointUse::SealedControl,
            Self::Direct => EndpointUse::Direct,
        }
    }
}

impl Endpoint {
    fn names_are_valid(&self) -> bool {
        is_identifier(self.session.as_str())
            && is_identifier(self.node.as_str())
            && match &self.role {
                Role::Owner => true,
                Role::Runtime {
                    instance, work_id, ..
                } => is_identifier(instance) && is_identifier(work_id),
            }
    }

    fn role(&self, owner_epoch: NonZeroU64) -> EndpointRole {
        let owner_epoch = owner_epoch.get();
        match &self.role {
            Role::Owner => EndpointRole::Owner { epoch: owner_epoch },
            Role::Runtime {
                instance,
                work_id,
                attempt,
            } => EndpointRole::Runtime {
                instance: instance.clone(),
                work_id: work_id.clone(),
                attempt: attempt.get(),
                owner_epoch,
            },
        }
    }
}

impl Request {
    fn parse(raw: &[u8], now_ms: u64) -> Result<Self> {
        let request: Self =
            toml::from_str(std::str::from_utf8(raw).map_err(|_| INVALID)?).map_err(|_| INVALID)?;
        let (sender, recipient) = (&request.sender, &request.recipient);
        let lifetime = request
            .valid_until_ms
            .get()
            .checked_sub(request.valid_from_ms.get())
            .filter(|lifetime| *lifetime != 0)
            .ok_or(INVALID)?;
        if request.purposes.is_empty()
            || !all_differ(&request.purposes)
            || !matches!(sender.role, Role::Runtime { .. })
            || sender.session == recipient.session
            || sender.node == recipient.node
            || sender.transport_key == recipient.transport_key
            || sender.serial == recipient.serial
            || !sender.names_are_valid()
            || !recipient.names_are_valid()
            || request.valid_until_ms.get() <= now_ms
            || lifetime > MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS
        {
            return Err(INVALID);
        }
        Ok(request)
    }

    fn purposes(&self) -> Result<EndpointPurposes> {
        EndpointPurposes::from_bits(
            self.purposes
                .iter()
                .fold(0, |bits, purpose| bits | purpose.bit()),
        )
        .map_err(|_| INVALID)
    }
}

/// Everything one confirmation covers, freshly read.
struct Plan {
    destination: Destination,
    request: Request,
    record: IssuerRecord,
    issuer: EndpointIssuer,
    confirm: ContentDigest,
}

/// Fresh private keys of one endpoint and its signed public record.
struct Material {
    signing: Seed,
    encryption: Seed,
    signing_key: ContentDigest,
    recipient_key: ContentDigest,
    credential: Vec<u8>,
}

impl Plan {
    fn material(&self, endpoint: &Endpoint) -> Result<Material> {
        let (signing, encryption) = (fresh_seed()?, fresh_seed()?);
        let signer = SealedMessageSigner::from_seed(endpoint.signing_version, &signing)
            .map_err(|_| INVALID)?;
        let recipient = SealedRecipientKey::from_seed(endpoint.recipient_version, &encryption)
            .map_err(|_| INVALID)?;
        let credential = self
            .issuer
            .issue(&EndpointIssue {
                logical_id: endpoint.session.as_str(),
                node_id: &endpoint.node,
                transport_fingerprint: *endpoint.transport_key.as_bytes(),
                role: endpoint.role(self.request.owner_epoch),
                recipient_version: endpoint.recipient_version,
                recipient_public_key: recipient.public_key(),
                signing_version: endpoint.signing_version,
                signing_public_key: signer.public_key(),
                purposes: self.request.purposes()?,
                not_before_ms: self.request.valid_from_ms.get(),
                not_after_ms: self.request.valid_until_ms.get(),
                enrollment_revision: endpoint.revision,
                policy_revision: self.request.policy_revision,
                serial: endpoint.serial,
            })
            .map_err(|_| INVALID)?;
        Ok(Material {
            signing_key: ContentDigest::of(signer.public_key()),
            recipient_key: ContentDigest::of(recipient.public_key()),
            signing,
            encryption,
            credential,
        })
    }

    fn write(&self, pair: &Directory, sender: &Material, recipient: &Material) -> Result<()> {
        for (role, own) in [(SENDER, sender), (RECIPIENT, recipient)] {
            let directory = pair.fresh(role)?;
            directory.write(ISSUER_PUBLIC, self.issuer.public_key())?;
            directory.write(SENDER_CREDENTIAL, &sender.credential)?;
            directory.write(RECIPIENT_CREDENTIAL, &recipient.credential)?;
            directory.write(&signing_seed(role), &own.signing[..])?;
            directory.write(&encryption_seed(role), &own.encryption[..])?;
            directory.sync()?;
        }
        Ok(())
    }

    /// Read both file sets like their consumers: the issuer pin must admit
    /// each credential, and each stored seed must reproduce its public key.
    fn check(
        &self,
        pair: &Directory,
        sender: &Material,
        recipient: &Material,
        now_ms: u64,
    ) -> Result<()> {
        let request = &self.request;
        let pin = self.record.pin(&self.issuer)?;
        let at_ms = now_ms.max(request.valid_from_ms.get());
        let sides = [
            (SENDER, SENDER_CREDENTIAL, sender, &request.sender),
            (
                RECIPIENT,
                RECIPIENT_CREDENTIAL,
                recipient,
                &request.recipient,
            ),
        ];
        for (role, _, own, endpoint) in sides {
            let directory = pair.child(role)?;
            let public = directory.read(ISSUER_PUBLIC, MESSAGE_PUBLIC_KEY_BYTES)?;
            if public.as_slice() != self.issuer.public_key() {
                return Err(INVALID);
            }
            for (_, name, material, described) in sides {
                let wire = directory.read(name, MAX_CREDENTIAL_BYTES)?;
                let role = described.role(request.owner_epoch);
                let enrollment = EndpointEnrollment {
                    scope: self.record.scope(),
                    credential_digest: ContentDigest::of(&material.credential),
                    logical_id: described.session.as_str(),
                    node_id: &described.node,
                    transport_fingerprint: *described.transport_key.as_bytes(),
                    role: &role,
                    recipient_version: described.recipient_version,
                    signing_version: described.signing_version,
                    enrollment_revision: described.revision.get(),
                    policy_revision: request.policy_revision.get(),
                    valid_until_ms: request.valid_until_ms.get(),
                };
                for purpose in &request.purposes {
                    pin.verify(&wire, &enrollment, purpose.use_case(), at_ms)
                        .map_err(|_| INVALID)?;
                }
            }
            let signer = SealedMessageSigner::from_seed(
                endpoint.signing_version,
                &*directory.seed(&signing_seed(role))?,
            )
            .map_err(|_| INVALID)?;
            let encryption = SealedRecipientKey::from_seed(
                endpoint.recipient_version,
                &*directory.seed(&encryption_seed(role))?,
            )
            .map_err(|_| INVALID)?;
            if ContentDigest::of(signer.public_key()) != own.signing_key
                || ContentDigest::of(encryption.public_key()) != own.recipient_key
            {
                return Err(INVALID);
            }
        }
        Ok(())
    }

    fn report(&self, issued: Option<(&Material, &Material)>) -> Value {
        let describe = |endpoint: &Endpoint, material: Option<&Material>| {
            let mut report = json!({
                "signing_version": endpoint.signing_version,
                "recipient_version": endpoint.recipient_version,
                "serial": endpoint.serial,
            });
            if let Some(material) = material {
                report["credential"] = json!(ContentDigest::of(&material.credential));
                report["signing_key"] = json!(material.signing_key);
                report["recipient_key"] = json!(material.recipient_key);
            }
            report
        };
        json!({
            "operation": "pair",
            "state": if issued.is_some() { "published" } else { "review" },
            "confirm": self.confirm,
            "issuer_key": self.record.public_key,
            "issuer_version": self.record.issuer_version,
            "valid_from_ms": self.request.valid_from_ms,
            "valid_until_ms": self.request.valid_until_ms,
            "sender": describe(&self.request.sender, issued.map(|(sender, _)| sender)),
            "recipient": describe(&self.request.recipient, issued.map(|(_, recipient)| recipient)),
        })
    }
}

impl PairOptions {
    fn plan(&self, now_ms: u64) -> Result<Plan> {
        let destination = Destination::new(&self.directory)?;
        let issuer_path = absolute(&self.issuer_directory)?;
        if destination.path.starts_with(&issuer_path) || issuer_path.starts_with(&destination.path)
        {
            return Err(NESTED);
        }
        let (record, issuer) = IssuerRecord::load(&Directory::open(&issuer_path)?)?;
        let request_path = absolute(&self.request)?;
        let (Some(parent), Some(name)) = (
            request_path.parent(),
            request_path.file_name().and_then(std::ffi::OsStr::to_str),
        ) else {
            return Err(INVALID);
        };
        let raw = Directory::open(parent)?.read(name, MAX_REQUEST_BYTES)?;
        let request = Request::parse(&raw, now_ms)?;
        let confirm = confirmation(
            PAIR_CONFIRM_DOMAIN,
            &(
                ContentDigest::of(&raw),
                ContentDigest::of(issuer.public_key()),
                &record,
                &destination.path,
            ),
        )?;
        Ok(Plan {
            destination,
            request,
            record,
            issuer,
            confirm,
        })
    }

    fn execute(&self, now_ms: u64) -> Result<Value> {
        let plan = self.plan(now_ms)?;
        plan.destination
            .require_free(&Directory::open(&plan.destination.parent)?)?;
        let Some(approved) = self.confirm else {
            return Ok(plan.report(None));
        };
        if approved != plan.confirm {
            return Err(CHANGED);
        }

        let sender = plan.material(&plan.request.sender)?;
        let recipient = plan.material(&plan.request.recipient)?;
        let seeds = [
            &sender.signing,
            &sender.encryption,
            &recipient.signing,
            &recipient.encryption,
        ];
        let keys = [
            plan.record.public_key,
            sender.signing_key,
            sender.recipient_key,
            recipient.signing_key,
            recipient.recipient_key,
        ];
        if !all_differ(&seeds) || !all_differ(&keys) {
            return Err(RANDOMNESS);
        }
        plan.destination.publish(
            |directory| plan.write(directory, &sender, &recipient),
            |directory| plan.check(directory, &sender, &recipient, now_ms),
            || {
                if self.plan(now_ms)?.confirm != plan.confirm {
                    return Err(CHANGED);
                }
                Ok(())
            },
        )?;
        Ok(plan.report(Some((&sender, &recipient))))
    }
}

/// Owner-only directory together with the path that must keep naming it.
struct Directory {
    path: PathBuf,
    handle: PrivateDirectory,
}

impl Directory {
    fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            handle: PrivateDirectory::open(path).map_err(|_| UNAVAILABLE)?,
        })
    }

    /// Create a child that did not exist. An existing one is never reused.
    fn fresh(&self, name: &str) -> Result<Self> {
        self.require_owned()?;
        if !mkdir_at(self.handle.dir.as_fd(), Path::new(name), 0o700).map_err(|_| UNAVAILABLE)? {
            return Err(INTERRUPTED);
        }
        self.child(name)
    }

    fn child(&self, name: &str) -> Result<Self> {
        let child = Self::open(&self.path.join(name))?;
        if !self.names(name, &child.handle.dir)? {
            return Err(UNAVAILABLE);
        }
        Ok(child)
    }

    fn names(&self, name: &str, file: &std::fs::File) -> Result<bool> {
        self.handle.same_file(name, file).map_err(|_| UNAVAILABLE)
    }

    fn require_owned(&self) -> Result<()> {
        self.handle.still_owned().map_err(|_| UNAVAILABLE)
    }

    fn sync(&self) -> Result<()> {
        self.handle.dir.sync_all().map_err(|_| SYNC)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        self.require_owned()?;
        let mut file = open_beneath(
            self.handle.dir.as_fd(),
            Path::new(name),
            OpenMode::write_create_new(0o600),
        )
        .map_err(|_| UNAVAILABLE)?;
        self.handle.require_file(&file).map_err(|_| UNAVAILABLE)?;
        file.write_all(bytes).map_err(|_| UNAVAILABLE)?;
        file.sync_all().map_err(|_| SYNC)?;
        if !self.names(name, &file)? {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }

    fn read(&self, name: &str, limit: usize) -> Result<Zeroizing<Vec<u8>>> {
        let file = self
            .handle
            .file(name)
            .map_err(|_| UNAVAILABLE)?
            .ok_or(UNAVAILABLE)?;
        // Reserved up front so that a seed is never copied by a reallocation.
        let mut bytes = Zeroizing::new(Vec::with_capacity(limit + 1));
        (&file)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| UNAVAILABLE)?;
        if bytes.len() > limit || !self.names(name, &file)? {
            return Err(UNAVAILABLE);
        }
        Ok(bytes)
    }

    fn seed(&self, name: &str) -> Result<Seed> {
        let bytes = self.read(name, SEED_BYTES)?;
        if bytes.len() != SEED_BYTES {
            return Err(UNAVAILABLE);
        }
        let mut seed = Seed::new([0; SEED_BYTES]);
        seed.copy_from_slice(&bytes);
        Ok(seed)
    }
}

/// New directory that a complete file set takes over in one rename.
struct Destination {
    path: PathBuf,
    parent: PathBuf,
    name: String,
    staging: String,
}

impl Destination {
    fn new(path: &Path) -> Result<Self> {
        let path = absolute(path)?;
        let name = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .filter(|name| !name.starts_with(PENDING))
            .ok_or(INVALID)?
            .to_owned();
        let parent = path.parent().ok_or(INVALID)?.to_owned();
        let staging = format!("{PENDING}{}", ContentDigest::of(name.as_bytes()));
        Ok(Self {
            path,
            parent,
            name,
            staging,
        })
    }

    fn require_free(&self, parent: &Directory) -> Result<()> {
        for (name, refusal) in [(&self.name, EXISTS), (&self.staging, INTERRUPTED)] {
            if entry_type_at(parent.handle.dir.as_fd(), Path::new(name))
                .map_err(|_| UNAVAILABLE)?
                .is_some()
            {
                return Err(refusal);
            }
        }
        Ok(())
    }

    /// Write, sync and read back the whole set in a private staging directory,
    /// then publish it with one rename that replaces nothing. An interrupted
    /// run keeps its staging directory for the operator, and a published set
    /// is never removed or generated again.
    fn publish(
        &self,
        write: impl FnOnce(&Directory) -> Result<()>,
        readback: impl Fn(&Directory) -> Result<()>,
        unchanged: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let parent = Directory::open(&self.parent)?;
        parent.handle.dir.try_lock().map_err(|_| BUSY)?;
        self.require_free(&parent)?;
        let staging = parent.fresh(&self.staging)?;
        parent.sync()?;
        write(&staging)?;
        staging.sync()?;
        readback(&staging)?;
        unchanged()?;
        parent.require_owned()?;
        staging.require_owned()?;
        renameat_with(
            &parent.handle.dir,
            self.staging.as_str(),
            &parent.handle.dir,
            self.name.as_str(),
            RenameFlags::NOREPLACE,
        )
        .map_err(|_| NOT_PUBLISHED)?;
        parent.sync().map_err(|_| UNCONFIRMED)?;
        let published = parent.child(&self.name).map_err(|_| UNCONFIRMED)?;
        if !parent
            .names(&self.name, &staging.handle.dir)
            .map_err(|_| UNCONFIRMED)?
        {
            return Err(UNCONFIRMED);
        }
        readback(&published).map_err(|_| UNCONFIRMED)
    }
}

/// The normalized path, if it is absolute and never climbs up.
fn absolute(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(INVALID);
    }
    Ok(path.components().collect())
}

fn scope<'a>(deployment: &'a str, tenant: &'a str) -> EndpointScope<'a> {
    EndpointScope {
        deployment,
        tenant,
        plane: PLANE,
    }
}

/// Same identifier rules as the credential encoding, checked before any key
/// exists.
fn is_identifier(name: &str) -> bool {
    issuer_scope_commitment(name, name, PLANE).is_ok()
}

fn confirmation(domain: &[u8], inputs: &impl Serialize) -> Result<ContentDigest> {
    let mut covered = domain.to_vec();
    covered.extend_from_slice(&serde_json::to_vec(inputs).map_err(|_| INVALID)?);
    Ok(ContentDigest::of(&covered))
}

fn fresh_seed() -> Result<Seed> {
    let mut seed = Seed::new([0; SEED_BYTES]);
    getrandom::fill(&mut seed[..]).map_err(|_| RANDOMNESS)?;
    Ok(seed)
}

fn all_differ<T: PartialEq>(values: &[T]) -> bool {
    values
        .iter()
        .enumerate()
        .all(|(index, value)| values.iter().skip(index + 1).all(|other| other != value))
}

fn signing_seed(role: &str) -> String {
    format!("{role}-signing.seed")
}

fn encryption_seed(role: &str) -> String {
    format!("{role}-encryption.seed")
}

/// One pinned message signing key inside the AuthHub.
struct ServiceKey {
    client: AuthHubClient,
    key: KeyRef,
}

impl SealedMessageKey for ServiceKey {
    fn sign(&self, transcript: &[u8]) -> Option<Vec<u8>> {
        on_own_runtime(async || self.client.sign(&self.key, transcript).await.ok()).flatten()
    }
}

/// Signer for one message key held by the AuthHub, admitted only in exactly
/// the referenced version and with exactly the pinned public key. There is no
/// fallback to a seed file or to another version.
pub(crate) fn service_signer(
    reference: &EndpointKeyReference,
    version: NonZeroU32,
    infrastructure: &InfrastructureSection,
) -> std::result::Result<SealedMessageSigner, &'static str> {
    const REFUSED: &str = "message signing key reference is not admitted";
    const UNREACHABLE: &str = "message signing key is unavailable";
    if !reference.admits(EndpointKeyPurpose::SealedMessageSigning, version) {
        return Err(REFUSED);
    }
    let client = crate::secret_store::authhub_client(infrastructure).map_err(|_| UNREACHABLE)?;
    let key = KeyRef::versioned(MESSAGE_SIGNING_NAMESPACE, &reference.key, version.get())
        .map_err(|_| REFUSED)?;
    let (description, public_key) = on_own_runtime(async || {
        let description = client.describe(&key).await.ok()?;
        let public_key = client.public_key(&key).await.ok()?;
        Some((description, public_key))
    })
    .flatten()
    .ok_or(UNREACHABLE)?;
    let public_key: [u8; MESSAGE_PUBLIC_KEY_BYTES] =
        public_key.as_bytes().try_into().map_err(|_| REFUSED)?;
    if description.key != key
        || description.state != KeyState::Enabled
        || description.profile() != Some(KeyProfile::MlDsa65)
        || ContentDigest::of(&public_key) != reference.public_key
    {
        return Err(REFUSED);
    }
    SealedMessageSigner::from_service(version, public_key, Arc::new(ServiceKey { client, key }))
        .map_err(|_| REFUSED)
}

/// Run one async hub call to its end on a short-lived thread with its own
/// runtime. This works from plain threads and from inside a tokio runtime.
fn on_own_runtime<T: Send>(call: impl AsyncFnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name(BRIDGE_THREAD_NAME.to_owned())
            .spawn_scoped(scope, move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                Some(runtime.block_on(call()))
            })
            .ok()?
            .join()
            .ok()
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use clap::Parser as _;
    use harw_dod_encrypt::{HarwKeyPurpose, endpoint_transcript_purpose};
    use harw_protocol::e2ee::{
        SealedControlHeader,
        credential::{SignedEndpointCredential, issuer_scope_namespace},
        receipt::{ChildInfoReceipt, SealedChildInfoOutcome},
        sealed_control_signature_transcript,
    };

    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const NOW: u64 = 1_000_000;

    #[derive(clap::Parser)]
    struct Probe {
        #[command(flatten)]
        options: Arguments,
    }

    fn parse(arguments: &[&str]) -> Option<Operation> {
        Probe::try_parse_from(std::iter::once("probe").chain(arguments.iter().copied()))
            .ok()
            .map(|probe| probe.options.operation)
    }

    struct Fixture {
        root: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
            let fixture = Self { root };
            fixture.write_request(&fixture.request())?;
            Ok(fixture)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        fn names(&self) -> TestResult<Vec<String>> {
            names(self.root.path())
        }

        fn request(&self) -> String {
            let (first, second) = (ContentDigest::of(b"first"), ContentDigest::of(b"second"));
            format!(
                r#"
purposes = ["sealed-control", "direct"]
owner_epoch = 7
policy_revision = 3
valid_from_ms = {NOW}
valid_until_ms = {}
[sender]
session = "private-child"
node = "private-worker-node"
transport_key = "{first}"
signing_version = 1
recipient_version = 1
revision = 1
serial = 1
role = {{ kind = "runtime", instance = "private-instance", work_id = "private-work", attempt = 1 }}
[recipient]
session = "private-parent"
node = "private-owner-node"
transport_key = "{second}"
signing_version = 2
recipient_version = 4
revision = 1
serial = 2
role = {{ kind = "owner" }}
"#,
                NOW + 1000
            )
        }

        fn write_request(&self, text: &str) -> TestResult {
            let path = self.path("request.toml");
            std::fs::write(&path, text)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(())
        }

        fn issuer(&self) -> IssuerOptions {
            IssuerOptions {
                directory: self.path("issuer"),
                issuer: "private-issuer".to_owned(),
                issuer_version: NonZeroU32::MIN,
                deployment: "private-deployment".to_owned(),
                tenant: "private-tenant".to_owned(),
                confirm: None,
            }
        }

        fn pair(&self) -> PairOptions {
            PairOptions {
                issuer_directory: self.path("issuer"),
                directory: self.path("pair"),
                request: self.path("request.toml"),
                confirm: None,
            }
        }

        fn issue_issuer(&self) -> TestResult<Value> {
            let mut options = self.issuer();
            options.confirm = Some(confirm(&options.execute()?)?);
            Ok(options.execute()?)
        }

        fn issue_pair(&self) -> TestResult<Value> {
            let mut options = self.pair();
            options.confirm = Some(confirm(&options.execute(NOW)?)?);
            Ok(options.execute(NOW)?)
        }
    }

    fn names(directory: &Path) -> TestResult<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    fn confirm(report: &Value) -> TestResult<ContentDigest> {
        Ok(report["confirm"].as_str().ok_or("confirm")?.parse()?)
    }

    fn hex(bytes: &[u8]) -> String {
        data_encoding::HEXLOWER.encode(bytes)
    }

    #[test]
    fn the_command_line_separates_issuer_and_pair() {
        let digest = ContentDigest::of(b"review").to_string();
        let issuer = [
            "issuer",
            "--directory",
            "/private/issuer",
            "--issuer",
            "issuer",
            "--issuer-version",
            "1",
            "--deployment",
            "deployment",
            "--tenant",
            "tenant",
        ];
        assert!(matches!(parse(&issuer), Some(Operation::Issuer(_))));
        let mut unversioned = issuer;
        unversioned[6] = "0";
        assert!(parse(&unversioned).is_none());
        assert!(parse(&issuer[..9]).is_none());

        let pair = [
            "pair",
            "--issuer-directory",
            "/private/issuer",
            "--directory",
            "/private/pair",
            "--request",
            "/private/request.toml",
            "--confirm",
            digest.as_str(),
        ];
        assert!(matches!(
            parse(&pair),
            Some(Operation::Pair(options)) if options.confirm == Some(ContentDigest::of(b"review"))
        ));
        assert!(parse(&pair[..5]).is_none());
        assert!(parse(&[]).is_none());
    }

    #[test]
    fn previews_create_nothing_and_a_wrong_or_stale_confirmation_is_refused() -> TestResult {
        let fixture = Fixture::new()?;
        let mut issuer = fixture.issuer();
        let review = issuer.execute()?;
        assert_eq!(review["state"], "review");
        assert_eq!(fixture.names()?, ["request.toml"]);
        issuer.confirm = Some(ContentDigest::of(b"other"));
        assert_eq!(issuer.execute(), Err(CHANGED));
        // The confirmation covers every parameter and the destination.
        issuer.confirm = Some(confirm(&review)?);
        let changes: [fn(&mut IssuerOptions); 2] = [
            |options| options.tenant.push('x'),
            |options| options.directory.set_file_name("elsewhere"),
        ];
        for change in changes {
            let mut changed = issuer.clone();
            change(&mut changed);
            assert_eq!(changed.execute(), Err(CHANGED));
        }
        assert_eq!(fixture.names()?, ["request.toml"]);

        fixture.issue_issuer()?;
        let mut pair = fixture.pair();
        pair.confirm = Some(confirm(&pair.execute(NOW)?)?);
        fixture.write_request(&fixture.request().replace("serial = 2", "serial = 9"))?;
        assert_eq!(pair.execute(NOW), Err(CHANGED));
        assert_eq!(fixture.names()?, ["issuer", "request.toml"]);
        Ok(())
    }

    #[test]
    fn both_file_sets_verify_and_reports_stay_free_of_names_and_seeds() -> TestResult {
        let fixture = Fixture::new()?;
        let issuer_report = fixture.issue_issuer()?;
        let pair_report = fixture.issue_pair()?;
        assert_eq!(fixture.names()?, ["issuer", "pair", "request.toml"]);
        assert_eq!(names(&fixture.path("pair"))?, ["recipient", "sender"]);
        assert_eq!(
            names(&fixture.path("issuer"))?,
            ["issuer.json", "issuer.pub", "issuer.seed"]
        );

        let reports = format!("{issuer_report}{pair_report}");
        assert!(!reports.contains("private-"));
        assert!(!reports.contains(&*fixture.root.path().to_string_lossy()));
        let issuer_seed = std::fs::read(fixture.path("issuer/issuer.seed"))?;
        assert!(!reports.contains(&hex(&issuer_seed)));

        let issuer_public = std::fs::read(fixture.path("issuer/issuer.pub"))?;
        let mut seeds = vec![issuer_seed];
        for (role, signing_version, recipient_version) in [("sender", 1, 1), ("recipient", 2, 4)] {
            let directory = fixture.path("pair").join(role);
            let mut expected = vec![
                format!("{role}-encryption.seed"),
                format!("{role}-signing.seed"),
                "issuer.pub".to_owned(),
                "recipient.credential".to_owned(),
                "sender.credential".to_owned(),
            ];
            expected.sort();
            assert_eq!(names(&directory)?, expected);
            assert_eq!(std::fs::metadata(&directory)?.mode() & 0o7777, 0o700);
            for name in &expected {
                let metadata = std::fs::metadata(directory.join(name))?;
                assert_eq!((metadata.mode() & 0o7777, metadata.nlink()), (0o600, 1));
            }
            assert_eq!(std::fs::read(directory.join("issuer.pub"))?, issuer_public);

            let wire = std::fs::read(directory.join(format!("{role}.credential")))?;
            assert_eq!(
                pair_report[role]["credential"],
                ContentDigest::of(&wire).to_string()
            );
            let signed = SignedEndpointCredential::decode(&wire).map_err(|_| "credential")?;
            let credential = signed.credential();
            let signing = std::fs::read(directory.join(format!("{role}-signing.seed")))?;
            let encryption = std::fs::read(directory.join(format!("{role}-encryption.seed")))?;
            let version = |version| NonZeroU32::new(version).ok_or("version");
            let signer = SealedMessageSigner::from_seed(
                version(signing_version)?,
                signing.as_slice().try_into()?,
            )?;
            let recipient = SealedRecipientKey::from_seed(
                version(recipient_version)?,
                encryption.as_slice().try_into()?,
            )
            .map_err(|_| "recipient key")?;
            assert_eq!(signer.public_key(), credential.signing_public_key);
            assert_eq!(recipient.public_key(), credential.recipient_public_key);
            assert_eq!(
                (credential.not_before_ms, credential.not_after_ms),
                (NOW, NOW + 1000)
            );
            for seed in [signing, encryption] {
                assert!(!reports.contains(&hex(&seed)));
                assert!(!seeds.contains(&seed));
                seeds.push(seed);
            }
        }
        Ok(())
    }

    #[test]
    fn an_existing_or_interrupted_destination_is_left_untouched() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.issue_issuer()?;
        assert_eq!(fixture.issuer().execute(), Err(EXISTS));
        fixture.issue_pair()?;
        let before = std::fs::read(fixture.path("pair/sender/sender-signing.seed"))?;
        assert_eq!(fixture.pair().execute(NOW), Err(EXISTS));
        assert_eq!(
            std::fs::read(fixture.path("pair/sender/sender-signing.seed"))?,
            before
        );

        let mut second = fixture.pair();
        second.directory = fixture.path("second");
        second.confirm = Some(confirm(&second.execute(NOW)?)?);
        let staging = Destination::new(&second.directory)?.staging;
        std::fs::create_dir(fixture.path(&staging))?;
        std::fs::write(fixture.path(&staging).join("partial"), b"kept")?;
        assert_eq!(second.execute(NOW), Err(INTERRUPTED));
        assert_eq!(names(&fixture.path(&staging))?, ["partial"]);
        assert!(!fixture.path("second").exists());

        second.directory = fixture.path(&staging);
        assert_eq!(second.execute(NOW), Err(INVALID));
        Ok(())
    }

    #[test]
    fn nested_destinations_and_a_changed_issuer_are_refused() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.issue_issuer()?;
        let mut nested = fixture.pair();
        nested.directory = fixture.path("issuer/pair");
        assert_eq!(nested.execute(NOW), Err(NESTED));
        nested.directory = fixture.root.path().to_owned();
        assert_eq!(nested.execute(NOW), Err(NESTED));
        nested.directory = fixture.path("other/../pair");
        assert_eq!(nested.execute(NOW), Err(INVALID));

        let record = fixture.path("issuer/issuer.json");
        let original = std::fs::read_to_string(&record)?;
        // The names are bound to the reviewed confirmation.
        let mut reviewed = fixture.pair();
        reviewed.confirm = Some(confirm(&reviewed.execute(NOW)?)?);
        for name in ["private-tenant", "private-issuer"] {
            std::fs::write(&record, original.replace(name, "changed"))?;
            assert_eq!(reviewed.execute(NOW), Err(CHANGED));
        }
        for (from, to) in [
            ("agent-internal", "client"),
            ("\"format\":1", "\"format\":2"),
        ] {
            assert!(original.contains(from));
            std::fs::write(&record, original.replace(from, to))?;
            assert_eq!(fixture.pair().execute(NOW), Err(ISSUER_INVALID));
        }
        std::fs::write(&record, original)?;
        let public = fixture.path("issuer/issuer.pub");
        let mut bytes = std::fs::read(&public)?;
        bytes[0] ^= 1;
        std::fs::write(&public, bytes)?;
        assert_eq!(fixture.pair().execute(NOW), Err(ISSUER_INVALID));
        assert!(!fixture.path("pair").exists());
        Ok(())
    }

    #[test]
    fn requests_need_two_distinct_endpoints_and_a_bounded_current_lifetime() -> TestResult {
        let fixture = Fixture::new()?;
        let valid = fixture.request();
        assert!(Request::parse(valid.as_bytes(), NOW).is_ok());
        assert!(Request::parse(valid.as_bytes(), NOW + 1000).is_err());
        let first = ContentDigest::of(b"first").to_string();
        let second = ContentDigest::of(b"second").to_string();
        let overlong = (NOW + MAX_ENDPOINT_CREDENTIAL_LIFETIME_MS + 1).to_string();
        let until = (NOW + 1000).to_string();
        for (from, to) in [
            (r#"["sealed-control", "direct"]"#, "[]"),
            (r#"["sealed-control", "direct"]"#, r#"["direct", "direct"]"#),
            (r#"["sealed-control", "direct"]"#, r#"["inner-stream"]"#),
            ("private-parent", "private-child"),
            ("private-owner-node", "private-worker-node"),
            (second.as_str(), first.as_str()),
            ("serial = 2", "serial = 1"),
            ("serial = 2", "serial = 0"),
            (until.as_str(), overlong.as_str()),
            ("private-instance", ""),
            ("owner_epoch = 7", "owner_epoch = 7\nseed = \"secret\""),
        ] {
            assert!(valid.contains(from), "{from}");
            assert!(
                Request::parse(valid.replace(from, to).as_bytes(), NOW).is_err(),
                "{from}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_key_reference_needs_its_purpose_version_and_a_configured_service() -> TestResult {
        let two = NonZeroU32::new(2).ok_or("version")?;
        let mut reference = EndpointKeyReference {
            purpose: EndpointKeyPurpose::SealedMessageSigning,
            key: "worker".to_owned(),
            version: NonZeroU32::MIN,
            public_key: ContentDigest::of(b"public key"),
        };
        let none = InfrastructureSection::default();
        assert!(service_signer(&reference, two, &none).is_err());
        assert!(service_signer(&reference, NonZeroU32::MIN, &none).is_err());
        reference.purpose = EndpointKeyPurpose::EndpointCredentialIssuer;
        assert!(service_signer(&reference, NonZeroU32::MIN, &none).is_err());
        Ok(())
    }

    /// The hub recognizes these inputs by its own copy of the constants.
    #[test]
    fn the_hub_policy_matches_the_protocol_constants() -> TestResult {
        assert_eq!(
            MESSAGE_SIGNING_NAMESPACE,
            HarwKeyPurpose::SealedMessageSigning.namespace()
        );
        let namespace =
            issuer_scope_namespace("deployment", "tenant", PLANE).map_err(|_| "namespace")?;
        assert_eq!(
            HarwKeyPurpose::for_key_namespace(&namespace),
            Some(HarwKeyPurpose::EndpointCredentialIssuer)
        );

        let fixture = Fixture::new()?;
        fixture.issue_issuer()?;
        fixture.issue_pair()?;
        let wire = std::fs::read(fixture.path("pair/sender/sender.credential"))?;
        let signed = SignedEndpointCredential::decode(&wire).map_err(|_| "credential")?;
        assert_eq!(
            endpoint_transcript_purpose(&signed.issuer_signature_transcript()),
            Some(HarwKeyPurpose::EndpointCredentialIssuer)
        );

        let envelope = [9; 64];
        let header = SealedControlHeader {
            plane: PLANE,
            sender_credential: [1; 32],
            recipient_credential: [2; 32],
            context_commitment: [3; 32],
            message_id: [4; 16],
            issued_at_ms: 1,
            expires_at_ms: 2,
            sequence: 0,
            envelope_len: 64,
        };
        let sealed = sealed_control_signature_transcript(&header, &envelope)
            .map_err(|_| "sealed transcript")?;
        let receipt = ChildInfoReceipt {
            outcome: SealedChildInfoOutcome::Consumed,
            context: [1; 32],
            ciphertext: [2; 32],
            recipient: [3; 32],
            message_id: [4; 16],
            sequence: 0,
            completed_at_ms: 1,
        }
        .signature_transcript()
        .map_err(|_| "receipt transcript")?;
        for transcript in [sealed, receipt] {
            assert_eq!(
                endpoint_transcript_purpose(&transcript),
                Some(HarwKeyPurpose::SealedMessageSigning)
            );
        }
        Ok(())
    }
}

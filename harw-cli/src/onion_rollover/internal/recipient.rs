//! Local, separately enrolled ServiceHandshake recipient. The exchange
//! files supply signed records only. They cannot select an identity,
//! journal, checkpoint, transport provider, signing key or controller.

use std::{
    fs::File,
    io::Read as _,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use harw_config::ResolvedConfig;
use harw_infra_client::KeyRef;
use harw_node_transport::{AuthHubNodeSigner, LocalNode, NodeIdentity};
use harw_onion::{OnionClient, OnionClientConfig};
use harw_protocol::onion_rollover::{
    Digest, HandoverState, MAX_ROLLOVER_STATE, RolloverPlane, RouteScope, RouteVersion, VERSION,
    digest,
};
use harw_session_remote::{
    ConnectCancellation, ConnectionProfile,
    internal_probe::{InternalProbeDialer, InternalRecipient},
    rollover::{
        CheckpointOwner, LocatorAuthority, LocatorGeneration, MAX_RECOVERY_BUNDLE_BYTES, PinMount,
        RecoveryBundle, RolloverEnrollment, RolloverError,
    },
};
use harw_types::NodeId;
use serde::Deserialize;

use crate::{
    attach_cmd::hosted::FileCheckpointOwner, cli::InternalRecipientOperation as Operation,
    onion_rollover::PrivateDirectory,
};

const CONFIG: &str =
    "Die lokale Einschreibung des internen Empfängers ist ungültig oder wurde ersetzt.";
const CUSTODY: &str =
    "Journal, Prüfstand und Transportverzeichnisse müssen getrennt und privat sein.";
const AUTH: &str = "Der eingeschriebene interne AuthHub-Schlüssel ist nicht verfügbar.";
const INPUT: &str = "Die private Übergabedatei fehlt, wurde ersetzt oder ist ungültig.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    version: u16,
    scope: RouteScope,
    genesis: RouteVersion,
    /// Reservation floor from the exported role. Absent means the genesis.
    #[serde(default)]
    genesis_high_water: Option<u64>,
    server_public_key_hex: String,
    recipient_public_key_hex: String,
    authority_public_key_hex: String,
    journal_directory: PathBuf,
    checkpoint_directory: PathBuf,
    state_directory: PathBuf,
    cache_directory: PathBuf,
}

struct Witness {
    settings: PrivateDirectory,
    file: File,
    name: String,
    hash: Digest,
    roots: Vec<PrivateDirectory>,
}

impl Witness {
    fn current(&self) -> bool {
        self.settings.still_owned().is_ok()
            && self
                .roots
                .iter()
                .all(|directory| directory.still_owned().is_ok())
            && self
                .settings
                .same_file(&self.name, &self.file)
                .unwrap_or(false)
            && super::read_settings(&self.settings, &self.name)
                .is_ok_and(|bytes| digest(&bytes) == self.hash)
            && self
                .settings
                .same_file(&self.name, &self.file)
                .unwrap_or(false)
    }
}

impl Settings {
    fn open(path: &Path) -> Result<(Self, Witness), String> {
        let config = path.parent().ok_or(CONFIG)?;
        let directory = PrivateDirectory::open(config).map_err(|_| CONFIG)?;
        let name = path.file_name().and_then(|n| n.to_str()).ok_or(CONFIG)?;
        let file = directory.file(name).map_err(|_| CONFIG)?.ok_or(CONFIG)?;
        let bytes = super::read_settings(&directory, name).map_err(|_| CONFIG)?;
        let settings: Self = serde_json::from_slice(&bytes).map_err(|_| CONFIG)?;
        if settings.version != VERSION
            || settings.genesis.generation == 0
            || settings.high_water() < settings.genesis.generation
            || settings.scope.plane != RolloverPlane::Internal
            || settings.scope.service == harw_protocol::channel::CLIENT_ONION_SERVICE
        {
            return Err(CONFIG.into());
        }
        let paths = [
            config,
            settings.journal_directory.as_path(),
            settings.checkpoint_directory.as_path(),
            settings.state_directory.as_path(),
            settings.cache_directory.as_path(),
        ];
        for (index, current) in paths.iter().enumerate() {
            if !current.is_absolute()
                || current
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                || paths[..index]
                    .iter()
                    .any(|other| current.starts_with(other) || other.starts_with(current))
            {
                return Err(CUSTODY.into());
            }
        }
        let roots = [
            settings.journal_directory.parent().ok_or(CUSTODY)?,
            &settings.checkpoint_directory,
            &settings.state_directory,
            &settings.cache_directory,
        ]
        .into_iter()
        .map(PrivateDirectory::open)
        .collect::<super::Result<Vec<_>>>()
        .map_err(|_| CUSTODY)?;
        let mut ids = std::collections::HashSet::new();
        for dir in std::iter::once(&directory).chain(&roots) {
            let metadata = dir.dir.metadata().map_err(|_| CUSTODY)?;
            if !ids.insert((metadata.dev(), metadata.ino())) {
                return Err(CUSTODY.into());
            }
        }
        let witness = Witness {
            settings: directory,
            file,
            name: name.to_owned(),
            hash: digest(&bytes),
            roots,
        };
        if !witness.current() {
            return Err(CONFIG.into());
        }
        Ok((settings, witness))
    }

    fn high_water(&self) -> u64 {
        self.genesis_high_water.unwrap_or(self.genesis.generation)
    }

    fn enrollment(&self) -> Result<(NodeIdentity, RolloverEnrollment), String> {
        enrollment(
            &self.scope,
            &self.genesis,
            self.high_water(),
            &self.server_public_key_hex,
            &self.recipient_public_key_hex,
            &self.authority_public_key_hex,
        )
    }
}

fn enrollment(
    scope: &RouteScope,
    genesis: &RouteVersion,
    genesis_high_water: u64,
    server_public_key_hex: &str,
    recipient_public_key_hex: &str,
    authority_public_key_hex: &str,
) -> Result<(NodeIdentity, RolloverEnrollment), String> {
    let decode = |key: &str| {
        data_encoding::HEXLOWER
            .decode(key.as_bytes())
            .map_err(|_| CONFIG)
    };
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version":1,"label":"Internal rollover",
            "server_node_id":scope.node,
            "server_public_key_hex":server_public_key_hex,
            "onion":genesis.locator,
        })
        .to_string(),
    )
    .map_err(|_| CONFIG)?;
    if profile
        .onion()
        .is_none_or(|locator| locator.to_string() != genesis.locator)
    {
        return Err(CONFIG.into());
    }
    let id = NodeId::try_from_str(&scope.recipient_node).map_err(|_| CONFIG)?;
    let recipient = NodeIdentity {
        key_ref: format!(
            "{}/{}",
            AuthHubNodeSigner::service_key_namespace(),
            id.as_str()
        ),
        node_id: id,
        public_key: decode(recipient_public_key_hex)?,
    };
    let authority = LocatorAuthority::from_trusted_key(
        scope.authority_id.clone(),
        scope.authority_version,
        decode(authority_public_key_hex)?,
    )
    .map_err(|_| CONFIG)?;
    let generation = LocatorGeneration::new(genesis.generation).map_err(|_| CONFIG)?;
    let floor = LocatorGeneration::new(genesis_high_water).map_err(|_| CONFIG)?;
    let enrollment = RolloverEnrollment::from_trusted_profile_at_floor(
        scope.clone(),
        &profile,
        &recipient,
        authority,
        generation,
        floor,
        generation,
    )
    .map_err(|_| CONFIG)?;
    Ok((recipient, enrollment))
}

/// Whether the recipient itself could mount this role. The controller asks
/// before it requires a peer that could otherwise never confirm.
pub(in crate::onion_rollover) fn can_enroll(
    scope: &RouteScope,
    genesis: &RouteVersion,
    genesis_high_water: u64,
    server_public_key_hex: &str,
    recipient_public_key_hex: &str,
    authority_public_key_hex: &str,
) -> bool {
    enrollment(
        scope,
        genesis,
        genesis_high_water,
        server_public_key_hex,
        recipient_public_key_hex,
        authority_public_key_hex,
    )
    .is_ok()
}

fn input(path: &Path, bound: usize) -> Result<Vec<u8>, String> {
    let dir = PrivateDirectory::open(path.parent().ok_or(INPUT)?).map_err(|_| INPUT)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(INPUT)?;
    let file = dir.file(name).map_err(|_| INPUT)?.ok_or(INPUT)?;
    let before = file.metadata().map_err(|_| INPUT)?;
    if before.len() > bound as u64 {
        return Err(INPUT.into());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(bound as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| INPUT)?;
    let after = file.metadata().map_err(|_| INPUT)?;
    if before.len() != bytes.len() as u64
        || after.len() != before.len()
        || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        || !dir.same_file(name, &file).map_err(|_| INPUT)?
        || dir.still_owned().is_err()
    {
        return Err(INPUT.into());
    }
    Ok(bytes)
}

fn failure(error: RolloverError) -> String {
    match error {
        RolloverError::Checkpoint => "Unabhängiger Prüfstand fehlt oder weicht ab. Originaldaten prüfen und gegebenenfalls reconcile verwenden.",
        RolloverError::OutcomeUncertain => "Schreibergebnis offen. Das ursprüngliche Journal mit reconcile prüfen.",
        RolloverError::StageUnconfirmed => "Vormerkung unbestätigt. Mit sync dieselbe Quittung oder die signierte Entscheidung abfragen.",
        RolloverError::CommitUnconfirmed => "Wechsel lokal gespeichert. Die Bestätigung beim Dienst mit sync nachlesen.",
        RolloverError::Capacity => "Aufbewahrungsgrenze erreicht. Vor weiteren Wechseln ist eine neue verifizierte Einschreibung erforderlich.",
        RolloverError::Probe => "Dienstnachweis offen. Lokalen Status prüfen und mit sync fortfahren.",
        RolloverError::Conflict => "Die Einschreibung ist bereits in Benutzung oder der Übergang widerspricht dem Journal.",
        _ => "Übergang oder Journal konnte für diese Einschreibung nicht bestätigt werden.",
    }.into()
}

async fn sync(
    global: &ResolvedConfig,
    settings: &Settings,
    local: NodeIdentity,
    recipient: &mut InternalRecipient,
) -> Result<&'static str, String> {
    let hub = crate::secret_store::authhub_client(global.infrastructure.as_ref().ok_or(AUTH)?)
        .map_err(|_| AUTH)?;
    let key = KeyRef::latest(
        AuthHubNodeSigner::service_key_namespace(),
        local.node_id.as_str(),
    )
    .map_err(|_| AUTH)?;
    let actual = hub.public_key(&key).await.map_err(|_| AUTH)?.into_vec();
    if actual != local.public_key {
        return Err(AUTH.into());
    }
    let signer = AuthHubNodeSigner::for_service(
        Arc::new(crate::session_listener::HubSign(hub)),
        &local.node_id,
    )
    .and_then(|signer| signer.with_self_check(actual))
    .map_err(|_| AUTH)?;
    let local = LocalNode::new(local, Arc::new(signer));
    recipient.current().map_err(failure)?;
    let client = OnionClient::launch(&OnionClientConfig::new(
        &settings.state_directory,
        &settings.cache_directory,
    ))
    .map_err(|_| "Interner Onion-Client konnte nicht gestartet werden.")?;
    let result = recipient
        .synchronize(
            &InternalProbeDialer::Onion(&client),
            &local,
            Duration::from_secs(120),
            &ConnectCancellation::new(),
        )
        .await
        .map_err(failure)?;
    Ok(if result.confirmed_commit.is_some() {
        "Bestätigung beim Dienst nachgelesen"
    } else if result.stage_confirmed {
        "Vormerkung bestätigt"
    } else {
        "Kein offener Übergang"
    })
}

pub(crate) fn run(
    global: &ResolvedConfig,
    path: &Path,
    operation: Operation,
) -> Result<(), String> {
    let (settings, witness) = Settings::open(path)?;
    let (local, enrollment) = settings.enrollment()?;
    let mode = match operation {
        Operation::Provision => PinMount::ProvisionIfAbsent,
        Operation::Reconcile => PinMount::ReconcileExisting,
        _ => PinMount::Existing,
    };
    let provision = mode == PinMount::ProvisionIfAbsent;
    if !provision {
        let journal = PrivateDirectory::open(&settings.journal_directory).map_err(|_| CUSTODY)?;
        let metadata = journal.dir.metadata().map_err(|_| CUSTODY)?;
        for dir in std::iter::once(&witness.settings).chain(&witness.roots) {
            let prior = dir.dir.metadata().map_err(|_| CUSTODY)?;
            if (prior.dev(), prior.ino()) == (metadata.dev(), metadata.ino()) {
                return Err(CUSTODY.into());
            }
        }
    }
    let floor = FileCheckpointOwner::open(
        &settings.checkpoint_directory,
        &settings.scope,
        provision,
        move || witness.current(),
    )
    .map_err(failure)?;
    if provision && floor.current(&settings.scope).map_err(failure)?.is_some() {
        return Err("Diese Einschreibung besitzt bereits einen Prüfstand.".into());
    }
    let mut recipient = InternalRecipient::mount(
        &settings.journal_directory,
        enrollment,
        Arc::new(floor),
        mode,
    )
    .map_err(failure)?;
    let outcome = match operation {
        Operation::Provision => "Einschreibung eingerichtet",
        Operation::Status => "Lokaler Stand geprüft",
        Operation::Reconcile => "Lokales Journal abgeglichen",
        Operation::Ingest { file } => {
            let state =
                HandoverState::from_wire(&input(&file, MAX_ROLLOVER_STATE)?).map_err(|_| INPUT)?;
            recipient.ingest(&state).map_err(failure)?;
            "Übergabe geprüft"
        }
        Operation::Recover { file } => {
            let bundle = RecoveryBundle::from_json(&input(&file, MAX_RECOVERY_BUNDLE_BYTES)?)
                .map_err(|_| INPUT)?;
            recipient.recover(&bundle).map_err(failure)?;
            "Signierte Historie geprüft"
        }
        Operation::Sync => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| "Laufzeit nicht verfügbar.")?;
            runtime.block_on(sync(global, &settings, local, &mut recipient))?
        }
    };
    let snapshot = recipient.current().map_err(failure)?;
    let phase = if snapshot.is_recovering() {
        "Dienstnachweis ausstehend"
    } else if snapshot.pending().is_some() {
        "Entscheidung ausstehend"
    } else {
        "kein offenes Angebot"
    };
    println!(
        "{outcome}. Aktiv {}, höchste reservierte Generation {}, {phase}.",
        snapshot.active().generation().get(),
        snapshot.high_water().get()
    );
    Ok(())
}

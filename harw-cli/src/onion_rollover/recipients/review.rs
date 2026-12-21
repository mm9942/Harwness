//! Explicit local operator enrollment. Pairing alone never adds a participant.
use super::*;
mod refresh;
use crate::{
    admin::membership::Registry,
    cli::GlobalArgs,
    onion_identity::publication_fence::ClientPublicationFence,
    session_listener::{PEERS_FILE, decode_hex},
};
use data_encoding::HEXLOWER;
use harw_node_transport::node_key_fingerprint;
use harw_types::DeviceId;
use serde_json::{Value, json};

const INVALID: &str =
    "Empfänger, Schlüssel, Teilnahme oder aktuelle Client-Veröffentlichung ist nicht bestätigt.";
const CONFLICT: &str = "Konfiguration, Teilnehmer oder Prüfstand geändert. Bitte erneut prüfen.";
const MAX: u64 = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct Arguments {
    /// Private Konfiguration des angehaltenen Client-Controllers.
    #[arg(long)]
    config: PathBuf,
    /// Nur die unveränderte Empfängerliste nach einer fremden Kontoänderung erneut prüfen.
    #[arg(long)]
    refresh_roster: bool,
    /// Bereits aufgenommenes Gerät mit bestätigter Benutzerzuordnung.
    #[arg(
        long,
        required_unless_present = "refresh_roster",
        conflicts_with = "refresh_roster"
    )]
    device: Option<String>,
    /// Eigenes privates Verzeichnis des neuen Locator-Signierers.
    #[arg(
        long,
        required_unless_present = "refresh_roster",
        conflicts_with = "refresh_roster"
    )]
    authority_directory: Option<PathBuf>,
    /// Unabhängig geprüfter öffentlicher ML-DSA-87-Schlüssel.
    #[arg(
        long,
        required_unless_present = "refresh_roster",
        conflicts_with = "refresh_roster"
    )]
    authority_public_key_hex: Option<String>,
    #[arg(
        long,
        required_unless_present = "refresh_roster",
        conflicts_with = "refresh_roster"
    )]
    authority_id: Option<String>,
    #[arg(
        long,
        required_unless_present = "refresh_roster",
        conflicts_with = "refresh_roster"
    )]
    authority_version: Option<u32>,
    /// Eigenes privates Verzeichnis für das Gerätejournal.
    #[arg(
        long,
        required_unless_present = "refresh_roster",
        conflicts_with = "refresh_roster"
    )]
    journal_directory: Option<PathBuf>,
    /// Privates Verzeichnis für die öffentliche Rolle und Wiederherstellungen.
    #[arg(
        long,
        required_unless_present = "refresh_roster",
        conflicts_with = "refresh_roster"
    )]
    recovery_directory: Option<PathBuf>,
    /// Exakte Vorschau bestätigen. Die neue Rolle ist bei jedem Wechsel erforderlich.
    #[arg(long)]
    confirm: Option<String>,
}

pub(crate) fn run(global: &GlobalArgs, args: Arguments) -> std::result::Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = global
        .profile
        .clone()
        .unwrap_or_else(|| harw_home::active_profile_name(&home));
    let remote = crate::session_serve_remote::remote_state_dir_for_profile(&home, &profile)?;
    let owner = PrivateDirectory::open(&remote)?;
    let cfg = PrivateDirectory::open(args.config.parent().ok_or(INVALID)?)?;
    let name = args
        .config
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or(INVALID)?;
    let file = cfg.file(name)?.ok_or(INVALID)?;
    let mut bytes = Vec::new();
    (&file)
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID)?;
    let config = Controller::decode(&bytes)?;
    let mut image: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    let key = decode_hex(&config.authority_public_key_hex).ok_or(INVALID)?;
    let anchor = config
        .genesis
        .anchor(&config.scope, digest(&key))
        .map_err(|_| INVALID)?;
    let floor = config
        .retained_checkpoint
        .unwrap_or_else(|| store::checkpoint(anchor, anchor, anchor, 1, None));
    // The operator opens the existing private journal under the very same
    // exclusive signer and controller leases. It never signs an old decision.
    let signer = LocatorSigner::open(
        &config.authority_directory,
        config.scope.clone(),
        key.clone(),
    )?;
    let primary = Journal::open(
        &config.journal_directory,
        signer,
        config.genesis.clone(),
        floor,
        false,
    )?;
    let dir = primary.directory();
    if args.refresh_roster {
        return refresh::Inspection {
            config: &config,
            directory: &cfg,
            name,
            file: &file,
            bytes: &bytes,
            primary: &primary,
            remote: &owner,
            profile: &profile,
        }
        .run(&args);
    }
    let main = primary.current()?;
    let joined = committed_record(&main, anchor)?;
    if ClientPublicationFence::retained(&remote)? != Some((anchor, joined))
        || dir.file(wal::NAME)?.is_some()
        || dir.file("controller-v1.withdrawn")?.is_some()
    {
        return Err(INVALID.into());
    }
    let high_water = main.next_generation()?.checked_sub(1).ok_or(INVALID)?;
    let lineage = match main.completed.last() {
        Some(row) => row
            .decision
            .as_ref()
            .ok_or(INVALID)?
            .decision
            .commitment()
            .map_err(|_| INVALID)?,
        None => anchor,
    };
    config.active_generation(&main.active, high_water)?;
    let binding = Registry::open(remote.clone())?;
    let selected =
        DeviceId::try_from_str(args.device.as_deref().ok_or(INVALID)?).map_err(|_| INVALID)?;
    let member = binding.owner_provisioning_membership(&selected)?;
    let (_members, revision, _) = binding.rollover_memberships(&[member.node.as_str()])?;
    if member.tenant.as_str() != config.scope.tenant {
        return Err(INVALID.into());
    }
    let mut scope = config.scope.clone();
    scope.recipient_node = member.node.as_str().to_owned();
    scope.recipient_fingerprint = member.key_fingerprint;
    scope.enrollment_revision = member.issued_revision;
    scope.policy_revision = revision;
    scope
        .authority_id
        .clone_from(args.authority_id.as_ref().ok_or(INVALID)?);
    scope.authority_version = args.authority_version.ok_or(INVALID)?;
    let role_id = scope.commitment().map_err(|_| INVALID)?;
    let authority =
        decode_hex(args.authority_public_key_hex.as_deref().ok_or(INVALID)?).ok_or(INVALID)?;
    let genesis = main.active.clone();
    let root = genesis
        .anchor_at_floor(&scope, digest(&authority), high_water)
        .map_err(|_| INVALID)?;
    let role = Participant {
        recipient_public_key_hex: recipient_pin(&owner, &scope)?,
        authority_public_key_hex: HEXLOWER.encode(&authority),
        authority_directory: args.authority_directory.clone().ok_or(INVALID)?,
        journal_directory: args.journal_directory.clone().ok_or(INVALID)?,
        recovery_directory: args.recovery_directory.clone().ok_or(INVALID)?,
        retained_checkpoint: store::checkpoint(root, root, root, high_water, None),
        genesis_high_water: high_water,
        joined_lineage: lineage,
        scope,
        genesis,
        joined_record: joined,
        provision: false,
        reconcile: false,
    };
    role.verify_join(&main, anchor)?;
    let mut desired = config.recipients.clone();
    let retained = desired.last().map(Participant::identity).transpose()? == Some(role.identity()?);
    if !retained {
        desired.push(role.clone());
    }
    config.validate_storage(&key, &desired)?;
    let (review, _locks) = policy::Roster::proposed(dir, &owner, &config.scope, anchor, &desired)?;
    if recipient_pin(&owner, &config.scope)? != config.recipient_public_key_hex.to_ascii_lowercase()
    {
        return Err(INVALID.into());
    }
    // Existing journals must be complete, current and independently pinned
    // before the roster grows. Their genesis never moves to the current tip.
    let mut existing = Vec::new();
    for child in &config.recipients {
        let member = open_existing(child, &owner, &main, anchor)?;
        member.verify_history(&main)?;
        existing.push(member);
    }
    let export = PrivateDirectory::open(&role.recovery_directory)?;
    let filename = format!("client-role-{}.json", HEXLOWER.encode(&role_id));
    let mut public = json!({
        "version":VERSION,
        "scope":role.scope,
        "genesis_locator":role.genesis.locator,
        "genesis_generation":role.genesis.generation,
        "authority_public_key_hex":role.authority_public_key_hex,
    });
    if high_water != role.genesis.generation {
        public["genesis_high_water"] = json!(high_water);
    }
    if wal::read::<Value>(&export, &filename, MAX)?.is_some_and(|prior| prior != public) {
        return Err(CONFLICT.into());
    }
    let journal = PrivateDirectory::open(&role.journal_directory)?;
    let signer = LocatorSigner::open(
        &role.authority_directory,
        role.scope.clone(),
        authority.clone(),
    )?;
    let mut updated = image.clone();
    for participant in &mut desired {
        participant.provision = false;
        participant.reconcile = false;
    }
    updated["recipients"] = serde_json::to_value(&desired).map_err(|_| INVALID)?;
    updated["provision"] = json!(false);
    updated["reconcile"] = json!(false);
    updated["retained_checkpoint"] = json!(main.checkpoint);
    let next = serde_json::to_vec(&updated).map_err(|_| INVALID)?;
    Controller::decode(&next)?;
    let summary = json!({
        "operation":"add_required_client_recipient_v1",
        "profile":profile,
        "service":role.scope.service,
        "server":role.scope.node,
        "server_pin":HEXLOWER.encode(&role.scope.transport_fingerprint),
        "tenant":role.scope.tenant,
        "device":args.device,
        "node":role.scope.recipient_node,
        "device_pin":HEXLOWER.encode(&role.scope.recipient_fingerprint),
        "authority":role.scope.authority_id,
        "authority_version":role.scope.authority_version,
        "authority_pin":HEXLOWER.encode(&digest(&authority)),
        "enrollment_revision":role.scope.enrollment_revision,
        "policy_revision":revision,
        "generation":main.active.generation,
        "genesis_high_water":high_water,
        "lineage":HEXLOWER.encode(&lineage),
        "joined_record":HEXLOWER.encode(&joined),
        "checkpoint":HEXLOWER.encode(&main.checkpoint),
        "config":args.config,
        "journal":role.journal_directory,
        "role":export.path.join(&filename),
        "required":desired.len()+1,
        "already_installed":retained,
    });
    let approval = serde_json::to_vec(&(summary.clone(), digest(&bytes), digest(&next), &review))
        .map_err(|_| INVALID)?;
    let token = HEXLOWER.encode(&digest(&approval));
    let Some(confirmation) = &args.confirm else {
        println!("{}", json!({"review":summary,"confirm":token}));
        return Ok(());
    };
    if *confirmation != token {
        return Err(CONFLICT.into());
    }
    let stable = || -> Result<()> {
        cfg.still_owned()?;
        owner.still_owned()?;
        journal.still_owned()?;
        let mut current = Vec::new();
        cfg.file(name)?
            .ok_or(CONFLICT)?
            .take(MAX + 1)
            .read_to_end(&mut current)
            .map_err(|_| CONFLICT)?;
        if current != bytes
            || !cfg.same_file(name, &file)?
            || dir.file(wal::NAME)?.is_some()
            || dir.file("controller-v1.withdrawn")?.is_some()
            || primary.current()?.revision != main.revision
            || ClientPublicationFence::retained(&remote)? != Some((anchor, joined))
            || policy::Roster::proposed(dir, &owner, &config.scope, anchor, &desired)?.0 != review
        {
            return Err(CONFLICT);
        }
        Ok(())
    };
    stable()?;
    let mut installed = None;
    if !retained {
        let fresh = journal.file("controller.lock")?.is_none();
        let opened = Journal::open_recipient_at(
            &role.journal_directory,
            signer,
            role.genesis.clone(),
            high_water,
            role.retained_checkpoint,
            fresh,
        )?;
        let view = opened.current()?;
        if view.pending.is_some() || !view.completed.is_empty() || view.active != main.active {
            return Err(CONFLICT.into());
        }
        installed = Some(opened);
        stable()?;
        // Roster first. A crash here blocks both old and partial plans. The
        // same exact review can finish this installation without re-signing.
        review.install(dir)?;
        stable()?;
        wal::write(&cfg, name, &updated)?;
        image = wal::read(&cfg, name, MAX)?.ok_or(CONFLICT)?;
        if image != updated {
            return Err(CONFLICT.into());
        }
    }
    if let Some(current) = &installed {
        if current.current()?.checkpoint != role.retained_checkpoint {
            return Err(CONFLICT.into());
        }
    }
    for member in &existing {
        member.verify_history(&primary.current()?)?;
    }
    if wal::read::<Value>(&cfg, name, MAX)?.as_ref() != Some(&image) {
        return Err(CONFLICT.into());
    }
    verify_enrollment(dir, &remote, &config.scope, anchor, &desired)?;
    if ClientPublicationFence::retained(&remote)? != Some((anchor, joined)) {
        return Err(CONFLICT.into());
    }
    wal::write(&export, &filename, &public)?;
    println!("{}", json!({"installed":summary}));
    Ok(())
}

fn open_existing(
    child: &Participant,
    owner: &PrivateDirectory,
    main: &View,
    anchor: Digest,
) -> Result<Member> {
    child.verify_join(main, anchor)?;
    if recipient_pin(owner, &child.scope)? != child.recipient_public_key_hex.to_ascii_lowercase() {
        return Err(INVALID);
    }
    let mut current = child.clone();
    current.provision = false;
    current.reconcile = false;
    current.open()
}

fn committed_record(view: &View, anchor: Digest) -> Result<Digest> {
    if view.pending.is_some() {
        return Err("Für die neue Rolle muss die letzte Generation vollständig bestätigt sein.");
    }
    active_record(view, anchor)
}

fn active_record(view: &View, anchor: Digest) -> Result<Digest> {
    match view.active_handover() {
        None if view.active.generation == 1 => Ok(anchor),
        Some(state) => state
            .decision
            .as_ref()
            .ok_or(INVALID)?
            .decision
            .commitment()
            .map_err(|_| INVALID),
        None => Err(INVALID),
    }
}

fn recipient_pin(remote: &PrivateDirectory, scope: &RouteScope) -> Result<String> {
    remote.still_owned()?;
    let text = crate::session_serve_remote::read_peer_pins(&remote.path.join(PEERS_FILE))
        .map_err(|_| INVALID)?;
    let mut pins = text.lines().filter_map(|row| {
        let (node, pin) = row.trim().split_once('|')?;
        (node.trim() == scope.recipient_node).then(|| pin.trim())
    });
    let bytes = decode_hex(pins.next().ok_or(INVALID)?).ok_or(INVALID)?;
    if pins.next().is_some() || node_key_fingerprint(&bytes) != Some(scope.recipient_fingerprint) {
        return Err(INVALID);
    }
    Ok(HEXLOWER.encode(&bytes))
}

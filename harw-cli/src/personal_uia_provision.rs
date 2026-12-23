//! Explicit local operator provisioning of the read-only Personal UIA route.

pub(crate) mod access;
pub(crate) mod device_list;
mod files;
mod migration;
mod operations;
pub(crate) mod remote;

use std::{
    ffi::OsStr,
    fs::File,
    io,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_agent_dsl::roles::AgentRoleId;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow,
    write_atomic_at_with_outcome,
};
use harw_infra_client::KeyRef;
use harw_node_listener::RegistryIdentityMapper;
use harw_node_transport::node_key_fingerprint;
use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef, is_safe_display_name,
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::HostError;
use harw_session_host::membership::VerifiedUserMembership;
use harw_session_host::record::RecordStore;
use harw_session_host::uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord};
use harw_session_host::uia_grants::AssistantMembershipGate;
use harw_session_store::TranscriptStore;
use harw_tui::i18n::tr_args_for;
use harw_types::{ContentDigest, DeviceId, NodeId, SessionId};
use serde::Serialize;

use crate::{
    admin::membership::Registry,
    cli::GlobalArgs,
    output::Printer,
    session_listener::NODE_IDENTITY_NAMESPACE,
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::{
        CONFIG_FILE, Config, FLEET_FILE, StoreSlot, load_profile,
    },
};

pub(super) const STORE: &str = "personal-uia";
const LOCK: &str = ".personal-uia-provision.lock";
pub(super) const INVALID_CONFIRMATION: &str =
    "Bestätigung ungültig oder Grundlage geändert. Erstelle eine neue Vorschau.";
pub(super) const STORAGE_ERROR: &str =
    "Personal-UIA-Verzeichnis konnte nicht sicher gelesen oder geschrieben werden.";

struct ProvisionPlan {
    profile_name: String,
    remote_dir: PathBuf,
    remote: File,
    profile_sessions: PathBuf,
    member: VerifiedUserMembership,
    record: PersonalUiaRecord,
    display_name: String,
    slot: StoreSlot,
}

struct Ids {
    instance: AssistantInstanceId,
    session: SessionId,
}

impl Ids {
    fn new() -> Result<Self, String> {
        Ok(Self {
            instance: AssistantInstanceId::parse(SessionId::new().as_str())
                .map_err(|_| "Personal-UIA-ID konnte nicht erzeugt werden.")?,
            session: SessionId::new(),
        })
    }

    /// The same review of the guided setup always proposes the same pair, so
    /// that an interrupted publication can be recognized afterwards.
    fn from_seed(seed: ContentDigest) -> Result<Self, String> {
        let instance = setup_instance_id(seed)?;
        let session = seeded_uuid("harw.setup.assistant-session/v1", seed);
        if !is_uuid_v4(&session) || instance == session {
            return Err(INVALID_CONFIRMATION.into());
        }
        Ok(Self {
            instance: AssistantInstanceId::parse(&instance).map_err(|_| INVALID_CONFIRMATION)?,
            session: SessionId::try_from_str(&session).map_err(|_| INVALID_CONFIRMATION)?,
        })
    }

    fn from_confirmation(token: &str) -> Result<Self, String> {
        if token.len() != 138 {
            return Err(INVALID_CONFIRMATION.into());
        }
        let (instance, rest) = token.split_once('.').ok_or(INVALID_CONFIRMATION)?;
        let (session, digest) = rest.split_once('.').ok_or(INVALID_CONFIRMATION)?;
        if !is_uuid_v4(instance)
            || !is_uuid_v4(session)
            || instance == session
            || digest.len() != 64
            || !digest.bytes().all(lowercase_hex)
        {
            return Err(INVALID_CONFIRMATION.into());
        }
        Ok(Self {
            instance: AssistantInstanceId::parse(instance).map_err(|_| INVALID_CONFIRMATION)?,
            session: SessionId::try_from_str(session).map_err(|_| INVALID_CONFIRMATION)?,
        })
    }
}

fn seeded_uuid(domain: &str, seed: ContentDigest) -> String {
    let digest = ContentDigest::of(&[domain.as_bytes(), b"\0", seed.as_bytes()].concat());
    let mut id = [0; 16];
    id.copy_from_slice(&digest.as_bytes()[..16]);
    id[6] = (id[6] & 0x0f) | 0x40;
    id[8] = (id[8] & 0x3f) | 0x80;
    let hex = data_encoding::HEXLOWER.encode(&id);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The instance which one review of the guided setup would provision.
pub(crate) fn setup_instance_id(seed: ContentDigest) -> Result<String, String> {
    let id = seeded_uuid("harw.setup.assistant-instance/v1", seed);
    if !is_uuid_v4(&id) {
        return Err(INVALID_CONFIRMATION.into());
    }
    Ok(id)
}

/// One provisioning of the guided setup. It uses the same preview and the
/// same publication as [`run`], but the identifiers follow from the review.
pub(crate) struct SetupProvision(ProvisionPlan);

impl SetupProvision {
    pub(crate) async fn preview(
        home: &Path,
        definition: &str,
        device: &DeviceId,
        seed: ContentDigest,
    ) -> Result<Self, String> {
        let plan = prepare(home, definition, device, Ids::from_seed(seed)?).await?;
        plan.check_preview()?;
        Ok(Self(plan))
    }

    pub(crate) fn confirmation(&self) -> Result<String, String> {
        self.0.confirmation()
    }

    pub(crate) fn profile_name(&self) -> &str {
        &self.0.profile_name
    }

    pub(crate) fn record(&self) -> &PersonalUiaRecord {
        &self.0.record
    }

    /// Display name of the installed definition.
    pub(crate) fn display_name(&self) -> &str {
        &self.0.display_name
    }

    /// Publishes exactly the approved plan. No device grant is created.
    pub(crate) fn apply(&self, approved: &str) -> Result<(), String> {
        if self.confirmation()? != approved {
            return Err(INVALID_CONFIRMATION.into());
        }
        self.0.apply()
    }

    /// Whether the catalog holds no record of this plan. After a refusal
    /// this separates an untouched store from an interrupted publication.
    pub(crate) fn unrecorded(&self) -> bool {
        unrecorded(&self.0.remote, &self.0.record.instance).unwrap_or(false)
    }
}

fn unrecorded(remote: &File, instance: &AssistantInstanceKey) -> Result<bool, HostError> {
    let mut directory = remote.try_clone()?;
    for name in [STORE, "catalog"] {
        directory = match open_dir_at(directory.as_fd(), Path::new(name)) {
            Ok(next) => next,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error.into()),
        };
    }
    let catalog = PersonalUiaCatalog::from_directory(directory)?;
    Ok(catalog.read(instance)?.is_none())
}

/// One instance of the owner as stored locally.
pub(crate) struct LocalAssistant {
    pub(crate) instance: String,
    pub(crate) definition: DefinitionRef,
    pub(crate) active: bool,
}

/// The instances of the owner of `device`, by plain local reads. A profile
/// entry without its catalog record is an error, never an absent instance.
pub(crate) fn local_assistants(
    home: &Path,
    device: &DeviceId,
) -> Result<(VerifiedUserMembership, Vec<LocalAssistant>), String> {
    let remote_dir = crate::session_serve_remote::remote_state_dir(home)?;
    let remote = open_private(&remote_dir).map_err(|_| STORAGE_ERROR)?;
    let member = Registry::open(remote_dir)?.owner_provisioning_membership(device)?;
    let assistants = read_assistants(&remote, &member).map_err(|_| STORAGE_ERROR)?;
    Ok((member, assistants))
}

fn read_assistants(
    remote: &File,
    member: &VerifiedUserMembership,
) -> Result<Vec<LocalAssistant>, HostError> {
    Ok(read_records(remote, member)?
        .into_iter()
        .map(|record| LocalAssistant {
            instance: record.instance.instance_id.as_str().to_owned(),
            active: record.is_active(),
            definition: record.definition,
        })
        .collect())
}

fn read_records(
    remote: &File,
    member: &VerifiedUserMembership,
) -> Result<Vec<PersonalUiaRecord>, HostError> {
    let profile = load_profile(remote)?;
    let mut keys = profile
        .entries()
        .map(|(key, _)| key)
        .filter(|key| key.scope.tenant == member.tenant && key.scope.user_id == member.user_id)
        .peekable();
    if keys.peek().is_none() {
        return Ok(Vec::new());
    }
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    require_private_directory(&state)?;
    let catalog =
        PersonalUiaCatalog::from_directory(open_dir_at(state.as_fd(), Path::new("catalog"))?)?;
    keys.map(|key| catalog.read(key)?.ok_or(HostError::Revoked))
        .collect()
}

/// The installed UIA definition and its display name, without the AuthHub.
pub(crate) fn installed_for_setup(
    config: &harw_config::ResolvedConfig,
    id: &str,
) -> Result<(DefinitionRef, String), String> {
    let installed = ConfigAgents::from_config(config)
        .map_err(|_| "Installierte UIA-Definitionen konnten nicht aufgelöst werden.")?;
    installed_definition(&installed, id)
}

/// Preview a fresh binding, or apply the single exact displayed plan.
pub(crate) fn run(
    global: &GlobalArgs,
    definition_id: &str,
    owner_device: &str,
    confirm: Option<&str>,
) -> Result<(), String> {
    let ids = match confirm {
        Some(token) => Ids::from_confirmation(token)?,
        None => Ids::new()?,
    };
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(owner_device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let plan = runtime.block_on(prepare(&home, definition_id, &device, ids))?;
    let token = plan.confirmation()?;
    match confirm {
        Some(input) if input == token.as_str() => plan.apply()?,
        Some(_) => return Err(INVALID_CONFIRMATION.into()),
        None => plan.check_preview()?,
    }
    let report = Report {
        version: 1,
        state: if confirm.is_some() {
            "provisioned"
        } else {
            "preview"
        },
        profile: &plan.profile_name,
        node: plan.record.coordinator_node.as_str(),
        coordinator_key_fingerprint: data_encoding::HEXLOWER.encode(&plan.record.coordinator_key),
        tenant: plan.member.tenant.as_str(),
        owner_user_id: &plan.member.user_id,
        membership_device: plan.member.device.as_str(),
        membership_revision: plan.member.issued_revision,
        definition: &plan.record.definition,
        display_name: &plan.display_name,
        instance_id: plan.record.instance.instance_id.as_str(),
        canonical_session_id: plan.record.canonical_session.as_str(),
        confirmation: confirm.is_none().then_some(token.as_str()),
        device_grant_created: false,
        standing_persona_command: confirm.and_then(|_| {
            standing_persona_command(
                plan.member.device.as_str(),
                plan.record.instance.instance_id.as_str(),
            )
        }),
    };
    // The plan is already applied. An unreadable language setting must not
    // turn that into a failure.
    let language =
        crate::onboarding::setup_language(&home).unwrap_or(harw_config::UiLanguage::English);
    Printer::new(global.output()).value(
        &report.text(language),
        serde_json::to_value(&report)
            .map_err(|_| "Personal-UIA-Vorschau konnte nicht ausgegeben werden.")?,
    )
}

/// The separately reviewed next step. Provisioning cannot approve it, because
/// neither a model route nor a device grant exists yet.
fn standing_persona_command(device: &str, instance: &str) -> Option<String> {
    if device.chars().any(char::is_control) {
        return None;
    }
    let plain = device
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'));
    let device = if plain {
        device.to_owned()
    } else {
        format!("'{}'", device.replace('\'', r"'\''"))
    };
    Some(format!(
        "harw uia persona --device {device} --instance {instance} grant --until-revoked --purposes converse,explain,explore-idea,draft,plan --allow-canonical-readership"
    ))
}

#[cfg(test)]
pub(crate) async fn provision_fixture(
    home: &Path,
    device: &DeviceId,
    definition_id: &str,
) -> Result<PersonalUiaRecord, String> {
    let plan = prepare(home, definition_id, device, Ids::new()?).await?;
    plan.check_preview()?;
    plan.apply()?;
    Ok(plan.record)
}

fn installed_definition(
    installed: &ConfigAgents,
    definition_id: &str,
) -> Result<(DefinitionRef, String), String> {
    let executable = installed
        .executable_agents
        .get(definition_id)
        .filter(|definition| definition.role() == AgentRoleId::UserInterface)
        .ok_or("Die ausgewählte UIA-Definition ist nicht installiert.")?;
    let digest = executable
        .snapshot_id()
        .to_string()
        .parse::<ContentDigest>()
        .map_err(|_| "Installierter UIA-Snapshot ist ungültig.")?;
    let display_name = installed
        .agent_irs
        .get(definition_id)
        .and_then(|definition| definition.name.as_ref())
        .filter(|name| is_safe_display_name(name))
        .ok_or("Die ausgewählte UIA benötigt einen gültigen Anzeigenamen.")?
        .clone();
    let definition = DefinitionRef {
        id: definition_id.to_owned(),
        revision: NonZeroU64::MIN,
        digest,
    };
    definition
        .validate()
        .map_err(|_| "Installierte UIA-Definition ist ungültig.")?;
    Ok((definition, display_name))
}

async fn prepare(
    home: &Path,
    definition_id: &str,
    device: &DeviceId,
    ids: Ids,
) -> Result<ProvisionPlan, String> {
    let profile_name = harw_home::active_profile_name(home);
    let profile = harw_home::profile_dir(home, &profile_name)
        .map_err(|_| "Aktives Profil nicht verfügbar.")?;
    let remote_dir = profile.join(STATE_DIR_NAME).join("remote");
    let remote = open_private(&remote_dir).map_err(|_| STORAGE_ERROR)?;
    let registry = Registry::open(remote_dir.clone())?;
    let member = registry.owner_provisioning_membership(device)?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile.clone()])
        .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
    let (node, fingerprint) = local_coordinator(&config).await?;

    let installed = ConfigAgents::from_config(&config)
        .map_err(|_| "Installierte UIA-Definitionen konnten nicht aufgelöst werden.")?;
    let (definition, display_name) = installed_definition(&installed, definition_id)?;
    let scope = AssistantScope {
        issuer: node.clone(),
        issuer_key_fingerprint: fingerprint,
        tenant: member.tenant.clone(),
        user_id: member.user_id.clone(),
    };
    scope
        .validate()
        .map_err(|_| "Mitgliedschaft passt nicht zur lokalen Personal-UIA-Autorität.")?;
    let store_dir = config.harness.session.store_dir.trim();
    let profile_sessions = if store_dir.is_empty() {
        profile.join("sessions")
    } else {
        profile.join(store_dir)
    };

    let instance = AssistantInstanceKey {
        scope,
        instance_id: ids.instance,
    };
    let slot = load_profile(&remote)
        .and_then(|configured| configured.slot_for_provisioning(&instance))
        .map_err(|error| error.to_string())?;
    Ok(ProvisionPlan {
        profile_name,
        remote_dir,
        remote,
        profile_sessions,
        member,
        display_name,
        record: PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance,
            coordinator_node: node,
            coordinator_key: fingerprint,
            canonical_session: ids.session,
            definition,
            config_revision: NonZeroU64::MIN,
            model_route: None,
        },
        slot,
    })
}

pub(super) async fn local_coordinator(
    config: &harw_config::discovery::ResolvedConfig,
) -> Result<(NodeId, [u8; 32]), String> {
    let section = &config.harness.session_listener;
    let listener = crate::session_listener::plan(section)?;
    if !section.enabled || !listener.onion {
        return Err(
            "Personal UIA erfordert den eingerichteten Client-Onion-Listener dieses Profils."
                .into(),
        );
    }
    let infrastructure = config
        .infrastructure
        .as_ref()
        .ok_or("Personal UIA benötigt den AuthHub des lokalen Client-Onion-Listeners.")?;
    let client = crate::secret_store::authhub_client(infrastructure)?;
    let key_ref = KeyRef::latest(NODE_IDENTITY_NAMESPACE, listener.node.as_str())
        .map_err(|_| "Schlüsselreferenz des lokalen Client-Onion-Nodes ist ungültig.")?;
    let public_key = client
        .public_key(&key_ref)
        .await
        .map_err(|_| "Lokaler Client-Onion-Schlüssel ist nicht verfügbar.")?
        .into_vec();
    let fingerprint =
        node_key_fingerprint(&public_key).ok_or("Lokaler Client-Onion-Schlüssel ist ungültig.")?;
    Ok((listener.node, fingerprint))
}

impl ProvisionPlan {
    fn confirmation(&self) -> Result<String, String> {
        let directory = self.remote.metadata().map_err(|_| STORAGE_ERROR)?;
        let mut exact = serde_json::to_vec(&(
            "harw.personal-uia.provision/v1",
            &self.profile_name,
            directory.dev(),
            directory.ino(),
            &self.profile_sessions,
            &self.member.device,
            &self.member.node,
            self.member.key_fingerprint,
            self.member.issued_revision,
            &self.record,
            &self.display_name,
        ))
        .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
        if self.slot == StoreSlot::Independent {
            exact.extend_from_slice(b"\0harw.personal-uia.independent-store/v1");
        }
        Ok(format!(
            "{}.{}.{}",
            self.record.instance.instance_id.as_str(),
            self.record.canonical_session.as_str(),
            ContentDigest::of(&exact),
        ))
    }

    fn check_preview(&self) -> Result<(), String> {
        let configured = load_profile(&self.remote).map_err(|_| STORAGE_ERROR)?;
        if configured.slot(&self.record.instance).is_some()
            || configured.slot_for_provisioning(&self.record.instance).ok() != Some(self.slot)
        {
            return Err(INVALID_CONFIRMATION.into());
        }
        self.require_fresh_session()
            .map_err(|error| error.to_string())
    }

    fn require_fresh_session(&self) -> Result<(), HostError> {
        let id = &self.record.canonical_session;
        let hosted = RecordStore::new(&self.remote_dir.join("host"));
        let private_transcript = TranscriptStore::new(&self.remote_dir.join("sessions"));
        let profile_transcript = TranscriptStore::new(&self.profile_sessions);
        let instance_root = self.slot.relative_root(&self.record.instance)?;
        let personal_transcript = TranscriptStore::new(
            &self
                .remote_dir
                .join(STORE)
                .join(instance_root)
                .join("transcripts"),
        );
        // Inspect only the exact proposed session, including a partial record.
        // Never adopt an existing session into the new assistant.
        for path in [
            hosted.root().join(format!("{}.json", id.as_str())),
            private_transcript.transcript_path(id)?,
            profile_transcript.transcript_path(id)?,
            personal_transcript.transcript_path(id)?,
        ] {
            match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => {
                    return Err(HostError::Denied(
                        "Die ausgewählte Gesprächs-ID ist bereits belegt.".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn apply(&self) -> Result<(), String> {
        let _policy = lock_current_remote(&self.remote_dir, &self.remote)?;
        let registry = Registry::open(self.remote_dir.clone())?;
        registry
            .with_current_member(&self.member, &mut || self.publish())
            .map_err(|error| error.to_string())
    }

    fn publish(&self) -> Result<(), HostError> {
        let lock = open_beneath(
            self.remote.as_fd(),
            Path::new(LOCK),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        if lock.metadata()?.nlink() != 1 || lock.try_lock().is_err() {
            return Err(HostError::Busy(
                "Personal-UIA-Provisionierung ist belegt.".into(),
            ));
        }
        let configured = load_profile(&self.remote)?;
        if configured.slot_for_provisioning(&self.record.instance)? != self.slot {
            return Err(HostError::Busy(INVALID_CONFIRMATION.into()));
        }
        let already_published = configured.slot(&self.record.instance).is_some();

        let state = private_child(&self.remote, STORE)?;
        let catalog_dir = private_child(&state, "catalog")?;
        let catalog = PersonalUiaCatalog::from_directory(catalog_dir.try_clone()?)?;
        let instance_state = match self.slot {
            StoreSlot::Legacy => state.try_clone()?,
            StoreSlot::Independent => {
                let relative = self.slot.relative_root(&self.record.instance)?;
                let name = relative
                    .file_name()
                    .and_then(OsStr::to_str)
                    .ok_or(HostError::Revoked)?;
                let instances = private_child(&state, "instances")?;
                let instance = private_child(&instances, name)?;
                instances.sync_all()?;
                instance
            }
        };
        let _grants = private_child(&instance_state, "grants")?;
        let _transcripts = private_child(&instance_state, "transcripts")?;
        match catalog.read(&self.record.instance)? {
            Some(existing) => {
                // Publication is idempotent even after an interrupted directory
                // sync. Never derive a creation instant from a retry or a preview.
                let mut expected = self.record.clone();
                expected.created_at = existing.created_at;
                if existing != expected {
                    return Err(HostError::Revoked);
                }
            }
            None if already_published => return Err(HostError::Revoked),
            None => {
                self.require_fresh_session()?;
                let mut record = self.record.clone();
                record.created_at = Some(jiff::Timestamp::now());
                catalog.compare_and_set(None, &record)?;
            }
        }
        // A retry can observe a prior write whose directory sync failed.
        // Make its exact catalog and parent links durable before publication.
        catalog_dir.sync_all()?;
        instance_state.sync_all()?;
        state.sync_all()?;
        self.remote.sync_all()?;
        if already_published {
            return Ok(());
        }
        let (file, bytes) = match self.slot {
            StoreSlot::Legacy => {
                let config = Config {
                    version: 1,
                    owner: self.record.instance.scope.clone(),
                    instance: self.record.instance.instance_id.clone(),
                };
                let bytes = serde_json::to_vec(&config).map_err(|_| {
                    HostError::Storage(
                        "Personal-UIA-Konfiguration konnte nicht kodiert werden.".into(),
                    )
                })?;
                (CONFIG_FILE, bytes)
            }
            StoreSlot::Independent => (
                FLEET_FILE,
                configured.encode_additional(&self.record.instance)?,
            ),
        };
        match write_atomic_at_with_outcome(
            self.remote.as_fd(), OsStr::new(file), &bytes, AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Personal-UIA-Schreibstatus unklar. Dieselbe Bestätigung kann den exakten Eintrag erneut prüfen.".into(),
            )),
        }
    }
}

pub(super) fn lock_current_remote(path: &Path, remote: &File) -> Result<File, String> {
    let mapper = RegistryIdentityMapper::new(path);
    let policy = mapper
        .try_lock_human_policy()
        .map_err(|_| "Geräte- und Peer-Pin-Policy konnte nicht sicher gesperrt werden.")?;
    require_private_directory(&policy).map_err(|_| STORAGE_ERROR)?;
    let original = remote.metadata().map_err(|_| STORAGE_ERROR)?;
    let reopened = policy.metadata().map_err(|_| STORAGE_ERROR)?;
    if (original.dev(), original.ino()) != (reopened.dev(), reopened.ino()) {
        return Err(INVALID_CONFIRMATION.into());
    }
    Ok(policy)
}

pub(super) fn open_private(path: &Path) -> io::Result<File> {
    let directory = File::from(open_dir_nofollow(path)?);
    require_private_directory(&directory)?;
    Ok(directory)
}

pub(super) fn private_child(parent: &File, name: &str) -> io::Result<File> {
    let name = Path::new(name);
    let created = mkdir_at(parent.as_fd(), name, 0o700)?;
    let directory = open_dir_at(parent.as_fd(), name)?;
    require_private_directory(&directory)?;
    if created {
        parent.sync_all()?;
    }
    Ok(directory)
}

fn require_private_directory(directory: &File) -> io::Result<()> {
    ensure_owned_directory(directory)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            STORAGE_ERROR,
        ));
    }
    Ok(())
}

fn lowercase_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
}

fn is_uuid_v4(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
        && bytes.iter().copied().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                lowercase_hex(byte)
            }
        })
}

#[derive(Serialize)]
struct Report<'a> {
    version: u8,
    state: &'static str,
    profile: &'a str,
    node: &'a str,
    coordinator_key_fingerprint: String,
    tenant: &'a str,
    owner_user_id: &'a str,
    membership_device: &'a str,
    membership_revision: u64,
    definition: &'a DefinitionRef,
    display_name: &'a str,
    instance_id: &'a str,
    canonical_session_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<&'a str>,
    device_grant_created: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    standing_persona_command: Option<String>,
}

impl Report<'_> {
    fn text(&self, language: harw_config::UiLanguage) -> String {
        let action = match self.confirmation {
            Some(token) => format!("Bestätigung für --confirm: {token}"),
            None => "Provisioniert. Der laufende Gateway muss die Konfiguration beim nächsten Start laden.".to_owned(),
        };
        let next = self
            .standing_persona_command
            .as_ref()
            .map_or_else(String::new, |command| {
                let hint = tr_args_for(
                    language,
                    "personal.persona_standing_next",
                    "After confirming the model route and chat access, you can review the persona approval for every message: {command}",
                    &[("command", command)],
                );
                format!("\n{hint}")
            });
        format!(
            "Personal UIA: {}\nProfil: {}\nCoordinator: {} ({})\nMitgliedschaft: {}/{} · {} (Revision {})\nDefinition: {} ({})\nInstanz: {}\nGespräch: {}\n{}\nGerätezugriff erfordert eine separate Freigabe.{next}",
            self.display_name,
            self.profile.escape_default(),
            self.node.escape_default(),
            self.coordinator_key_fingerprint,
            self.tenant.escape_default(),
            self.owner_user_id.escape_default(),
            self.membership_device.escape_default(),
            self.membership_revision,
            self.definition.id.escape_default(),
            self.definition.digest,
            self.instance_id,
            self.canonical_session_id,
            action,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};
    use harw_types::{NodeId, TenantId};

    fn plan(root: &Path) -> TestResult<ProvisionPlan> {
        let ids = Ids::new().map_err(ctx("fixture identifiers"))?;
        let node = NodeId::try_from_str("fixture-node").map_err(ctx("fixture node"))?;
        let tenant = TenantId::try_from_str("fixture-tenant").map_err(ctx("fixture tenant"))?;
        let user_id = "fixture-user".to_owned();
        Ok(ProvisionPlan {
            profile_name: "fixture".into(),
            remote_dir: root.to_path_buf(),
            remote: open_private(root).map_err(ctx("private fixture directory"))?,
            profile_sessions: root.join("profile-sessions"),
            member: VerifiedUserMembership {
                tenant: tenant.clone(),
                user_id: user_id.clone(),
                device: DeviceId::try_from_str("fixture-device").map_err(ctx("fixture device"))?,
                node: NodeId::try_from_str("fixture-peer").map_err(ctx("fixture peer"))?,
                key_fingerprint: [2; 32],
                issued_revision: 1,
            },
            record: PersonalUiaRecord {
                created_at: None,
                lifecycle: Default::default(),
                profile_policy: None,
                instance: AssistantInstanceKey {
                    instance_id: ids.instance,
                    scope: AssistantScope {
                        issuer: node.clone(),
                        issuer_key_fingerprint: [1; 32],
                        tenant,
                        user_id,
                    },
                },
                coordinator_node: node,
                coordinator_key: [1; 32],
                canonical_session: ids.session,
                definition: DefinitionRef {
                    id: "fixture.agent.personal@1".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"fixture installed definition"),
                },
                config_revision: NonZeroU64::MIN,
                model_route: None,
            },
            display_name: "Sage".into(),
            slot: StoreSlot::Legacy,
        })
    }

    #[test]
    fn preview_writes_nothing_and_confirmation_binds_the_roster_and_definition() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture root"))?;
        let mut plan = plan(root.path())?;
        plan.check_preview().map_err(ctx("read-only preview"))?;
        assert!(
            std::fs::read_dir(root.path())
                .map_err(ctx("preview paths"))?
                .next()
                .is_none()
        );
        let exact = plan.confirmation().map_err(ctx("exact token"))?;
        let parsed = Ids::from_confirmation(&exact).map_err(ctx("parse token"))?;
        assert_eq!(parsed.session, plan.record.canonical_session);
        assert_eq!(parsed.instance, plan.record.instance.instance_id);
        assert!(Ids::from_confirmation(&format!("{exact}.unexpected")).is_err());
        plan.member.issued_revision += 1;
        assert_ne!(plan.confirmation().map_err(ctx("new roster token"))?, exact);
        plan.member.issued_revision -= 1;
        plan.record.definition.digest = ContentDigest::of(b"changed installed definition");
        assert_ne!(
            plan.confirmation().map_err(ctx("new definition token"))?,
            exact
        );
        Ok(())
    }

    #[test]
    fn setup_identifiers_follow_from_the_review_and_stay_valid() -> TestResult {
        let seed = ContentDigest::of(b"setup review");
        let first = Ids::from_seed(seed).map_err(ctx("seeded identifiers"))?;
        let again = Ids::from_seed(seed).map_err(ctx("same seed"))?;
        let other =
            Ids::from_seed(ContentDigest::of(b"another review")).map_err(ctx("another seed"))?;
        assert_eq!(first.instance, again.instance);
        assert_eq!(first.session, again.session);
        assert_ne!(first.instance, other.instance);
        assert_ne!(first.session, other.session);
        assert!(is_uuid_v4(first.instance.as_str()));
        assert!(is_uuid_v4(first.session.as_str()));
        assert_ne!(first.instance.as_str(), first.session.as_str());
        assert_eq!(
            setup_instance_id(seed).map_err(ctx("instance of the seed"))?,
            first.instance.as_str()
        );
        Ok(())
    }

    #[test]
    fn local_reads_list_only_complete_instances_of_the_owner() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture root"))?;
        let mut plan = plan(root.path())?;
        let list = |plan: &ProvisionPlan| read_assistants(&plan.remote, &plan.member);
        assert!(list(&plan).map_err(ctx("empty profile"))?.is_empty());
        plan.publish().map_err(ctx("publish fixture"))?;
        let found = list(&plan).map_err(ctx("read fixture"))?;
        assert!(found.len() == 1 && found[0].active);
        assert!(found[0].definition == plan.record.definition);
        assert_eq!(found[0].instance, plan.record.instance.instance_id.as_str());
        std::fs::remove_dir_all(root.path().join(STORE).join("catalog"))
            .map_err(ctx("remove catalog"))?;
        assert!(list(&plan).is_err());
        plan.member.user_id = "another-user".into();
        assert!(list(&plan).map_err(ctx("other owner"))?.is_empty());
        Ok(())
    }

    #[test]
    fn exact_publication_retries_with_no_device_grants_or_session() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture root"))?;
        let first = plan(root.path())?;
        first.publish().map_err(ctx("publish fixture"))?;
        first.publish().map_err(ctx("retry exact fixture"))?;
        let legacy_path = root.path().join(CONFIG_FILE);
        let legacy = std::fs::read(&legacy_path).map_err(ctx("legacy selector before fleet"))?;
        let config = some_or(
            crate::session_serve_remote::personal_uia::load_config(&first.remote)
                .map_err(ctx("load selector"))?,
            "selector",
        )?;
        assert!(config.owner == first.record.instance.scope);
        assert_eq!(config.instance, first.record.instance.instance_id);
        assert!(
            std::fs::read_dir(root.path().join(STORE).join("grants"))
                .map_err(ctx("fixture grants"))?
                .next()
                .is_none()
        );
        assert!(!root.path().join("host").exists());
        assert!(!root.path().join("sessions").exists());

        let different = plan(root.path())?;
        assert!(different.publish().is_err());
        let catalog = PersonalUiaCatalog::open(&root.path().join(STORE).join("catalog"))
            .map_err(ctx("open fixture catalog"))?;
        assert!(
            catalog
                .read(&different.record.instance)
                .map_err(ctx("read rejected fixture"))?
                .is_none(),
        );
        let mut published = some_or(
            catalog
                .read(&first.record.instance)
                .map_err(ctx("read committed fixture"))?,
            "committed fixture",
        )?;
        let created = some_or(published.created_at.take(), "publication time")?;
        assert!(published == first.record);
        first.publish().map_err(ctx("retry preserved timestamp"))?;
        assert_eq!(
            catalog
                .read(&first.record.instance)
                .map_err(ctx("read retried fixture"))?
                .and_then(|row| row.created_at),
            Some(created),
        );
        let mut second = different;
        second.slot = StoreSlot::Independent;
        second
            .check_preview()
            .map_err(ctx("second exact preview"))?;
        second.publish().map_err(ctx("publish second fixture"))?;
        second.publish().map_err(ctx("retry second fixture"))?;
        assert_eq!(
            std::fs::read(&legacy_path).map_err(ctx("legacy selector after fleet"))?,
            legacy,
        );
        let profile = load_profile(&second.remote).map_err(ctx("load fleet"))?;
        let owner = &first.record.instance.scope;
        assert_eq!(profile.entries().count(), 2);
        assert!(profile.select(owner, None).is_err());
        let (selected, slot) = profile
            .select(owner, Some(&second.record.instance.instance_id))
            .map_err(ctx("select second fixture"))?;
        assert!(selected == &second.record.instance && slot == StoreSlot::Independent);
        let mut other_owner = owner.clone();
        other_owner.user_id = "another-user".into();
        assert!(
            profile
                .select(&other_owner, Some(&selected.instance_id))
                .is_err()
        );
        assert!(
            profile
                .slot_for_provisioning(&AssistantInstanceKey {
                    scope: other_owner,
                    instance_id: selected.instance_id.clone(),
                })
                .is_err()
        );
        let relative = slot
            .relative_root(selected)
            .map_err(ctx("second instance path"))?;
        let per_instance = root.path().join(STORE).join(relative);
        assert!(per_instance.join("grants").is_dir());
        assert!(per_instance.join("transcripts").is_dir());
        assert!(root.path().join(STORE).join("transcripts").is_dir());
        Ok(())
    }
}

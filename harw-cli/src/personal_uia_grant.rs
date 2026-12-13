//! Local, explicitly confirmed Personal UIA device grants.

use std::{
    fs::File,
    io,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_protocol::uia::{
    AssistantCapability, AssistantInstanceId, AssistantInstanceRef, AssistantScope, CoordinatorRef,
};
use harw_session_host::membership::{UserMembershipResolver as _, VerifiedUserMembership};
use harw_session_host::uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord};
use harw_session_host::uia_grants::{
    AssistantMembershipGate, PersonalUiaGrantState, PersonalUiaGrantStore,
};
use harw_session_host::{AssistantGrantAuthority as _, HostError};
use harw_types::{ContentDigest, DeviceId};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use crate::{
    admin::membership::Registry,
    cli::GlobalArgs,
    output::Printer,
    personal_uia_provision::{
        INVALID_CONFIRMATION, STORAGE_ERROR, STORE, local_coordinator, lock_current_remote,
        open_private,
    },
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::{StoreSlot, load_profile},
};

const MAX_GRANT_TTL: SignedDuration = SignedDuration::from_secs(24 * 60 * 60);
const DISCOVER: &[AssistantCapability] = &[AssistantCapability::Discover];
const READ_CONVERSATION: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
];
const SEND_MESSAGES: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
];

#[derive(Clone, Copy)]
enum Action {
    Grant {
        expires_at: Timestamp,
        capabilities: &'static [AssistantCapability],
    },
    Revoke,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Grant { .. } => "grant",
            Self::Revoke => "revoke",
        }
    }

    fn expiry(self) -> Option<Timestamp> {
        match self {
            Self::Grant { expires_at, .. } => Some(expires_at),
            Self::Revoke => None,
        }
    }

    fn capabilities(self) -> &'static [AssistantCapability] {
        match self {
            Self::Grant { capabilities, .. } => capabilities,
            Self::Revoke => &[],
        }
    }
}

/// Preview or confirm an explicit device grant ending within 24 hours.
pub(crate) fn grant(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    expires_at: &str,
    read_conversation: bool,
    send_messages: bool,
    observe_activity: bool,
    confirm: Option<&str>,
) -> Result<(), String> {
    let expires_at = expires_at
        .parse::<Timestamp>()
        .map_err(|_| "Gib einen absoluten RFC-3339-Ablaufzeitpunkt mit Zeitzone an.")?;
    let capabilities = match (read_conversation, send_messages, observe_activity) {
        (true, true, false) => SEND_MESSAGES,
        (true, false, false) => READ_CONVERSATION,
        (false, false, false) => DISCOVER,
        (true, true, true) => &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
            AssistantCapability::ObserveActivity,
        ],
        (true, false, true) => &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::ObserveActivity,
        ],
        (false, false, true) => &[
            AssistantCapability::Discover,
            AssistantCapability::ObserveActivity,
        ],
        (false, true, _) => {
            return Err("Für Senden muss auch der Gesprächsverlauf freigegeben sein.".into());
        }
    };
    run(
        global,
        device,
        instance,
        Action::Grant {
            expires_at,
            capabilities,
        },
        confirm,
    )
}

/// Preview or confirm a revocation against the current exact device binding.
pub(crate) fn revoke(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    confirm: Option<&str>,
) -> Result<(), String> {
    run(global, device, instance, Action::Revoke, confirm)
}

/// Export the current durable reference for one already granted device. The
/// device must still authenticate the coordinator and prove its grant online.
pub(crate) fn export_reference(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    let state = target
        .store
        .administrative_state(&device)
        .map_err(|_| STORAGE_ERROR)?
        .filter(|state| {
            !state.revoked
                && Timestamp::now() < state.expires_at
                && state.node == target.member.node
                && state.key_fingerprint == target.member.key_fingerprint
                && state.membership_revision == target.member.issued_revision
                && state.capabilities.contains(&AssistantCapability::Discover)
        })
        .ok_or("Für dieses Gerät ist keine aktuelle UIA-Ansicht freigegeben.")?;
    let records = harw_session_host::record::RecordStore::new(&target.remote_dir.join("host"));
    let epoch = records
        .durable_epoch()
        .map_err(|_| "Die dauerhafte Coordinator-Epoche ist nicht verfügbar.")?;
    target.verify_layout().map_err(|_| STORAGE_ERROR)?;
    if !target
        .registry
        .binding_is_current(&target.member)
        .map_err(|_| STORAGE_ERROR)?
    {
        return Err("Die Mitgliedschaft hat sich während des Exports geändert.".into());
    }
    if target
        .store
        .administrative_state(&device)
        .map_err(|_| STORAGE_ERROR)?
        .as_ref()
        != Some(&state)
    {
        return Err("Die Gerätefreigabe hat sich während des Exports geändert.".into());
    }
    let reference = AssistantInstanceRef {
        key: target.record.instance,
        coordinator: CoordinatorRef {
            node: target.record.coordinator_node,
            key_fingerprint: target.record.coordinator_key,
            epoch,
        },
    };
    reference.validate().map_err(|_| STORAGE_ERROR)?;
    let json = serde_json::to_value(&reference).map_err(|_| STORAGE_ERROR)?;
    let text = serde_json::to_string_pretty(&json).map_err(|_| STORAGE_ERROR)?;
    Printer::new(global.output()).value(&text, json)
}

fn run(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    action: Action,
    confirm: Option<&str>,
) -> Result<(), String> {
    if confirm.is_some_and(|token| {
        token.len() != 64
            || !token
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(INVALID_CONFIRMATION.into());
    }
    if let Some(expires_at) = action.expiry() {
        check_expiry(Timestamp::now(), expires_at).map_err(|error| error.to_string())?;
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    let current = target
        .store
        .administrative_state(&device)
        .map_err(|error| error.to_string())?;
    let expected = current.as_ref().map(|state| state.revision);
    if matches!(action, Action::Revoke) && expected.is_none() {
        return Err("Für dieses Gerät gibt es keine Personal-UIA-Freigabe.".into());
    }
    let token = target.confirmation(action, current.as_ref())?;
    let applied = match confirm {
        Some(confirmed) if confirmed == token.as_str() => Some(
            target
                .apply(action, expected)
                .map_err(|error| error.to_string())?,
        ),
        Some(_) => return Err(INVALID_CONFIRMATION.into()),
        None => None,
    };
    let report = Report {
        version: 1,
        state: if applied.is_some() {
            "applied"
        } else {
            "preview"
        },
        action: action.label(),
        profile: &target.profile_name,
        node: target.record.coordinator_node.as_str(),
        instance_id: target.record.instance.instance_id.as_str(),
        device: target.member.device.as_str(),
        membership_revision: target.member.issued_revision,
        expected_grant_revision: expected,
        previous_grant_revoked: current.as_ref().map(|state| state.revoked),
        grant_revision: applied,
        expires_at: action.expiry(),
        capabilities: action.capabilities(),
        confirmation: confirm.is_none().then_some(token.as_str()),
    };
    let json = serde_json::to_value(&report)
        .map_err(|_| "Die Gerätefreigabe konnte nicht ausgegeben werden.")?;
    Printer::new(global.output()).value(&report.text(), json)
}

pub(crate) struct Target {
    profile_name: String,
    remote_dir: PathBuf,
    remote: File,
    state: File,
    instance_state: File,
    instance_dir: PathBuf,
    slot: StoreSlot,
    explicit_instance: bool,
    grants: File,
    record: PersonalUiaRecord,
    registry: Arc<Registry>,
    member: VerifiedUserMembership,
    store: PersonalUiaGrantStore,
}

impl Target {
    pub(crate) async fn open(
        home: &Path,
        device: &DeviceId,
        requested: Option<&str>,
    ) -> Result<Self, String> {
        let profile_name = harw_home::active_profile_name(home);
        let profile = harw_home::profile_dir(home, &profile_name)
            .map_err(|_| "Aktives Profil nicht verfügbar.")?;
        let remote_dir = profile.join(STATE_DIR_NAME).join("remote");
        let remote = open_private(&remote_dir).map_err(|_| STORAGE_ERROR)?;
        let registry = Arc::new(Registry::open(remote_dir.clone())?);
        let member = registry.owner_provisioning_membership(device)?;
        let host_config = harw_config::discover_config(&[home.to_path_buf(), profile])
            .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
        let (node, fingerprint) = local_coordinator(&host_config).await?;
        let owner = AssistantScope {
            issuer: node.clone(),
            issuer_key_fingerprint: fingerprint,
            tenant: member.tenant.clone(),
            user_id: member.user_id.clone(),
        };
        let instance = requested
            .map(AssistantInstanceId::parse)
            .transpose()
            .map_err(|_| "Ungültige Personal-UIA-Instanz-ID.")?;
        let index = load_profile(&remote).map_err(|_| STORAGE_ERROR)?;
        let (key, slot) = index
            .select(&owner, instance.as_ref())
            .map_err(|error| match error {
                HostError::NotFound => {
                    "Keine passende Personal UIA für die exakte Mitgliedschaft.".to_owned()
                }
                other => other.to_string(),
            })?;
        let state = open_child(&remote, STORE).map_err(|_| STORAGE_ERROR)?;
        let instance_state = slot.open_root(&state, key).map_err(|_| STORAGE_ERROR)?;
        let instance_dir = remote_dir
            .join(STORE)
            .join(slot.relative_root(key).map_err(|_| STORAGE_ERROR)?);
        let catalog = PersonalUiaCatalog::from_directory(
            open_child(&state, "catalog").map_err(|_| STORAGE_ERROR)?,
        )
        .map_err(|_| STORAGE_ERROR)?;
        let record = catalog
            .read(key)
            .map_err(|_| STORAGE_ERROR)?
            .ok_or("Personal-UIA-Katalogeintrag fehlt.")?;
        if record.coordinator_node != node || record.coordinator_key != fingerprint {
            return Err(
                "Der lokale Coordinator stimmt mit dem Personal-UIA-Katalog nicht überein.".into(),
            );
        }
        let grants = open_child(&instance_state, "grants").map_err(|_| STORAGE_ERROR)?;
        let store = PersonalUiaGrantStore::from_maintenance_directory(
            grants.try_clone().map_err(|_| STORAGE_ERROR)?,
            key.clone(),
            node,
            fingerprint,
            registry.clone(),
        )
        .map_err(|_| STORAGE_ERROR)?;
        let target = Self {
            profile_name,
            remote_dir,
            remote,
            state,
            instance_state,
            instance_dir,
            slot,
            explicit_instance: instance.is_some(),
            grants,
            record,
            registry,
            member,
            store,
        };
        target.verify_layout().map_err(|error| error.to_string())?;
        Ok(target)
    }

    pub(crate) fn profile_name(&self) -> &str {
        &self.profile_name
    }

    pub(crate) fn remote_dir(&self) -> &Path {
        &self.remote_dir
    }

    pub(crate) fn instance_dir(&self) -> PathBuf {
        self.instance_dir.clone()
    }

    pub(crate) fn member(&self) -> &VerifiedUserMembership {
        &self.member
    }

    pub(crate) fn record(&self) -> &PersonalUiaRecord {
        &self.record
    }

    pub(crate) fn directory_identity(&self) -> io::Result<(u64, u64)> {
        directory_identity(&self.remote)
    }

    /// Execute against the exact published owner, definition and config revision
    /// while the roster and its device/pin policy are held stable.
    pub(crate) fn with_current_catalog<T>(
        &self,
        operation: impl FnOnce(&PersonalUiaCatalog, &PersonalUiaRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let _policy =
            lock_current_remote(&self.remote_dir, &self.remote).map_err(HostError::Storage)?;
        let catalog = self.verify_layout()?;
        let mut operation = Some(operation);
        let mut result = None;
        self.registry.with_current_member(&self.member, &mut || {
            let current = catalog
                .read(&self.record.instance)?
                .ok_or(HostError::Revoked)?;
            if current != self.record {
                return Err(HostError::Busy(INVALID_CONFIRMATION.into()));
            }
            let operation = operation.take().ok_or(HostError::Revoked)?;
            result = Some(operation(&catalog, &current)?);
            Ok(())
        })?;
        result.ok_or(HostError::Revoked)
    }

    pub(crate) fn with_current_work_directory<T>(
        &self,
        operation: impl FnOnce(&File, &PersonalUiaRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_current_catalog(|catalog, record| {
            catalog.with_exact_records(&[record], || operation(&self.instance_state, record))
        })
    }

    pub(crate) fn with_current_team_pair<T>(
        &self,
        recipient: &Self,
        operation: impl FnOnce(
            &PersonalUiaCatalog,
            &PersonalUiaRecord,
            &PersonalUiaRecord,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if self.remote_dir != recipient.remote_dir
            || self.directory_identity()? != recipient.directory_identity()?
            || self.member != recipient.member
            || self.record.instance.scope != recipient.record.instance.scope
            || self.record.instance == recipient.record.instance
        {
            return Err(HostError::Revoked);
        }
        self.with_current_catalog(|catalog, origin| {
            recipient.verify_layout()?;
            let target = &recipient.record;
            operation(catalog, origin, target)
        })
    }

    /// Sample the exact device's current send grant while the caller holds
    /// the enrollment and membership policy from an ordered Target callback.
    pub(crate) fn current_send_grant(&self) -> Result<PersonalUiaGrantState, HostError> {
        self.store
            .administrative_state(&self.member.device)?
            .filter(|grant| {
                !grant.revoked
                    && Timestamp::now() < grant.expires_at
                    && grant.node == self.member.node
                    && grant.key_fingerprint == self.member.key_fingerprint
                    && grant.membership_revision == self.member.issued_revision
                    && grant
                        .capabilities
                        .contains(&AssistantCapability::ReadConversation)
                    && grant
                        .capabilities
                        .contains(&AssistantCapability::SendMessage)
            })
            .ok_or(HostError::Revoked)
    }

    fn store_at_epoch(
        &self,
        epoch: NonZeroU64,
    ) -> Result<(AssistantInstanceRef, PersonalUiaGrantStore), HostError> {
        let instance = AssistantInstanceRef {
            key: self.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: self.record.coordinator_node.clone(),
                key_fingerprint: self.record.coordinator_key,
                epoch,
            },
        };
        let store = PersonalUiaGrantStore::from_directory(
            self.grants.try_clone()?,
            instance.clone(),
            self.registry.clone(),
        )?;
        Ok((instance, store))
    }

    /// Hold the exact read/send grant while admitting one short local work effect.
    /// The caller retains independent owner, epoch and catalog authority.
    pub(crate) fn with_current_work_grant<T>(
        &self,
        epoch: NonZeroU64,
        revision: NonZeroU64,
        expires_at: Timestamp,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let (instance, store) = self.store_at_epoch(epoch)?;
        let mut effect = Some(effect);
        let mut output = None;
        store.with_current_delivery(
            &instance,
            &self.member,
            revision,
            expires_at,
            AssistantCapability::SendMessage,
            &mut || {
                output = Some(effect.take().ok_or(HostError::Revoked)?()?);
                Ok(())
            },
        )?;
        output.ok_or(HostError::Revoked)
    }

    #[cfg(test)]
    pub(crate) fn apply_fixture_grant(
        &self,
        expires_at: Timestamp,
        capabilities: &'static [AssistantCapability],
    ) -> Result<NonZeroU64, HostError> {
        self.apply(
            Action::Grant {
                expires_at,
                capabilities,
            },
            None,
        )
    }

    fn confirmation(
        &self,
        action: Action,
        current: Option<&PersonalUiaGrantState>,
    ) -> Result<String, String> {
        let remote = directory_identity(&self.remote).map_err(|_| STORAGE_ERROR)?;
        let grants = directory_identity(&self.grants).map_err(|_| STORAGE_ERROR)?;
        let exact = serde_json::to_vec(&(
            "harw.personal-uia.presentation-grant/v1",
            &self.profile_name,
            remote,
            grants,
            action.label(),
            action.expiry(),
            action.capabilities(),
            &self.member.device,
            &self.member.node,
            self.member.key_fingerprint,
            self.member.issued_revision,
            &self.record.instance,
            &self.record.coordinator_node,
            self.record.coordinator_key,
            &self.record.canonical_session,
            current,
        ))
        .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
        Ok(ContentDigest::of(&exact).to_string())
    }

    fn verify_layout(&self) -> Result<PersonalUiaCatalog, HostError> {
        let key = &self.record.instance;
        let configured = load_profile(&self.remote)?;
        let requested = self.explicit_instance.then_some(&key.instance_id);
        let (current_key, current_slot) = configured.select(&key.scope, requested)?;
        if current_key != key || current_slot != self.slot {
            return Err(HostError::Revoked);
        }
        let current_state = open_child(&self.remote, STORE)?;
        let current_instance_state = self.slot.open_root(&current_state, key)?;
        let current_grants = open_child(&current_instance_state, "grants")?;
        if directory_identity(&current_state)? != directory_identity(&self.state)?
            || directory_identity(&current_instance_state)?
                != directory_identity(&self.instance_state)?
            || directory_identity(&current_grants)? != directory_identity(&self.grants)?
        {
            return Err(HostError::Revoked);
        }
        let catalog = PersonalUiaCatalog::from_directory(open_child(&current_state, "catalog")?)?;
        let current = catalog
            .read(&self.record.instance)?
            .ok_or(HostError::Revoked)?;
        if current.coordinator_node != self.record.coordinator_node
            || current.coordinator_key != self.record.coordinator_key
            || current.canonical_session != self.record.canonical_session
        {
            return Err(HostError::Revoked);
        }
        Ok(catalog)
    }

    fn apply(&self, action: Action, expected: Option<NonZeroU64>) -> Result<NonZeroU64, HostError> {
        let _policy =
            lock_current_remote(&self.remote_dir, &self.remote).map_err(HostError::Storage)?;
        let catalog = self.verify_layout()?;
        match action {
            Action::Grant {
                expires_at,
                capabilities,
            } => {
                check_expiry(Timestamp::now(), expires_at)?;
                if capabilities == DISCOVER {
                    return self
                        .store
                        .grant(&self.member, expected, expires_at, capabilities);
                }
                crate::personal_uia_cycle::require_local_writer(self)?;
                let records =
                    harw_session_host::record::RecordStore::new(&self.remote_dir.join("host"));
                let epoch = records.durable_epoch()?;
                let (_, store) = self.store_at_epoch(epoch)?;
                records
                    .with_stable_epoch(epoch.get(), || {
                        catalog.with_exact_records(&[&self.record], || {
                            store.try_publish_coordinator_grant(
                                &self.member,
                                expected,
                                expires_at,
                                capabilities,
                            )
                        })
                    })
                    .ok_or(HostError::Revoked)?
            }
            Action::Revoke => {
                let expected = expected.ok_or(HostError::NotFound)?;
                let mut revision = None;
                self.registry.with_current_member(&self.member, &mut || {
                    revision = Some(self.store.revoke(&self.member.device, expected)?);
                    Ok(())
                })?;
                revision.ok_or(HostError::Revoked)
            }
        }
    }
}

fn check_expiry(now: Timestamp, expires_at: Timestamp) -> Result<(), HostError> {
    if expires_at <= now || expires_at.duration_since(now) > MAX_GRANT_TTL {
        return Err(HostError::Denied(
            "Die Freigabe muss in der Zukunft und spätestens in 24 Stunden ablaufen.".into(),
        ));
    }
    Ok(())
}

fn open_child(parent: &File, name: &str) -> io::Result<File> {
    let child = open_dir_at(parent.as_fd(), Path::new(name))?;
    ensure_owned_directory(&child)?;
    if child.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            STORAGE_ERROR,
        ));
    }
    Ok(child)
}

fn directory_identity(directory: &File) -> io::Result<(u64, u64)> {
    let metadata = directory.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[derive(Serialize)]
struct Report<'a> {
    version: u8,
    state: &'static str,
    action: &'static str,
    profile: &'a str,
    node: &'a str,
    instance_id: &'a str,
    device: &'a str,
    membership_revision: u64,
    expected_grant_revision: Option<NonZeroU64>,
    previous_grant_revoked: Option<bool>,
    grant_revision: Option<NonZeroU64>,
    expires_at: Option<Timestamp>,
    capabilities: &'a [AssistantCapability],
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<&'a str>,
}

impl Report<'_> {
    fn text(&self) -> String {
        let action = if self.action == "grant" {
            let mut labels = vec!["Ansicht"];
            if self.capabilities.contains(&AssistantCapability::ReadConversation) {
                labels.push("Gesprächsverlauf");
            }
            if self.capabilities.contains(&AssistantCapability::SendMessage) {
                labels.push("Nachrichtenversand");
            }
            if self.capabilities.contains(&AssistantCapability::ObserveActivity) {
                labels.push("Lesen des Auftragsstatus");
            }
            format!("{} freigeben", labels.join(", "))
        } else {
            "Freigabe widerrufen".to_owned()
        };
        let confirm = self.confirmation.map_or_else(
            || "Bestätigte Änderung gespeichert.".to_owned(),
            |token| format!("Bestätigung für --confirm: {token}"),
        );
        let expiry = self
            .expires_at
            .map_or_else(String::new, |time| format!("\nAblauf: {time}"));
        let revision = self
            .grant_revision
            .or(self.expected_grant_revision)
            .map_or_else(|| "keine".to_owned(), |revision| revision.to_string());
        format!(
            "Personal UIA · {action}\nProfil: {}\nCoordinator: {}\nInstanz: {}\nGerät: {} (Mitgliedschaftsrevision {})\nFreigaberevision: {revision}{expiry}\n{confirm}",
            self.profile.escape_default(),
            self.node.escape_default(),
            self.instance_id.escape_default(),
            self.device.escape_default(),
            self.membership_revision,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn text_preview_lists_activity_for_read_only_and_combined_grants() {
        use AssistantCapability::{Discover, ObserveActivity, ReadConversation, SendMessage};

        let preview = |capabilities: &[AssistantCapability]| Report {
            version: 1,
            state: "preview",
            action: "grant",
            profile: "profile",
            node: "coordinator",
            instance_id: "assistant",
            device: "phone",
            membership_revision: 1,
            expected_grant_revision: None,
            previous_grant_revoked: None,
            grant_revision: None,
            expires_at: None,
            capabilities,
            confirmation: Some("review-token"),
        }.text();

        let activity_only = preview(&[Discover, ObserveActivity]);
        assert!(activity_only.contains("Lesen des Auftragsstatus"));
        assert!(!activity_only.contains("Gesprächsverlauf"));
        assert!(!activity_only.contains("Nachrichtenversand"));
        assert!(preview(&[Discover, ReadConversation, ObserveActivity])
            .contains("Lesen des Auftragsstatus"));
        assert!(preview(&[Discover, ReadConversation, SendMessage, ObserveActivity])
            .contains("Lesen des Auftragsstatus"));
        assert!(!preview(SEND_MESSAGES).contains("Auftragsstatus"));
    }

    #[test]
    fn presentation_grant_expiry_is_explicit_and_bounded() -> TestResult {
        let now = "2026-12-13T10:00:00Z"
            .parse::<Timestamp>()
            .map_err(ctx("fixture timestamp"))?;
        let limit = now
            .checked_add(MAX_GRANT_TTL)
            .map_err(ctx("fixture expiry"))?;
        let past_limit = limit
            .checked_add(SignedDuration::from_nanos(1))
            .map_err(ctx("outside expiry limit"))?;
        assert!(check_expiry(now, now).is_err());
        assert!(check_expiry(now, limit).is_ok());
        assert!(check_expiry(now, past_limit).is_err());
        assert!(check_expiry(now, Timestamp::UNIX_EPOCH).is_err());
        assert_eq!(DISCOVER, &[AssistantCapability::Discover]);
        assert_eq!(
            READ_CONVERSATION,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
            ]
        );
        Ok(())
    }
}

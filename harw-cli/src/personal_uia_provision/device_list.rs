//! Local Owner inventory. This view cannot grant access or attest to a live mount.

mod detail;

use std::{fs::File, os::fd::AsFd as _, path::Path, sync::Arc};

use harw_fsutil::open_dir_at;
use harw_protocol::uia::{AssistantCapability, AssistantInstanceId, AssistantScope};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::{AssistantMembershipGate, PersonalUiaGrantState, PersonalUiaGrantStore},
};
use harw_types::DeviceId;
use jiff::Timestamp;
use serde::Serialize;

use super::{
    STORAGE_ERROR, STORE, installed_definition, local_coordinator, lock_current_remote,
    open_private, require_private_directory,
};
use crate::{
    admin::membership::Registry, cli::GlobalArgs, output::Printer, session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::load_profile,
};

#[derive(Serialize)]
pub(crate) struct DeviceSetup {
    version: u8,
    scope: &'static str,
    device: String,
    runtime_verified: bool,
    profile_has_capacity: bool,
    definitions: Vec<Definition>,
    instances: Vec<Instance>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_catalog_instances: Vec<String>,
}

#[derive(Serialize)]
struct Definition {
    definition_id: String,
    display_name: String,
    selected_for_profile: bool,
    provisioned: Option<bool>,
}

#[derive(Serialize)]
struct Instance {
    instance_id: String,
    definition_id: String,
    lifecycle: &'static str,
    definition_current: bool,
    model_configured: bool,
    device_grant: Grant,
    // Preserve the minimal inventory. Only an exact instance query emits these fields.
    #[serde(skip)]
    details: detail::Details,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Grant {
    Missing,
    Revoked,
    Expired,
    Stale,
    OwnerRequired,
    Selection,
    History,
    Messages,
}

impl Grant {
    fn label(&self) -> &'static str {
        match self {
            Grant::Missing => "Auswahl nicht freigegeben",
            Grant::Revoked => "Freigabe widerrufen",
            Grant::Expired => "Freigabe abgelaufen",
            Grant::Stale => "Gerätebindung geändert",
            Grant::OwnerRequired => "Freigabe ruht (kein aktives Owner-Gerät)",
            Grant::Selection => "Freigabe für Auswahl",
            Grant::History => "Freigabe für Auswahl und Verlauf",
            Grant::Messages => "Freigabe für Auswahl, Verlauf und Nachrichten",
        }
    }

    fn inspect(
        state: Option<&PersonalUiaGrantState>,
        member: &VerifiedUserMembership,
        now: Timestamp,
        lifetime_allowed: bool,
    ) -> Self {
        let Some(row) = state else {
            return Self::Missing;
        };
        if row.node != member.node
            || row.key_fingerprint != member.key_fingerprint
            || row.membership_revision != member.issued_revision
        {
            return Self::Stale;
        }
        let has = |cap| row.capabilities.contains(&cap);
        if row.revoked {
            Self::Revoked
        } else if row.expires_at <= now {
            Self::Expired
        } else if !lifetime_allowed {
            // The entry stays stored and is usable again once the device is
            // an Owner device.
            Self::OwnerRequired
        } else if !has(AssistantCapability::Discover) {
            Self::Missing
        } else if !has(AssistantCapability::ReadConversation) {
            Self::Selection
        } else if !has(AssistantCapability::SendMessage) {
            Self::History
        } else {
            Self::Messages
        }
    }
}

pub(crate) fn run(global: &GlobalArgs, device: &str, instance: Option<&str>) -> Result<(), String> {
    let requested = instance
        .map(AssistantInstanceId::parse)
        .transpose()
        .map_err(|_| "Ungültige Personal-UIA-Instanz-ID.")?;
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let report = runtime.block_on(inspect(&home, &device))?;
    let (text, value) = match requested {
        Some(id) => {
            let view = report.instance(&id)?;
            (view.text(), serde_json::to_value(&view))
        }
        None => (report.text(), serde_json::to_value(&report)),
    };
    let value = value.map_err(|_| "Geräteeinrichtung konnte nicht ausgegeben werden.")?;
    Printer::new(global.output()).value(&text, value)
}

pub(crate) async fn inspect(home: &Path, device: &DeviceId) -> Result<DeviceSetup, String> {
    let name = harw_home::active_profile_name(home);
    let profile =
        harw_home::profile_dir(home, &name).map_err(|_| "Aktives Profil nicht verfügbar.")?;
    let path = profile.join(STATE_DIR_NAME).join("remote");
    let remote = open_private(&path).map_err(|_| STORAGE_ERROR)?;
    let registry = Arc::new(Registry::open(path.clone())?);
    let member = registry.owner_provisioning_membership(device)?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile])
        .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
    let (issuer, issuer_key_fingerprint) = local_coordinator(&config)
        .await
        .map_err(|_| "Client-Onion-Listener und lokalen AuthHub-Schlüssel prüfen.")?;
    let owner = AssistantScope {
        issuer,
        issuer_key_fingerprint,
        tenant: member.tenant.clone(),
        user_id: member.user_id.clone(),
    };
    owner
        .validate()
        .map_err(|_| "Ungültige lokale UIA-Mitgliedschaft.")?;
    let installed = ConfigAgents::from_config(&config)
        .map_err(|_| "Installierte UIA-Definitionen konnten nicht aufgelöst werden.")?;
    let mut definitions: Vec<_> = installed
        .executable_agents
        .keys()
        .filter_map(|id| installed_definition(&installed, id).ok())
        .collect();
    definitions.sort_unstable_by(|a, b| a.0.id.cmp(&b.0.id));

    let _policy = lock_current_remote(&path, &remote)?;
    let mut snapshot = None;
    registry
        .with_current_member(&member, &mut || {
            // Maintenance reads never create grant locks. Reopen all slots
            // and compare complete records before projecting a single row.
            let first = read_slots(&remote, &registry, &owner, device)?;
            if first != read_slots(&remote, &registry, &owner, device)? {
                return Err(HostError::Revoked);
            }
            let delegate_owner =
                first.slots.iter().any(|(_, grant)| {
                    grant.as_ref().is_some_and(|row| {
                        row.capabilities
                            .contains(&AssistantCapability::DelegateTasks)
                            || row.capabilities.contains(&AssistantCapability::Configure)
                            || row
                                .capabilities
                                .contains(&AssistantCapability::ManageLifecycle)
                            || row
                                .capabilities
                                .contains(&AssistantCapability::ManageDevices)
                    })
                }) && crate::personal_uia_grant::require_delegate_owner(&path, &member).is_ok();
            // A grant until revocation gives no access without the Owner tier.
            let lifetimes: Vec<bool> = first
                .slots
                .iter()
                .map(|(record, grant)| {
                    grant.as_ref().is_none_or(|row| {
                        crate::device_access::permanent_access_current(
                            &path,
                            &member,
                            &record.instance,
                            row.revision,
                            row.expires_at,
                        )
                        .is_ok()
                    })
                })
                .collect();
            snapshot = Some((first, delegate_owner, lifetimes));
            Ok(())
        })
        .map_err(
            |_| "Einrichtung nicht eindeutig. Profil, Mitgliedschaft und Gateway-Schlüssel prüfen.",
        )?;
    let (inventory, delegate_owner, lifetimes) = snapshot.ok_or(STORAGE_ERROR)?;
    let Inventory {
        profile_has_capacity,
        slots,
        missing_catalog_instances,
    } = inventory;
    if harw_home::active_profile_name(home) != name {
        return Err("Aktives Profil hat sich geändert. Erneut prüfen.".into());
    }
    let now = Timestamp::now();
    let instances: Vec<_> = slots
        .into_iter()
        .zip(lifetimes)
        .map(|((record, grant), lifetime_allowed)| {
            let device_grant = Grant::inspect(grant.as_ref(), &member, now, lifetime_allowed);
            let details =
                detail::Details::new(&record, grant.as_ref(), &device_grant, delegate_owner);
            Instance {
                instance_id: record.instance.instance_id.as_str().to_owned(),
                lifecycle: record.lifecycle.state.label(),
                definition_current: definitions.iter().any(|(definition, _)| {
                    definition.id == record.definition.id
                        && definition.digest == record.definition.digest
                }),
                definition_id: record.definition.id,
                model_configured: record.model_route.is_some(),
                device_grant,
                details,
            }
        })
        .collect();
    let selected = config.harness.active_uia_definition.as_deref();
    let definitions = definitions
        .into_iter()
        .map(|(definition, display_name)| Definition {
            selected_for_profile: selected == Some(definition.id.as_str()),
            provisioned: if instances
                .iter()
                .any(|row| row.definition_id == definition.id)
            {
                Some(true)
            } else {
                missing_catalog_instances.is_empty().then_some(false)
            },
            definition_id: definition.id,
            display_name,
        })
        .collect();
    Ok(DeviceSetup {
        version: 1,
        scope: "local_personal_uia_setup",
        device: device.as_str().to_owned(),
        runtime_verified: false,
        profile_has_capacity,
        definitions,
        instances,
        missing_catalog_instances,
    })
}

#[derive(PartialEq)]
struct Inventory {
    profile_has_capacity: bool,
    slots: Vec<(PersonalUiaRecord, Option<PersonalUiaGrantState>)>,
    missing_catalog_instances: Vec<String>,
}

fn read_slots(
    remote: &File,
    registry: &Arc<Registry>,
    owner: &AssistantScope,
    device: &DeviceId,
) -> Result<Inventory, HostError> {
    let profile = load_profile(remote)?;
    let mut inventory = Inventory {
        profile_has_capacity: profile.has_capacity(),
        slots: Vec::new(),
        missing_catalog_instances: Vec::new(),
    };
    if profile.entries().next().is_none() {
        return Ok(inventory);
    }
    if profile.entries().any(|(key, _)| &key.scope != owner) {
        return Err(HostError::Revoked);
    }
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    require_private_directory(&state)?;
    let catalog =
        PersonalUiaCatalog::from_directory(open_dir_at(state.as_fd(), Path::new("catalog"))?)?;
    for (key, slot) in profile.entries() {
        // Only a genuinely absent row is diagnostic. The owner-scoped roster
        // still reserves the slot. Never infer a grant or a definition from it.
        let Some(record) = catalog.read(key)? else {
            inventory
                .missing_catalog_instances
                .push(key.instance_id.as_str().to_owned());
            continue;
        };
        if record.coordinator_node != owner.issuer
            || record.coordinator_key != owner.issuer_key_fingerprint
        {
            return Err(HostError::Revoked);
        }
        let root = slot.open_root(&state, key)?;
        let store = PersonalUiaGrantStore::from_maintenance_directory(
            open_dir_at(root.as_fd(), Path::new("grants"))?,
            key.clone(),
            owner.issuer.clone(),
            owner.issuer_key_fingerprint,
            registry.clone(),
        )?
        .with_floor(open_dir_at(state.as_fd(), Path::new("catalog"))?)?;
        inventory
            .slots
            .push((record, store.administrative_state(device)?));
    }
    Ok(inventory)
}

impl DeviceSetup {
    pub(crate) fn text(&self) -> String {
        let mut lines = vec![
            format!(
                "Lokale Einrichtung für Gerät {} (Verbindung ungeprüft)",
                self.device.escape_default(),
            ),
            "Installierte UIA-Definitionen".to_owned(),
        ];
        for entry in &self.definitions {
            let id = entry.definition_id.escape_default();
            let active = if entry.selected_for_profile {
                " (lokaler Standard)"
            } else {
                ""
            };
            let state = match entry.provisioned {
                Some(true) => "Instanz vorhanden",
                Some(false) if self.profile_has_capacity => {
                    "Keine Instanz. Bei Bedarf provision-personal"
                }
                Some(false) => "Keine Instanz. Profil voll",
                None => "Zuordnung wegen unvollständigem Katalog ungeklärt",
            };
            lines.push(format!("{id}\t{}{active}\t{state}", entry.display_name));
        }
        if self.definitions.is_empty() {
            lines.push("Keine geeignete UIA-Definition installiert.".into());
        }
        lines.push("Persönliche Instanzen".into());
        if !self.missing_catalog_instances.is_empty() {
            lines.push("Katalog unvollständig. Vor Änderungen die Einrichtung prüfen.".into());
            for id in &self.missing_catalog_instances {
                lines.push(format!(
                    "{}\tKatalogeintrag fehlt. Freigabe ungeprüft.",
                    id.escape_default()
                ));
            }
        }
        if !self.instances.is_empty() {
            lines.push("Für Nachrichten sind Modellroute und Nachrichtenfreigabe nötig.".into());
        } else if self.missing_catalog_instances.is_empty() {
            lines.push("Keine Instanz eingerichtet.".into());
        }
        for row in &self.instances {
            let grant = row.device_grant.label();
            let model = if row.model_configured {
                "Modellroute hinterlegt"
            } else {
                "Modellroute fehlt (configure-personal-model)"
            };
            let check = if !row.definition_current {
                " (Definition fehlt oder wurde geändert)"
            } else if matches!(
                row.device_grant,
                Grant::Missing | Grant::Revoked | Grant::Expired | Grant::Stale
            ) {
                " (grant-personal prüfen)"
            } else {
                ""
            };
            lines.push(format!(
                "{}\t{}{check}\t{}\t{grant}\t{model}",
                row.instance_id.escape_default(),
                row.definition_id.escape_default(),
                row.lifecycle,
            ));
        }
        lines.join("\n")
    }
}

#[test]
fn device_grant_expires_and_cannot_follow_reenrollment() -> Result<(), Box<dyn std::error::Error>> {
    use std::num::NonZeroU64;

    use harw_types::{NodeId, TenantId};

    let member = VerifiedUserMembership {
        user_id: "fixture".into(),
        tenant: TenantId::try_from_str("fixture")?,
        device: DeviceId::try_from_str("phone")?,
        node: NodeId::try_from_str("phone-node")?,
        key_fingerprint: [1; 32],
        issued_revision: 1,
    };
    let now = Timestamp::now();
    let mut row = PersonalUiaGrantState {
        node: member.node.clone(),
        key_fingerprint: member.key_fingerprint,
        membership_revision: member.issued_revision,
        revision: NonZeroU64::MIN,
        expires_at: now.checked_add(jiff::SignedDuration::from_secs(60))?,
        capabilities: vec![AssistantCapability::Discover],
        revoked: false,
    };
    let inspect = |state: &PersonalUiaGrantState| Grant::inspect(Some(state), &member, now, true);
    assert!(matches!(inspect(&row), Grant::Selection));
    row.capabilities.push(AssistantCapability::ReadConversation);
    assert!(matches!(inspect(&row), Grant::History));
    row.capabilities.push(AssistantCapability::SendMessage);
    assert!(matches!(inspect(&row), Grant::Messages));
    row.capabilities.push(AssistantCapability::ObserveActivity);
    let details = |state: &PersonalUiaGrantState, at| {
        let status = Grant::inspect(Some(state), &member, at, true);
        serde_json::to_value(detail::GrantDetails::for_binding(
            Some(state),
            &status,
            true,
        ))
    };
    assert_eq!(
        details(&row, now)?["permissions"],
        serde_json::json!([
            "discover",
            "read_conversation",
            "send_message",
            "observe_activity"
        ])
    );
    let original = details(&row, now)?;
    row.capabilities.push(AssistantCapability::DelegateTasks);
    assert_eq!(
        details(&row, now)?["permissions"],
        serde_json::json!([
            "discover",
            "read_conversation",
            "send_message",
            "observe_activity",
            "delegate_tasks"
        ])
    );
    let ineligible = detail::GrantDetails::for_binding(Some(&row), &inspect(&row), false);
    assert_eq!(serde_json::to_value(ineligible)?, original);
    let mut incomplete = row.clone();
    incomplete
        .capabilities
        .retain(|cap| *cap != AssistantCapability::ObserveActivity);
    assert_eq!(
        details(&incomplete, now)?["permissions"],
        serde_json::json!(["discover", "read_conversation", "send_message"])
    );
    let mut retired = row.clone();
    retired.revoked = true;
    assert_eq!(
        details(&retired, now)?["permissions"],
        serde_json::json!([])
    );
    let mut independent = row.clone();
    independent.capabilities = vec![AssistantCapability::ObserveActivity];
    assert!(matches!(inspect(&independent), Grant::Missing));
    assert_eq!(
        details(&independent, now)?["permissions"],
        serde_json::json!(["observe_activity"])
    );
    independent.capabilities = vec![
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
    ];
    assert_eq!(
        details(&independent, now)?["permissions"],
        serde_json::json!(["read_conversation", "send_message"])
    );
    independent.revoked = true;
    assert_eq!(
        details(&independent, now)?["permissions"],
        serde_json::json!([])
    );
    independent.membership_revision += 1;
    assert!(details(&independent, now)?.is_null());
    assert_eq!(
        details(&row, row.expires_at)?,
        serde_json::json!({"revision": 1, "expires_at": row.expires_at, "permissions": []})
    );
    assert!(matches!(
        Grant::inspect(Some(&row), &member, row.expires_at, true),
        Grant::Expired
    ));
    let mut permanent = row.clone();
    permanent.expires_at = harw_session_host::uia_grants::UNTIL_REVOKED;
    permanent.capabilities.extend([
        AssistantCapability::Configure,
        AssistantCapability::ManageLifecycle,
        AssistantCapability::ReadPersonaRevision,
    ]);
    assert!(matches!(inspect(&permanent), Grant::Messages));
    let without = details(&permanent, now)?;
    permanent
        .capabilities
        .push(AssistantCapability::ManageDevices);
    let managed = details(&permanent, now)?;
    assert_eq!(
        managed["permissions"].as_array().and_then(|all| all.last()),
        Some(&serde_json::json!("manage_devices"))
    );
    let ineligible = detail::GrantDetails::for_binding(Some(&permanent), &Grant::Messages, false);
    assert!(
        !serde_json::to_string(&ineligible)?.contains("manage_devices")
            && !without.to_string().contains("manage_devices")
    );
    let dormant = |state: &PersonalUiaGrantState| Grant::inspect(Some(state), &member, now, false);
    let status = dormant(&permanent);
    assert!(matches!(status, Grant::OwnerRequired));
    assert_eq!(serde_json::to_value(&status)?, "owner_required");
    assert_eq!(
        serde_json::to_value(detail::GrantDetails::for_binding(
            Some(&permanent),
            &status,
            true,
        ))?,
        serde_json::json!({
            "revision": 1,
            "expires_at": null,
            "until_revoked": true,
            "permissions": [],
        })
    );
    permanent.revoked = true;
    assert!(matches!(dormant(&permanent), Grant::Revoked));
    permanent.revoked = false;
    permanent.membership_revision += 1;
    assert!(matches!(dormant(&permanent), Grant::Stale));
    row.membership_revision += 1;
    assert!(matches!(inspect(&row), Grant::Stale));
    assert!(details(&row, now)?.is_null());
    row.membership_revision = member.issued_revision;
    row.key_fingerprint = [2; 32];
    assert!(matches!(inspect(&row), Grant::Stale));
    assert!(details(&row, now)?.is_null());
    Ok(())
}

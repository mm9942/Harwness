//! The personal assistants of this gateway and the stored access of devices.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_protocol::{
    device_access::End,
    uia::{AssistantCapability, AssistantInstanceId, AssistantInstanceKey, is_safe_display_name},
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord, PersonalUiaState},
    uia_grants::{PersonalUiaGrantState, PersonalUiaGrantStore},
};
use harw_types::DeviceId;
use jiff::Timestamp;

use super::changed;
use crate::{
    admin::membership::Registry,
    personal_uia_grant::{
        ReviewedGrant, apply_reviewed, grant_inventory, open_child, reviewed_grant,
    },
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::{StoreSlot, load_profile},
};

const MAX_NAME_CHARS: usize = 40;

/// One active assistant of this gateway with every stored device grant and the
/// time of its last change.
pub(super) struct Mounted {
    pub(super) record: PersonalUiaRecord,
    pub(super) name: String,
    pub(super) grants: Vec<(DeviceId, PersonalUiaGrantState, Option<Timestamp>)>,
}

impl Mounted {
    pub(super) fn id(&self) -> &AssistantInstanceId {
        &self.record.instance.instance_id
    }

    pub(super) fn grant(
        &self,
        device: &DeviceId,
    ) -> Option<&(DeviceId, PersonalUiaGrantState, Option<Timestamp>)> {
        self.grants.iter().find(|(owner, ..)| owner == device)
    }
}

/// What one read of the profile proves about its assistants. An assistant in
/// neither list is paused or unreadable, which never proves that it is gone.
#[derive(Default)]
pub(super) struct Inventory {
    /// Every active assistant in profile order.
    pub(super) mounted: Vec<Mounted>,
    /// Retired here, or released to another gateway.
    pub(super) gone: Vec<AssistantInstanceKey>,
    /// At least one assistant is paused, hosted elsewhere or unreadable, so
    /// nothing here says that a device has no access to it.
    pub(super) unseen: bool,
}

/// A paused assistant can be resumed, so it is not gone. A missing host key is
/// no proof either, because an unreadable one looks the same.
pub(super) fn is_gone(state: &PersonalUiaState) -> bool {
    match state {
        PersonalUiaState::Released { .. } | PersonalUiaState::Retired => true,
        PersonalUiaState::Active | PersonalUiaState::Paused => false,
    }
}

/// Reads and writes the access to assistants.
pub(super) trait Assistants: Send + Sync {
    fn list(&self) -> Result<Inventory, HostError>;

    /// Write one approved access if nothing changed since the review. An error
    /// never proves that nothing was written. Only for blocking threads, and
    /// never while a policy, membership or list lock is held.
    fn apply(
        &self,
        device: &DeviceId,
        instance: &AssistantInstanceId,
        reviewed: &ReviewedGrant,
        permissions: &[AssistantCapability],
        end: End,
    ) -> Result<(), HostError>;
}

/// The stores of the active profile.
pub(super) struct Local {
    pub(super) home: PathBuf,
    pub(super) profile_dir: PathBuf,
    pub(super) remote_dir: PathBuf,
    pub(super) registry: Arc<Registry>,
}

impl Local {
    fn add(
        &self,
        inventory: &mut Inventory,
        state: &std::fs::File,
        catalog: &PersonalUiaCatalog,
        agents: Option<&ConfigAgents>,
        key: &AssistantInstanceKey,
        slot: StoreSlot,
    ) -> Result<(), HostError> {
        let record = catalog.read(key)?.ok_or(HostError::NotFound)?;
        if is_gone(&record.lifecycle.state) {
            inventory.gone.push(key.clone());
            return Ok(());
        }
        if !record.is_active() || !crate::personal_uia_lifecycle::hosted_here(&self.home, &record) {
            inventory.unseen = true;
            return Ok(());
        }
        let grants = open_child(&slot.open_root(state, key)?, "grants")?;
        let store = PersonalUiaGrantStore::from_maintenance_directory(
            grants.try_clone()?,
            key.clone(),
            record.coordinator_node.clone(),
            record.coordinator_key,
            self.registry.clone(),
        )?
        .with_floor(open_child(state, "catalog")?)?;
        let grants = grant_inventory(&grants, &store)?;
        let name = agents
            .and_then(|agents| agents.agent_irs.get(&record.definition.id))
            .and_then(|definition| definition.name.clone())
            .filter(|name| is_safe_display_name(name))
            // An instance ID contains only letters, digits, `-` and `_`.
            .unwrap_or_else(|| {
                key.instance_id
                    .as_str()
                    .chars()
                    .take(MAX_NAME_CHARS)
                    .collect()
            });
        inventory.mounted.push(Mounted {
            record,
            name,
            grants,
        });
        Ok(())
    }
}

fn configured_agents(home: &Path, profile_dir: &Path) -> Option<ConfigAgents> {
    let config =
        harw_config::discover_config(&[home.to_path_buf(), profile_dir.to_path_buf()]).ok()?;
    ConfigAgents::from_config(&config).ok()
}

impl Assistants for Local {
    fn list(&self) -> Result<Inventory, HostError> {
        let remote = open_private(&self.remote_dir)?;
        let index = load_profile(&remote)?;
        let mut entries = index.entries().peekable();
        if entries.peek().is_none() {
            return Ok(Inventory::default());
        }
        let state = open_child(&remote, STORE)?;
        let catalog = PersonalUiaCatalog::from_directory(open_child(&state, "catalog")?)?;
        let agents = configured_agents(&self.home, &self.profile_dir);
        let mut inventory = Inventory::default();
        for (key, slot) in entries {
            if self
                .add(&mut inventory, &state, &catalog, agents.as_ref(), key, slot)
                .is_err()
            {
                inventory.unseen = true;
                tracing::warn!("a personal assistant is unreadable for device access");
            }
        }
        Ok(inventory)
    }

    fn apply(
        &self,
        device: &DeviceId,
        instance: &AssistantInstanceId,
        reviewed: &ReviewedGrant,
        permissions: &[AssistantCapability],
        end: End,
    ) -> Result<(), HostError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| HostError::Busy("no runtime for the device access change".into()))?;
        runtime.block_on(async {
            let current = reviewed_grant(&self.home, device, instance)
                .await
                .map_err(HostError::Busy)?;
            if current != *reviewed {
                return Err(changed());
            }
            apply_reviewed(&self.home, reviewed, permissions, end)
                .await
                .map(drop)
        })
    }
}

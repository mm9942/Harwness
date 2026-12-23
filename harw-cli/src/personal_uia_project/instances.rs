//! The assistants this host keeps for its owner, with their principal and
//! verified directory. Nothing is cached: profile, catalog, lifecycle and
//! membership are read again on each call, so a removed assistant is gone.
//! Errors name no path, tenant, user or instance.

use std::{
    fs::File,
    io::ErrorKind,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_home::UiaPrincipal;
use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceKey};
use harw_session_host::{HostError, uia_catalog::PersonalUiaCatalog};
use harw_types::{DeviceId, PermissionTier, TenantId};

use super::assistant_principal;
use crate::{
    admin::membership::Registry,
    personal_uia_lifecycle::hosted_here,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::{
        personal_uia::{StoreSlot, load_profile},
        remote_state_dir_for_profile,
    },
};

/// One configured assistant and where its data is.
type Entry = (AssistantInstanceKey, StoreSlot);

/// Finds the assistants of the owner of `tenant` below one remote directory.
#[derive(Clone)]
pub(crate) struct HostedAssistants {
    home: PathBuf,
    profile: String,
    remote_dir: PathBuf,
    tenant: TenantId,
}

pub(crate) struct HostedAssistant {
    pub(crate) key: AssistantInstanceKey,
    pub(crate) principal: UiaPrincipal,
    /// Verified instance directory, the only base for its project parts.
    pub(crate) directory: PathBuf,
}

impl HostedAssistants {
    /// Reads only the name of the active profile.
    pub(crate) fn new(home: &Path, remote_dir: PathBuf, tenant: TenantId) -> Self {
        Self {
            home: home.to_path_buf(),
            profile: harw_home::active_profile_name(home),
            remote_dir,
            tenant,
        }
    }

    pub(super) fn home(&self) -> &Path {
        &self.home
    }

    pub(super) fn profile(&self) -> &str {
        &self.profile
    }

    /// The one active assistant `id` of the owner.
    ///
    /// # Errors
    /// `NotFound` if there is none, more than one, or no single owner. Other
    /// errors if the storage cannot be verified.
    pub(crate) fn find(&self, id: &AssistantInstanceId) -> Result<HostedAssistant, HostError> {
        let (remote, configured) = self.configured()?.ok_or(HostError::NotFound)?;
        let owner = self.owner_user()?;
        let mut entries = configured.iter().filter(|(key, _)| {
            key.instance_id == *id && key.scope.tenant == self.tenant && key.scope.user_id == owner
        });
        let (Some((key, slot)), None) = (entries.next(), entries.next()) else {
            return Err(HostError::NotFound);
        };
        let (state, catalog) = open_store(&remote)?;
        let record = catalog.read(key)?.ok_or(HostError::NotFound)?;
        if !hosted_here(&self.home, &record) || !matches!(catalog.restore_pending(key), Ok(false)) {
            return Err(HostError::NotFound);
        }
        self.assistant(&state, key, *slot)
    }

    /// The assistant with this principal, only to finish a delete that its
    /// owner already confirmed. It therefore checks neither the owner nor the
    /// lifecycle. `None` while the directory is missing or being restored.
    pub(crate) fn by_principal(
        &self,
        wanted: &UiaPrincipal,
    ) -> Result<Option<HostedAssistant>, HostError> {
        let Some((remote, configured)) = self.configured()? else {
            return Ok(None);
        };
        for (key, slot) in &configured {
            if assistant_principal(key)? != *wanted {
                continue;
            }
            match std::fs::symlink_metadata(self.directory(key, *slot)?) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(unavailable()),
            }
            let (state, catalog) = open_store(&remote)?;
            if catalog.restore_pending(key)? {
                return Ok(None);
            }
            return self.assistant(&state, key, *slot).map(Some);
        }
        Ok(None)
    }

    /// The configured assistants, `None` without any.
    fn configured(&self) -> Result<Option<(File, Vec<Entry>)>, HostError> {
        if remote_state_dir_for_profile(&self.home, &self.profile).map_err(|_| unavailable())?
            != self.remote_dir
        {
            return Err(unavailable());
        }
        let remote = match open_private(&self.remote_dir) {
            Ok(remote) => remote,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(unavailable()),
        };
        let entries: Vec<Entry> = load_profile(&remote)?
            .entries()
            .map(|(key, slot)| (key.clone(), slot))
            .collect();
        Ok((!entries.is_empty()).then_some((remote, entries)))
    }

    /// The user of all active owner devices in the shared tenant. A device
    /// without a membership or a second user leaves the owner open.
    fn owner_user(&self) -> Result<String, HostError> {
        let registry = Registry::open(self.remote_dir.clone()).map_err(|_| unavailable())?;
        let mut owner: Option<(String, DeviceId)> = None;
        for row in registry.access_members()? {
            if row.ended
                || row.record.tier != PermissionTier::Owner
                || row.record.tenant != self.tenant
            {
                continue;
            }
            let member = row.member.ok_or(HostError::NotFound)?;
            match &owner {
                Some((user, _)) if *user != member.user_id => return Err(HostError::NotFound),
                Some(_) => {}
                None => owner = Some((member.user_id, member.device)),
            }
        }
        let (user, device) = owner.ok_or(HostError::NotFound)?;
        // The rows above are only a view. This is the current evidence.
        let member = registry
            .owner_provisioning_membership(&device)
            .map_err(|_| HostError::NotFound)?;
        if member.tenant != self.tenant || member.user_id != user {
            return Err(HostError::NotFound);
        }
        Ok(user)
    }

    fn directory(&self, key: &AssistantInstanceKey, slot: StoreSlot) -> Result<PathBuf, HostError> {
        let mut path = self.remote_dir.join(STORE);
        let relative = slot.relative_root(key)?;
        // An empty path would add a trailing separator.
        if !relative.as_os_str().is_empty() {
            path.push(relative);
        }
        Ok(path)
    }

    fn assistant(
        &self,
        state: &File,
        key: &AssistantInstanceKey,
        slot: StoreSlot,
    ) -> Result<HostedAssistant, HostError> {
        let verified = slot.open_root(state, key)?.metadata()?;
        let directory = self.directory(key, slot)?;
        let named = open_private(&directory)
            .and_then(|named| named.metadata())
            .map_err(|_| unavailable())?;
        if (named.dev(), named.ino()) != (verified.dev(), verified.ino()) {
            return Err(unavailable());
        }
        Ok(HostedAssistant {
            principal: assistant_principal(key)?,
            key: key.clone(),
            directory,
        })
    }
}

fn open_store(remote: &File) -> Result<(File, PersonalUiaCatalog), HostError> {
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    ensure_owned_directory(&state)?;
    if state.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    let catalog = open_dir_at(state.as_fd(), Path::new("catalog"))?;
    let catalog = PersonalUiaCatalog::from_directory(catalog)?;
    Ok((state, catalog))
}

fn unavailable() -> HostError {
    HostError::Storage("hosted assistant storage is unavailable".into())
}

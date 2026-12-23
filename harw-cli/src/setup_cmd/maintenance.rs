//! Optional local maintenance. Only a separate, owner-approved notebook
//! schedule can request a snapshot. Never run setup actions or live probes.

use std::{os::fd::AsFd as _, path::Path};

use harw_agent_dsl::roles::AgentRoleId;
use harw_fsutil::{ensure_owned_directory, ensure_private_regular, open_dir_at};
use harw_ops::workbench::agenda::SetupHealth;
use harw_registry_defaults::ConfigAgents;
use harw_types::ContentDigest;

use super::{
    flow::{Evidence, Goal},
    journal::{Journal, Phase},
    local::{CHANGED, Site, digest, regular},
};

mod extended;

pub(crate) use extended::extended_health;

pub(crate) fn scheduled_health(
    home: &Path,
    profile: &str,
    receipt: ContentDigest,
) -> Result<SetupHealth, String> {
    let site = Site::open(home)?;
    let root = site.require_root()?;
    let source = Journal::read(&site, receipt)?.ok_or(CHANGED)?;
    if site.profile_name != profile
        || source.review.goal != Goal::Bootstrap
        || source.phase != Phase::Verified
        || source.evidence != Evidence::BootstrapReady
        || source.installation != Some(site.installation(&root)?)
    {
        return Err(CHANGED.into());
    }
    let private_auth =
        || regular(&root, Path::new("auth.toml")).is_ok_and(|f| ensure_private_regular(&f).is_ok());
    let auth_file_private = private_auth();
    let dir = site.profile_dir(&root)?;
    let local_storage_ready = ["knowledge", "memories", "sessions"].iter().all(|name| {
        open_dir_at(dir.as_fd(), Path::new(name))
            .is_ok_and(|file| ensure_owned_directory(&file).is_ok())
    });

    // A parse error is an observable degradation. Missing custody, target
    // drift or unreadable configuration instead suspend the schedule.
    let document = site.document(&root)?;
    let revision = site.revision(&root, &document)?;
    let config = if auth_file_private {
        site.resolve(&document).ok()
    } else {
        None
    };
    let configured_model_available = config.as_ref().is_some_and(|cfg| {
        let (Some(provider), Some(model)) = (
            cfg.harness.default_provider.as_deref(),
            cfg.harness.default_model.as_deref(),
        ) else {
            return false;
        };
        cfg.providers
            .get(provider)
            .is_some_and(|p| p.enabled && p.name == provider && p.validate().is_ok())
            && cfg
                .models
                .get(model)
                .is_some_and(|m| m.id == model && m.provider == provider && m.validate().is_ok())
    });
    let configured_uia_installed = config.as_ref().is_some_and(|cfg| {
        let Some(id) = cfg.harness.active_uia_definition.as_deref() else {
            return false;
        };
        ConfigAgents::from_config_validated(cfg).is_ok_and(|agents| {
            agents
                .executable_agents
                .get(id)
                .is_some_and(|agent| agent.role() == AgentRoleId::UserInterface)
        })
    });
    site.fence(source.root)?;
    if site.revision(&root, &site.document(&root)?)? != revision
        || private_auth() != auth_file_private
    {
        return Err(CHANGED.into());
    }
    Ok(SetupHealth {
        receipt,
        observed_at: jiff::Timestamp::now(),
        local_configuration_valid: config.is_some(),
        auth_file_private,
        local_storage_ready,
        configured_model_available,
        configured_uia_installed,
        configuration_revision: digest(&("harw.setup.health/v1", receipt, revision))?,
        extended: None,
    })
}

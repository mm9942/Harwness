//! Explicit persistent UIA presentation and history for the Client Onion inlet.

mod submission;

use std::{
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    sync::Arc,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_at,
    open_dir_nofollow,
};
use harw_local_host::CatalogPersonalUiaPresentation;
use harw_node_listener::PersonalUiaSubmitPort;
use harw_node_transport::node_key_fingerprint;
use harw_protocol::uia::{
    AssistantAvailability, AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef,
    AssistantScope, CoordinatorRef,
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    AssistantTrust, HostError, SessionHost, uia_catalog::PersonalUiaCatalog,
    uia_grants::PersonalUiaGrantStore,
};
use harw_session_store::TranscriptStore;
use harw_types::NodeId;
use serde::{Deserialize, Serialize};

use crate::{
    admin::membership::Registry,
    personal_uia_provision::{STORE, lock_current_remote, private_child},
};

pub(crate) const CONFIG_FILE: &str = "personal-uia-presentation.json";
const MAX_CONFIG_BYTES: u64 = 16 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) version: u8,
    pub(crate) owner: AssistantScope,
    pub(crate) instance: AssistantInstanceId,
}

pub(super) fn mount_presentation(
    host: &SessionHost,
    remote_dir: &Path,
    home: &Path,
    node: &NodeId,
    public_key: &[u8],
    membership: Arc<Registry>,
) -> Result<Option<Arc<dyn PersonalUiaSubmitPort>>, HostError> {
    let remote = File::from(open_dir_nofollow(remote_dir)?);
    ensure_owned_directory(&remote)?;
    let Some(config) = load_config(&remote)? else {
        return Ok(None);
    };
    let _policy = lock_current_remote(remote_dir, &remote).map_err(HostError::Storage)?;
    let config = match load_config(&remote)? {
        Some(current)
            if current.version == config.version
                && current.instance == config.instance
                && current.owner == config.owner =>
        {
            current
        }
        _ => return Err(unavailable()),
    };
    let coordinator_key = node_key_fingerprint(public_key).ok_or_else(unavailable)?;
    // V0 binds the local roster's authority to this exact configured gateway.
    // Other issuers require independent, explicitly verified federation proof.
    if config.version != 1
        || config.owner.issuer != *node
        || config.owner.issuer_key_fingerprint != coordinator_key
    {
        return Err(unavailable());
    }
    let instance = AssistantInstanceRef {
        key: AssistantInstanceKey {
            scope: config.owner,
            instance_id: config.instance,
        },
        coordinator: CoordinatorRef {
            node: node.clone(),
            key_fingerprint: coordinator_key,
            epoch: NonZeroU64::new(host.epoch()).ok_or_else(unavailable)?,
        },
    };
    instance.validate().map_err(|_| unavailable())?;

    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    ensure_owned_directory(&state)?;
    let catalog = Arc::new(PersonalUiaCatalog::from_directory(open_dir_at(
        state.as_fd(),
        Path::new("catalog"),
    )?)?);
    let record = catalog
        .read_for_coordinator(&instance)?
        .ok_or_else(unavailable)?;
    let grants = Arc::new(PersonalUiaGrantStore::from_directory(
        open_dir_at(state.as_fd(), Path::new("grants"))?,
        instance.clone(),
        membership,
    )?);
    let profile_name = harw_home::active_profile_name(home);
    if super::remote_state_dir_for_profile(home, &profile_name).map_err(|_| unavailable())?
        != remote_dir
    {
        return Err(unavailable());
    }
    let profile = harw_home::profile_dir(home, &profile_name).map_err(|_| unavailable())?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile.clone()])
        .map_err(|_| unavailable())?;
    let definitions = Arc::new(ConfigAgents::from_config(&config).map_err(|_| unavailable())?);

    host.install_persistent_uia_admission(
        AssistantTrust {
            issuer: node.clone(),
            issuer_key_fingerprint: coordinator_key,
            coordinator: node.clone(),
            coordinator_key_fingerprint: coordinator_key,
        },
        grants,
    )?;
    let history_available = private_child(&state, "transcripts")
        .and_then(|_| {
            let transcripts = TranscriptStore::new(&remote_dir.join(STORE).join("transcripts"));
            host.install_persistent_uia_writer(Arc::clone(&catalog), Arc::new(transcripts))
                .map_err(io::Error::other)
        })
        .is_ok();
    if !history_available {
        tracing::warn!("Personal UIA history could not be mounted");
    }
    drop(_policy);
    let submission: Option<Arc<dyn PersonalUiaSubmitPort>> = if history_available {
        match submission::Submission::open(
            home,
            &profile,
            &config,
            Arc::clone(&catalog),
            &instance,
            &record,
        ) {
            Ok(Some(submission)) => Some(Arc::new(submission)),
            Ok(None) => None,
            Err(_) => {
                tracing::warn!("Personal UIA approved model route could not be mounted");
                None
            }
        }
    } else {
        None
    };
    let send_available = submission.is_some();
    let revision = record.config_revision;
    let presentation = Arc::new(
        CatalogPersonalUiaPresentation::new(
            catalog,
            definitions,
            Arc::new(move |current, current_revision| {
                if send_available && current == &instance && current_revision == revision {
                    AssistantAvailability::Available
                } else {
                    AssistantAvailability::Offline
                }
            }),
        )
        .with_history(history_available),
    );
    host.install_persistent_uia_presentation(presentation)?;
    Ok(submission)
}

pub(crate) fn load_config(remote: &File) -> Result<Option<Config>, HostError> {
    let file = match open_beneath(
        remote.as_fd(),
        Path::new(CONFIG_FILE),
        OpenMode::read_only(),
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(unavailable());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| unavailable())
}

fn unavailable() -> HostError {
    HostError::Storage("personal UIA presentation configuration is unavailable".into())
}

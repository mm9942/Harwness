//! Local selection metadata. Only SDK/HubStore evidence can authorize a handover.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::owner_hub::{plain_absolute, read_private};

const FILE: &str = "fleet-client.toml";
const CLIENT_LIMIT: u64 = 64 * 1024;
const CANDIDATE_LIMIT: u64 = 256 * 1024;
const MAX_WORKERS: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub(super) version: u8,
    pub(super) fleet: String,
    pub(super) hub_alias: String,
    #[serde(default)]
    pub(super) workers: Vec<Worker>,
    pub(super) local: Option<Local>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Worker {
    pub(super) alias: String,
    pub(super) control_onion: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Local {
    pub(super) alias: String,
    pub(super) config: PathBuf,
    pub(super) preparation_id: String,
}

#[derive(Deserialize)]
pub(super) struct PreparedConfig {
    pub(super) version: u8,
    pub(super) profile: String,
    pub(super) fleet: String,
    pub(super) journal: PathBuf,
    pub(super) local: Service,
}

#[derive(Deserialize)]
pub(super) struct Service {
    pub(super) role: String,
    pub(super) node: String,
    pub(super) key_blake3: String,
    pub(super) onion: String,
}

pub(super) fn load(home: &Path, profile: &str) -> Result<(PathBuf, String, Config), String> {
    let path = harw_home::profile_dir(home, profile)
        .map_err(|error| error.to_string())?
        .join(FILE);
    let text = read_private(&path, CLIENT_LIMIT).ok_or_else(|| {
        format!(
            "Fleet needs the owner-private client selection file {}.",
            path.display()
        )
    })?;
    let cfg: Config = toml::from_str(&text).map_err(|_| "Invalid Fleet client selection file.")?;
    let mut aliases = BTreeSet::new();
    if cfg.version != 1
        || cfg.fleet.is_empty()
        || cfg.workers.len() > MAX_WORKERS
        || !aliases.insert(cfg.hub_alias.as_str())
        || cfg
            .workers
            .iter()
            .any(|worker| !aliases.insert(worker.alias.as_str()))
        || cfg.local.as_ref().is_some_and(|local| {
            !plain_absolute(&local.config) || !aliases.insert(local.alias.as_str())
        })
    {
        return Err("Invalid or duplicate Fleet profile selections.".into());
    }
    Ok((path, text, cfg))
}

pub(super) fn still_current(path: &Path, expected: &str) -> bool {
    read_private(path, CLIENT_LIMIT).as_deref() == Some(expected)
}

pub(super) fn prepared(local: &Local) -> Result<(String, PreparedConfig), String> {
    let bytes = read_private(&local.config, CANDIDATE_LIMIT)
        .ok_or("The original owner-private fleet prepare configuration is unavailable.")?;
    let cfg: PreparedConfig = toml::from_str(&bytes)
        .map_err(|_| "The original fleet prepare configuration is invalid.")?;
    if cfg.version != 1 || cfg.local.role != "hub_candidate" || !plain_absolute(&cfg.journal) {
        return Err(
            "The selected configuration does not identify a local prepared hub role.".into(),
        );
    }
    Ok((bytes, cfg))
}

pub(super) fn prepare_current(path: &Path, expected: &str) -> bool {
    read_private(path, CANDIDATE_LIMIT).as_deref() == Some(expected)
}

pub(super) fn hint(local: Option<&Local>) -> String {
    local.map_or_else(
        || "Configure the local prepared role in fleet-client.toml, then run harw cloud fleet prepare --config PATH --id ID.".into(),
        |local| format!("Prepare this private role with harw cloud fleet prepare --config {} --id {}.",
            local.config.display(), local.preparation_id),
    )
}

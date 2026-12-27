//! Shared profile persistence for app model references. Provider definitions,
//! credentials and model lists remain in the existing Harwness stores.
use std::{fs, io::{self, Read}, path::Path};
use crate::{ConfigError, ConfigResult, ResolvedConfig, writer::{ConfigSaveOutcome, ConfigWriter}};
use super::{AppModelBindings, AppModelRole, AppModelSelection};

pub const FILE_NAME: &str = "app-model-bindings.toml";
const MAX_BYTES: usize = 16 * 1024;

fn invalid() -> ConfigError {
    ConfigError::Invalid("invalid app model bindings".into())
}

fn parse(text: &str) -> ConfigResult<AppModelBindings> {
    if text.len() > MAX_BYTES { return Err(invalid()); }
    let saved:AppModelBindings=toml::from_str(text).map_err(|_|invalid())?;
    if !saved.valid_external_references(){return Err(invalid());}
    Ok(saved)
}

/// The caller supplies its already authenticated, resolved profile folder.
/// This operation never opens a provider connection or reads credentials.
pub fn load(profile: &Path) -> ConfigResult<AppModelBindings> {
    let path = profile.join(FILE_NAME);
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(AppModelBindings::default()),
        Err(e) => return Err(e.into()),
    };
    let mut text = String::new();
    file.take((MAX_BYTES + 1) as u64).read_to_string(&mut text)?;
    parse(&text)
}

/// Re-read under Harwness's existing cooperating writer lock; preserve all
/// sibling role assignments. A deleted/disabled model cannot be newly saved.
/// ConfigSaveOutcome explicitly distinguishes uncertain durability.
pub fn set(
    profile: &Path, config: &ResolvedConfig, role: AppModelRole, selection: AppModelSelection,
) -> ConfigResult<ConfigSaveOutcome> {
    let path = profile.join(FILE_NAME);
    // Reject oversized legacy/corrupted input before the general writer opens it.
    match fs::metadata(&path) {
        Ok(meta) if meta.len() > MAX_BYTES as u64 => return Err(invalid()),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut writer = ConfigWriter::open_locked(&path)?;
    let mut saved = parse(&writer.document())?;
    let external=selection.valid_external_reference();
    saved.set(role, selection);
    match saved.resolve(config,role) {
        Ok(_) => {},
        Err(super::SelectionError::ExternalOwnerRequired) if external=>{},
        Err(_)=>return Err(ConfigError::Invalid("selected app provider or model is unavailable".into())),
    }
    let text = toml::to_string(&saved).map_err(|_| invalid())?;
    if text.len() > MAX_BYTES { return Err(invalid()); }
    *writer.document_mut() = text.parse().map_err(|_| invalid())?;
    writer.save_with_outcome()
}

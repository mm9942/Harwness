//! Offline operator setup for the separately pinned hosted Fleet control service.

use std::{fs::File, os::fd::AsFd as _, os::unix::fs::MetadataExt as _, path::Path};

use harw_onion::{OnionLocator, OnionServer, OnionServerConfig};
use rustix::fs::{Dir, FlockOperation, flock};

use super::CONTROL_NICKNAME;
use crate::{
    output::{OutputFormat, Printer},
    owner_hub::private_directory,
};

const DIRECTORIES: &str =
    "use separate existing owner-private absolute Fleet state and cache directories";
const MISSING: &str = "no dedicated Fleet control identity available";

pub(super) fn run(
    state: &Path,
    cache: &Path,
    port: u16,
    provision: bool,
    output: OutputFormat,
) -> Result<(), String> {
    let locator = resolve(state, cache, port, provision)?.to_string();
    Printer::new(output).value(
        &locator,
        serde_json::json!({"service_nickname": CONTROL_NICKNAME, "onion": locator}),
    )
}

fn locked(path: &Path) -> Result<File, String> {
    let directory = private_directory(path).ok_or(DIRECTORIES)?;
    flock(&directory, FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| "Fleet control directory is busy or cannot be locked")?;
    Ok(directory)
}

fn identity(directory: &File) -> Result<(u64, u64), String> {
    let metadata = directory.metadata().map_err(|_| DIRECTORIES)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn empty(directory: &File) -> Result<bool, String> {
    for entry in Dir::read_from(directory.as_fd()).map_err(|_| DIRECTORIES)? {
        let entry = entry.map_err(|_| DIRECTORIES)?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            return Ok(false);
        }
    }
    Ok(true)
}

fn resolve(state: &Path, cache: &Path, port: u16, provision: bool) -> Result<OnionLocator, String> {
    if port == 0 || state.starts_with(cache) || cache.starts_with(state) {
        return Err(DIRECTORIES.into());
    }
    let state_dir = locked(state)?;
    let cache_dir = locked(cache)?;
    let state_id = identity(&state_dir)?;
    let cache_id = identity(&cache_dir)?;
    if state_id == cache_id {
        return Err(DIRECTORIES.into());
    }

    // Arti takes paths. Check the operator's bindings on both sides of the
    // operation and keep both directory locks through the read-back.
    let verify = || -> Result<(), String> {
        if identity(&private_directory(state).ok_or(DIRECTORIES)?)? != state_id
            || identity(&private_directory(cache).ok_or(DIRECTORIES)?)? != cache_id
        {
            return Err("Fleet control directory changed during setup".into());
        }
        Ok(())
    };
    let mut config = OnionServerConfig::new(state, cache);
    config.nickname = CONTROL_NICKNAME.to_owned();
    config.virtual_port = port;
    let generated = if provision {
        if !empty(&state_dir)? || !empty(&cache_dir)? {
            return Err("Fleet control provisioning requires two empty directories".into());
        }
        verify()?;
        Some(
            OnionServer::provision_identity(&config)
                .map_err(|_| "could not provision the Fleet control identity")?,
        )
    } else {
        if empty(&state_dir)? {
            return Err(MISSING.into());
        }
        None
    };
    verify()?;
    let stored = OnionServer::stored_identity(&config)
        .map_err(|_| MISSING)?
        .ok_or(MISSING)?;
    verify()?;
    if generated
        .as_ref()
        .is_some_and(|expected| expected != &stored)
    {
        return Err("Fleet control identity changed during setup".into());
    }
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, CloudAction, CloudFleetAction, Command};
    use clap::Parser as _;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt as _, symlink},
        path::PathBuf,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn fixture() -> TestResult<(tempfile::TempDir, PathBuf, PathBuf)> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let state = root.join("state");
        let cache = root.join("cache");
        for dir in [&root, &state, &cache] {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok((temp, state, cache))
    }

    #[test]
    fn control_identity_defaults_to_lookup_and_has_no_nickname_override() -> TestResult {
        let args = [
            "harw",
            "--json",
            "cloud",
            "fleet",
            "control-identity",
            "--service-state",
            "/fixture/state",
            "--service-cache",
            "/fixture/cache",
        ];
        let parse = |extra: &[&str]| Cli::try_parse_from([args.as_slice(), extra].concat());
        let command = parse(&[])?;
        assert!(command.global.json);
        assert!(matches!(
            command.command,
            Some(Command::Cloud {
                action: CloudAction::Fleet {
                    action: CloudFleetAction::ControlIdentity {
                        provision: false,
                        port: 443,
                        ..
                    }
                }
            })
        ));
        assert!(matches!(
            parse(&["--provision", "--port", "8443"])?.command,
            Some(Command::Cloud {
                action: CloudAction::Fleet {
                    action: CloudFleetAction::ControlIdentity {
                        provision: true,
                        port: 8443,
                        ..
                    }
                }
            })
        ));
        assert!(parse(&["--port", "0"]).is_err());
        assert!(parse(&["--nickname", "harw-session"]).is_err());
        Ok(())
    }

    #[test]
    fn provisioned_control_reopens_and_passes_static_worker_preflight() -> TestResult {
        let (_temp, state, cache) = fixture()?;
        assert!(resolve(&state, &cache, 8443, false).is_err());
        assert!(empty(&File::open(&state)?)? && empty(&File::open(&cache)?)?);
        let locator = resolve(&state, &cache, 8443, true)?;
        assert_eq!(locator.port(), 8443);
        assert!(resolve(&state, &cache, 8443, true).is_err());
        assert_eq!(resolve(&state, &cache, 8443, false)?, locator);

        let root = state.parent().ok_or("missing fixture parent")?;
        for dir in ["outbound", "outbound-cache"] {
            fs::create_dir(root.join(dir))?;
            fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o700))?;
        }
        let config = root.join("worker.toml");
        fs::write(
            &config,
            format!(
                r#"version = 1
profile = "fixture"
fleet = "fixture"
journal = "{root}/worker.json"
hosted_session_instance = "fixture-session"
service_peers = []
auth_socket = "{root}/auth.sock"
auth_peer_uid = 1
netsec_socket = "{root}/netsec.sock"
netsec_peer_uid = 1
service_state = "{root}/state"
service_cache = "{root}/cache"
service_nickname = "harw-fleet-control"
outbound_state = "{root}/outbound"
outbound_cache = "{root}/outbound-cache"
[local]
role = "worker"
node = "fixture-worker"
key_blake3 = "{pin}"
onion = "{locator}"
"#,
                root = root.display(),
                pin = "11".repeat(32),
            ),
        )?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
        crate::fleet_cmd::require_independent_control(&config)?;
        Ok(())
    }

    #[test]
    fn control_setup_preserves_a_legacy_service_identity() -> TestResult {
        let (_temp, state, cache) = fixture()?;
        let original = OnionServerConfig::new(&state, &cache);
        let locator = OnionServer::provision_identity(&original)?;
        assert!(resolve(&state, &cache, 443, false).is_err());
        assert!(resolve(&state, &cache, 443, true).is_err());
        assert_eq!(OnionServer::stored_identity(&original)?, Some(locator));
        Ok(())
    }

    #[test]
    fn control_setup_rejects_unsafe_busy_and_occupied_directories() -> TestResult {
        let (_temp, state, cache) = fixture()?;
        let link = state.with_file_name("link");
        symlink(&state, &link)?;
        assert!(resolve(&link, &cache, 443, true).is_err());
        assert!(resolve(&state, &state, 443, true).is_err());
        assert!(resolve(&state, &state.join("nested"), 443, true).is_err());
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755))?;
        assert!(resolve(&state, &cache, 443, true).is_err());
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o700))?;
        for dir in [&state, &cache] {
            let _guard = locked(dir)?;
            assert!(resolve(&state, &cache, 443, true).is_err());
        }
        fs::write(cache.join("occupied"), b"fixture")?;
        assert!(resolve(&state, &cache, 443, true).is_err());
        assert!(empty(&File::open(&state)?)?);
        assert_eq!(fs::read(cache.join("occupied"))?.as_slice(), b"fixture");
        Ok(())
    }
}

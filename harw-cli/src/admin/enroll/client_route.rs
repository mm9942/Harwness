//! Resolve a fresh enrollment against this profile's committed Client route.
//! The admin process does not own the gateway's publication lease or signer.

use std::io::{ErrorKind, Read};
use std::path::Path;

use harw_session_remote::ConnectionProfile;

use super::ServerIdentity;

#[cfg(all(target_os = "linux", feature = "onion"))]
mod managed;

const UNAVAILABLE: &str = "Client Onion route is not confirmed";
type Result<T> = std::result::Result<T, &'static str>;
type Retained = ([u8; 32], [u8; 32]);

fn retained(remote: &Path) -> Result<Option<Retained>> {
    #[cfg(target_os = "linux")]
    {
        crate::onion_identity::publication_fence::ClientPublicationFence::retained(remote)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = remote;
        Ok(None)
    }
}

impl ServerIdentity {
    pub(super) fn client_onion(&self, remote: &Path, tenant: &str) -> Result<Option<String>> {
        let before = retained(remote)?;
        let locator = match (&self.onion_locator_file, &self.rollover_config, before) {
            (None, None, None) => return Ok(None),
            (Some(path), None, None) => self.static_locator(path)?,
            #[cfg(all(target_os = "linux", feature = "onion"))]
            (Some(_), Some(config), Some(record)) => {
                managed::current(self, remote, tenant, config, record)?
            }
            // A managed profile must never downgrade to a stale legacy file
            // or issue a direct-only profile on a missing or uncertain read.
            _ => return Err(UNAVAILABLE),
        };
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        let _ = tenant;
        if retained(remote)? != before {
            return Err(UNAVAILABLE);
        }
        Ok(Some(locator))
    }

    fn static_locator(&self, path: &Path) -> Result<String> {
        let current = read_locator(path)?.ok_or(UNAVAILABLE)?;
        let backup = crate::onion_identity::backup_dir(path.parent().ok_or(UNAVAILABLE)?)
            .join(crate::session_listener::ONION_LOCATOR_FILE);
        if read_locator(&backup)?.is_some_and(|saved| saved != current) {
            return Err(UNAVAILABLE);
        }
        self.onion_profile(&current)?;
        Ok(current)
    }

    fn onion_profile(&self, locator: &str) -> Result<ConnectionProfile> {
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": "Harw Client",
                "server_node_id": self.node_id,
                "server_public_key_hex": self.public_key_hex,
                "onion": locator,
            })
            .to_string(),
        )
        .map_err(|_| UNAVAILABLE)?;
        if profile.onion().ok_or(UNAVAILABLE)?.to_string() != locator {
            return Err(UNAVAILABLE);
        }
        Ok(profile)
    }
}

fn read_locator(path: &Path) -> Result<Option<String>> {
    let file = match harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNAVAILABLE),
    };
    if !file.metadata().map_err(|_| UNAVAILABLE)?.is_file() {
        return Err(UNAVAILABLE);
    }
    let mut text = String::new();
    file.take(101)
        .read_to_string(&mut text)
        .map_err(|_| UNAVAILABLE)?;
    if text.len() > 100 {
        return Err(UNAVAILABLE);
    }
    Ok(Some(text.trim().to_owned()))
}

#[cfg(test)]
mod tests;

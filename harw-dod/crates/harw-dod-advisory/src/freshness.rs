//! An update witness supplied by the administrator's database updater.

use std::io::{ErrorKind, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;

use harw_dod_cap::{ReadScope, SensorError};
use jiff::{SignedDuration, Timestamp};

use crate::config::AdvisoryConfig;
use crate::sensor::STALE_DATABASE_AGE;

/// A UTC RFC3339 timestamp followed by a newline, atomically replaced by
/// the database updater after a successful refresh of its installed snapshot.
pub const DATABASE_FRESHNESS_FILE: &str = ".harw-advisory-updated-at";

const MAX_WITNESS_BYTES: u64 = 64;
const O_NONBLOCK: i32 = 0o4000;
const O_NOFOLLOW: i32 = 0o400000;

/// Freshness of the configured database according to its independent updater.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseFreshness {
    /// No update witness can be found.
    Missing,
    /// The witness is unreadable, invalid, or in the future.
    Degraded,
    /// An installed snapshot has exceeded its freshness window.
    Stale(SignedDuration),
    /// The updater confirmed this snapshot within the freshness window.
    Fresh(SignedDuration),
}

impl DatabaseFreshness {
    /// Age since the snapshot's last successful refresh, when known.
    #[must_use]
    pub const fn age(self) -> Option<SignedDuration> {
        match self {
            Self::Fresh(age) | Self::Stale(age) => Some(age),
            Self::Missing | Self::Degraded => None,
        }
    }
}

impl AdvisoryConfig {
    /// Read the independent freshness witness within the database's read scope.
    #[must_use]
    pub fn database_freshness(&self, now: Timestamp) -> DatabaseFreshness {
        self.freshness_in_scope(&self.read_scope(), now)
    }

    pub(crate) fn freshness_in_scope(
        &self,
        scope: &ReadScope,
        now: Timestamp,
    ) -> DatabaseFreshness {
        let root = match scope.resolve(&self.db_path) {
            Ok(root) => root,
            Err(SensorError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                return DatabaseFreshness::Missing;
            }
            Err(_) => return DatabaseFreshness::Degraded,
        };
        match std::fs::symlink_metadata(root.join("crates")) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return DatabaseFreshness::Missing,
            _ => return DatabaseFreshness::Degraded,
        }
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK | O_NOFOLLOW)
            .open(root.join(DATABASE_FRESHNESS_FILE))
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return DatabaseFreshness::Missing,
            Err(_) => return DatabaseFreshness::Degraded,
        };
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return DatabaseFreshness::Degraded;
        }
        let mut content = String::new();
        if file
            .take(MAX_WITNESS_BYTES + 1)
            .read_to_string(&mut content)
            .is_err()
            || content.len() > MAX_WITNESS_BYTES as usize
        {
            return DatabaseFreshness::Degraded;
        }
        let Some(updated) = content
            .strip_suffix('\n')
            .filter(|value| value.ends_with('Z'))
            .and_then(|value| value.parse::<Timestamp>().ok())
        else {
            return DatabaseFreshness::Degraded;
        };
        let age = now.duration_since(updated);
        if age.is_negative() {
            DatabaseFreshness::Degraded
        } else if age >= STALE_DATABASE_AGE {
            DatabaseFreshness::Stale(age)
        } else {
            DatabaseFreshness::Fresh(age)
        }
    }
}

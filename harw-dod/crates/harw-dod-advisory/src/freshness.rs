//! An update witness supplied by the administrator's database updater.

use std::fs::File;
use std::io::{ErrorKind, Read as _};

use harw_dod_cap::{ReadScope, SensorError};
use jiff::{SignedDuration, Timestamp};
use rustix::fs::{Mode, OFlags};

use crate::config::AdvisoryConfig;
use crate::sensor::STALE_DATABASE_AGE;

/// A UTC RFC3339 timestamp followed by a newline, atomically replaced by
/// the database updater after a successful refresh of its installed snapshot.
pub const DATABASE_FRESHNESS_FILE: &str = ".harw-advisory-updated-at";

const MAX_WITNESS_BYTES: u64 = 64;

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
        let file = match rustix::fs::open(
            root.join(DATABASE_FRESHNESS_FILE),
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return DatabaseFreshness::Missing,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Fixture, TestResult, ctx};
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn test_review_d1_fresh_witness_must_be_a_regular_file() -> TestResult {
        let fixture = Fixture::new()?;
        let config = AdvisoryConfig {
            db_path: fixture.db(),
            lockfiles: Vec::new(),
            max_advisories: 1,
        };
        fs::create_dir_all(config.db_path.join("crates")).map_err(ctx("advisory database"))?;
        let now = Timestamp::from_second(1_700_000_000).map_err(ctx("clock"))?;
        let witness = config.db_path.join(DATABASE_FRESHNESS_FILE);
        fs::write(&witness, "2023-11-14T22:13:20Z\n").map_err(ctx("write fresh witness"))?;
        assert_eq!(
            config.database_freshness(now),
            DatabaseFreshness::Fresh(SignedDuration::ZERO)
        );

        let target = config.db_path.join("actual-witness");
        fs::rename(&witness, &target).map_err(ctx("move valid witness"))?;
        symlink(&target, &witness).map_err(ctx("link to valid witness"))?;
        assert_eq!(config.database_freshness(now), DatabaseFreshness::Degraded);
        Ok(())
    }
}

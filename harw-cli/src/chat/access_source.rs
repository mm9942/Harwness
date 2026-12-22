//! Requests for device access of the gateway on this machine, for the chat.
//!
//! The chat asks its user about open requests. Whoever may write this profile
//! already owns the gateway's files, so the local list needs no device
//! identity. This source only reads and decides: it starts no gateway, creates
//! no file and is not offered where no gateway of this profile is set up.
//!
//! IDs, names and errors never reach a log.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_protocol::{
    PortError, PortFuture,
    device_access::{Command, DecidedBy, OUTCOME_UNKNOWN, Reply},
};
use harw_session_host::HostError;
use harw_tui::AccessSource;

use crate::device_access::{LocalOwner, worker_running};

struct LocalAccess {
    home: PathBuf,
    /// The profile the chat was started with.
    profile: String,
}

/// The requests of `profile`, when this machine hosts its gateway. Any doubt
/// means none.
pub(crate) fn for_profile(home: &Path, profile: &str) -> Option<Arc<dyn AccessSource>> {
    hosted_here(home, profile).then(|| {
        Arc::new(LocalAccess {
            home: home.to_path_buf(),
            profile: profile.to_owned(),
        }) as Arc<dyn AccessSource>
    })
}

fn hosted_here(home: &Path, profile: &str) -> bool {
    if harw_home::active_profile_name(home) != profile {
        return false;
    }
    let Ok(remote_dir) = crate::session_serve_remote::remote_state_dir(home) else {
        return false;
    };
    if !std::fs::symlink_metadata(&remote_dir).is_ok_and(|found| found.is_dir()) {
        return false;
    }
    listener_enabled(home, profile) || worker_running(&remote_dir).is_ok_and(|running| running)
}

fn listener_enabled(home: &Path, profile: &str) -> bool {
    let Ok(profile_dir) = harw_home::profile_dir(home, profile) else {
        return false;
    };
    harw_config::discover_config(&[home.to_path_buf(), profile_dir]).is_ok_and(|config| {
        let section = &config.harness.session_listener;
        section.enabled && crate::session_listener::plan(section).is_ok()
    })
}

impl LocalAccess {
    fn answer(&self, command: Command) -> Result<Reply, PortError> {
        // `LocalOwner` always serves the active profile. Another one than the
        // chat was started with must never be decided from here.
        if harw_home::active_profile_name(&self.home) != self.profile {
            return Err(PortError::Denied("the active profile changed".into()));
        }
        let writes = command.writes();
        let owner = LocalOwner::open(&self.home, DecidedBy::Local)?;
        match command {
            Command::List { after, limit } => owner.page(after, limit),
            Command::Get { id } => owner.get(id),
            Command::Review {
                id,
                revision,
                choice,
            } => owner.review(id, revision, choice),
            Command::Decide {
                id,
                revision,
                choice,
                review,
            } => owner.decide(id, revision, choice, review),
            Command::Ask(_) | Command::Propose(_) | Command::SetDefault { .. } => {
                Err(HostError::Denied("not available in the chat".into()))
            }
        }
        .map_err(|error| match error {
            // Something may have been written.
            HostError::Storage(_) | HostError::Driver(_) if writes => unknown(),
            other => other.into(),
        })
    }
}

fn unknown() -> PortError {
    PortError::Busy(OUTCOME_UNKNOWN.into())
}

impl AccessSource for LocalAccess {
    fn call(&self, command: Command) -> PortFuture<'_, Reply> {
        let local = Self {
            home: self.home.clone(),
            profile: self.profile.clone(),
        };
        Box::pin(async move {
            let writes = command.writes();
            // Files and their locks must not hold up the screen.
            match tokio::task::spawn_blocking(move || local.answer(command)).await {
                Ok(reply) => reply,
                Err(_) if writes => Err(unknown()),
                Err(_) => Err(PortError::Transport("host error".into())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harw_protocol::device_access::{Choice, RequestId};
    use harw_types::ContentDigest;

    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    const LISTENER: &str = "[session_listener]\nenabled = true\nnode_id = \"node-a\"\n";

    /// A profile with this configuration, optionally with a gateway's state.
    fn home(base: &Path, config: &str, state: bool) -> TestResult<(PathBuf, String)> {
        let home = base.join("home");
        let profile = harw_home::active_profile_name(&home);
        let dir = harw_home::profile_dir(&home, &profile).map_err(ctx("profile"))?;
        fs::create_dir_all(&dir).map_err(ctx("profile directory"))?;
        fs::write(dir.join("config.toml"), config).map_err(ctx("configuration"))?;
        if state {
            let remote = crate::session_serve_remote::remote_state_dir(&home)
                .map_err(ctx("state directory"))?;
            fs::create_dir_all(remote).map_err(ctx("state directory"))?;
        }
        Ok((home, profile))
    }

    #[test]
    fn only_a_profile_that_hosts_a_gateway_here_has_requests() -> TestResult {
        for (config, state, expected) in [
            (LISTENER, true, true),
            (LISTENER, false, false),
            ("", true, false),
            // Without a node ID no gateway can have written a list.
            ("[session_listener]\nenabled = true\n", true, false),
        ] {
            let base = tempfile::tempdir().map_err(ctx("temporary directory"))?;
            let (home, profile) = home(base.path(), config, state)?;
            assert_eq!(for_profile(&home, &profile).is_some(), expected, "{config}");
            // Looking creates nothing.
            let remote = crate::session_serve_remote::remote_state_dir(&home)
                .map_err(ctx("state directory"))?;
            assert_eq!(remote.exists(), state);
            assert!(for_profile(&home, "another-profile").is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_profile_and_foreign_commands_are_refused() -> TestResult {
        let base = tempfile::tempdir().map_err(ctx("temporary directory"))?;
        let (home, profile) = home(base.path(), LISTENER, true)?;
        let id = RequestId::parse(&"a".repeat(32)).map_err(ctx("request"))?;
        let stale = LocalAccess {
            home: home.clone(),
            profile: "another-profile".into(),
        };
        let decide = Command::Decide {
            id,
            revision: std::num::NonZeroU64::MIN,
            choice: Choice::Refuse,
            review: ContentDigest::of(b"review"),
        };
        assert!(matches!(
            stale.call(decide).await,
            Err(PortError::Denied(_))
        ));
        let source = some_or(for_profile(&home, &profile), "local source")?;
        let default = Command::SetDefault {
            role: harw_types::PermissionTier::Observer,
            term: harw_protocol::device_access::Term::UntilRevoked,
            revision: 0,
        };
        assert!(source.call(default).await.is_err());
        Ok(())
    }
}

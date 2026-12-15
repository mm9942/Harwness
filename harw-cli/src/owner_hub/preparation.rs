//! Operator-only placement maintenance. The caller holds the stopped host's
//! epoch lock and has checked the original creator, membership and NetSec.

use std::io::ErrorKind;
use std::num::NonZeroU64;

use harw_cloud_gateway::owner_directory::{InitialOwner, OwnerDirectory};
use harw_cloud_gateway::route_admission::OwnerFence;
use serde::Deserialize;

use super::{SessionSelection, plain_absolute};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PreviousAssignment {
    owner_instance: String,
    owner_epoch: NonZeroU64,
    generation: NonZeroU64,
}

impl SessionSelection {
    pub(super) fn parse(source: &str) -> Result<Self, String> {
        let selection: Self =
            toml::from_str(source).map_err(|_| "Owner Hub: invalid session selection schema")?;
        // Never reinterpret a partially specified refresh as initial enrollment.
        if !matches!(
            (selection.version, selection.refresh.is_some()),
            (1, false) | (2, true)
        ) || !plain_absolute(&selection.owner_directory)
        {
            return Err("Owner Hub: invalid session selection version or owner directory".into());
        }
        Ok(selection)
    }

    pub(super) fn prepare_assignment(
        &self,
        tenant: &str,
        next_epoch: NonZeroU64,
    ) -> Result<OwnerFence, String> {
        let session = self.session.as_str();
        let owner = self.owner_node.as_str();
        let instance = self.owner_instance.as_str();
        if let Some(previous) = &self.refresh {
            // The one retained row must also identify an exact retry. A change
            // of instance would lose the old label and its epoch domain.
            if previous.owner_instance != instance
                || previous.owner_epoch.checked_add(1) != Some(next_epoch)
            {
                return Err(
                    "Owner Hub: refresh requires the same instance and stopped epoch".into(),
                );
            }
            let expected = OwnerFence {
                tenant: tenant.to_owned(),
                session_id: session.to_owned(),
                node_id: owner.to_owned(),
                host_instance: previous.owner_instance.clone(),
                owner_epoch: previous.owner_epoch.get(),
                generation: previous.generation,
            };
            let next_generation = previous
                .generation
                .checked_add(1)
                .ok_or("Owner Hub: owner generation exhausted")?;
            let directory =
                OwnerDirectory::open(&self.owner_directory).map_err(|error| error.to_string())?;
            let current = directory
                .current(tenant, session)
                .map_err(|error| error.to_string())?
                .ok_or("Owner Hub: refresh requires an existing assignment")?;
            if current == expected {
                // Compare the entire operator-pinned predecessor again under
                // the directory lock. Never retry a conflict with observed data.
                return directory
                    .refresh_same_node(&expected, instance, next_epoch.get())
                    .map_err(|error| error.to_string());
            }
            let successor = OwnerFence {
                owner_epoch: next_epoch.get(),
                generation: next_generation,
                ..expected
            };
            if current == successor {
                return Ok(current);
            }
            return Err("Owner Hub: assignment does not match the pinned refresh".into());
        }

        let directory = match std::fs::symlink_metadata(&self.owner_directory) {
            Ok(_) => OwnerDirectory::open(&self.owner_directory),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                OwnerDirectory::provision(&self.owner_directory)
            }
            Err(error) => {
                return Err(format!(
                    "Owner Hub: cannot inspect owner directory: {error}"
                ));
            }
        }
        .map_err(|error| error.to_string())?;
        match directory
            .current(tenant, session)
            .map_err(|error| error.to_string())?
        {
            Some(fence)
                if fence.node_id == owner
                    && fence.host_instance == instance
                    && fence.owner_epoch == next_epoch.get()
                    && fence.generation == NonZeroU64::MIN =>
            {
                Ok(fence)
            }
            Some(_) => Err("Owner Hub: an independently assigned owner already exists".into()),
            None => directory
                .assign_initial(InitialOwner {
                    tenant,
                    session_id: session,
                    node_id: owner,
                    host_instance: instance,
                    owner_epoch: next_epoch.get(),
                })
                .map_err(|error| error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    const SELECTION: &str = r#"
        version = 1
        profile = "default"
        device = "phone"
        session = "chat"
        owner_node = "owner-node"
        owner_instance = "owner-a"
        owner_directory = "/private/owners"
        netsec_socket = "/run/netsec.sock"
        netsec_peer_uid = 234
    "#;
    const REFRESH: &str = r#"
        [refresh]
        owner_instance = "owner-a"
        owner_epoch = 41
        generation = 1
    "#;

    fn private_root() -> TestResult<tempfile::TempDir> {
        let root = tempfile::tempdir().map_err(ctx("private owner root"))?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(ctx("private owner root mode"))?;
        Ok(root)
    }

    fn selection(root: &tempfile::TempDir, refresh: bool) -> TestResult<SessionSelection> {
        let source = if refresh {
            SELECTION.replace("version = 1", "version = 2") + REFRESH
        } else {
            SELECTION.to_owned()
        };
        let mut selected = SessionSelection::parse(&source).map_err(ctx("session selection"))?;
        selected.owner_directory = root.path().join("owners");
        Ok(selected)
    }

    fn number(value: u64) -> TestResult<NonZeroU64> {
        some_or(NonZeroU64::new(value), "nonzero epoch")
    }

    #[test]
    fn refresh_requires_a_complete_explicit_predecessor() -> TestResult {
        let v2 = SELECTION.replace("version = 1", "version = 2");
        assert!(SessionSelection::parse(&v2).is_err());
        assert!(SessionSelection::parse(&format!("{SELECTION}{REFRESH}")).is_err());
        for invalid in [
            REFRESH.replace("owner_instance = \"owner-a\"", ""),
            REFRESH.replace("owner_epoch = 41", ""),
            REFRESH.replace("generation = 1", ""),
            REFRESH.replace("owner_epoch = 41", "owner_epoch = 0"),
            REFRESH.replace("generation = 1", "generation = 0"),
            format!("{REFRESH}\nowner_node = \"different\""),
        ] {
            assert!(SessionSelection::parse(&format!("{v2}{invalid}")).is_err());
        }
        Ok(())
    }

    #[test]
    fn refresh_advances_once_and_rejects_stale_retries() -> TestResult {
        let root = private_root()?;
        let initial = selection(&root, false)?;
        let first = initial
            .prepare_assignment("tenant", number(41)?)
            .map_err(ctx("initial"))?;
        assert_eq!(
            initial
                .prepare_assignment("tenant", number(41)?)
                .map_err(ctx("initial retry"))?,
            first
        );
        assert!(initial.prepare_assignment("tenant", number(42)?).is_err());

        let refresh = selection(&root, true)?;
        let second = refresh
            .prepare_assignment("tenant", number(42)?)
            .map_err(ctx("refresh"))?;
        assert_eq!(
            second,
            OwnerFence {
                owner_epoch: 42,
                generation: number(2)?,
                ..first
            }
        );
        let mut retry = selection(&root, true)?;
        assert_eq!(
            retry
                .prepare_assignment("tenant", number(42)?)
                .map_err(ctx("retry"))?,
            second
        );
        assert!(initial.prepare_assignment("tenant", number(42)?).is_err());
        assert!(refresh.prepare_assignment("tenant", number(43)?).is_err());

        let mut wrong_pin = selection(&root, true)?;
        some_or(wrong_pin.refresh.as_mut(), "refresh pin")?.owner_instance = "wrong".into();
        assert!(wrong_pin.prepare_assignment("tenant", number(42)?).is_err());
        let pin = some_or(retry.refresh.as_mut(), "refresh pin")?;
        pin.owner_epoch = number(42)?;
        pin.generation = number(2)?;
        let third = retry
            .prepare_assignment("tenant", number(43)?)
            .map_err(ctx("next refresh"))?;
        assert_eq!(third.generation.get(), 3);
        assert!(refresh.prepare_assignment("tenant", number(42)?).is_err());
        assert_eq!(
            retry
                .prepare_assignment("tenant", number(43)?)
                .map_err(ctx("latest retry"))?,
            third
        );
        Ok(())
    }

    #[test]
    fn refresh_never_provisions_or_adopts_another_assignment() -> TestResult {
        let root = private_root()?;
        let refresh = selection(&root, true)?;
        let next = number(42)?;
        assert!(refresh.prepare_assignment("tenant", next).is_err());
        assert!(!refresh.owner_directory.exists());
        let initial = selection(&root, false)?;
        let first = initial
            .prepare_assignment("tenant", number(41)?)
            .map_err(ctx("initial"))?;
        let directory = OwnerDirectory::open(&refresh.owner_directory).map_err(ctx("open"))?;

        assert!(refresh.prepare_assignment("foreign", next).is_err());
        assert!(
            directory
                .current("foreign", "chat")
                .map_err(ctx("foreign scope"))?
                .is_none()
        );
        let mut wrong = selection(&root, true)?;
        wrong.owner_node =
            harw_types::NodeId::try_from_str("other-node").map_err(ctx("other node"))?;
        assert!(wrong.prepare_assignment("tenant", next).is_err());
        let mut wrong = selection(&root, true)?;
        wrong.owner_instance = "other".into();
        assert!(wrong.prepare_assignment("tenant", next).is_err());
        some_or(wrong.refresh.as_mut(), "refresh pin")?.owner_instance = "other".into();
        assert!(wrong.prepare_assignment("tenant", next).is_err());
        let mut wrong = selection(&root, true)?;
        some_or(wrong.refresh.as_mut(), "refresh pin")?.owner_epoch = number(40)?;
        assert!(wrong.prepare_assignment("tenant", next).is_err());
        for generation in [2, u64::MAX] {
            let mut wrong = selection(&root, true)?;
            some_or(wrong.refresh.as_mut(), "refresh pin")?.generation = number(generation)?;
            assert!(wrong.prepare_assignment("tenant", next).is_err());
        }
        assert_eq!(
            directory
                .current("tenant", "chat")
                .map_err(ctx("original row"))?,
            Some(first)
        );
        Ok(())
    }
}

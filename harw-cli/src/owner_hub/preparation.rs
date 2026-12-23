//! Operator-only placement maintenance. The caller holds the stopped host's
//! epoch lock and has checked the original creator, membership and NetSec.

use std::io::ErrorKind;
use std::num::NonZeroU64;
use std::path::Path;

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recovery {
    stopped_epoch: NonZeroU64,
    owner_pin_blake3: String,
}

impl Recovery {
    fn check(&self, remote: &Path, expected: &OwnerFence, next: NonZeroU64) -> Result<(), String> {
        // The assignment and stopped host are separate operator pins. The
        // caller derives next from the exact locally verified stopped epoch
        // and checks live NetSec before entering the epoch lock.
        if self.stopped_epoch.checked_add(1) != Some(next)
            || !matches!(
                self.stopped_epoch.get().checked_sub(expected.owner_epoch),
                Some(1 | 2)
            )
        {
            return Err("Owner Hub: recovery requires one or two intervening host starts".into());
        }
        let digest = super::fixed_pin(&self.owner_pin_blake3)
            .ok_or("Owner Hub: invalid previous Owner pin hash")?;
        #[cfg(feature = "owner-placement-hub-onion")]
        {
            crate::session_serve_remote::check_static_recovery_pin(remote, expected, digest)
        }
        #[cfg(not(feature = "owner-placement-hub-onion"))]
        {
            let _ = (remote, digest);
            Err("Owner Hub: recovery requires owner-placement-hub-onion".into())
        }
    }
}

impl SessionSelection {
    pub(super) fn parse(source: &str) -> Result<Self, String> {
        let selection: Self =
            toml::from_str(source).map_err(|_| "Owner Hub: invalid session selection schema")?;
        // Never reinterpret a partially specified refresh as initial enrollment.
        if !matches!(
            (
                selection.version,
                selection.refresh.is_some(),
                selection.recovery.is_some()
            ),
            (1, false, false) | (2, true, false) | (3, true, true)
        ) || !plain_absolute(&selection.owner_directory)
        {
            return Err("Owner Hub: invalid session selection version or owner directory".into());
        }
        // Refresh must retain the original label. Never create an initial
        // assignment that the Gateway cannot use on its next startup.
        if !crate::session_serve_remote::DirectOwnerStatusInstance::valid_label(
            &selection.owner_instance,
        ) {
            return Err("Owner Hub: invalid Gateway owner instance".into());
        }
        if selection.recovery.is_some() && !cfg!(feature = "owner-placement-hub-onion") {
            return Err("Owner Hub: recovery requires owner-placement-hub-onion".into());
        }
        Ok(selection)
    }

    pub(super) fn prepare_assignment(
        &self,
        tenant: &str,
        next_epoch: NonZeroU64,
        remote: &Path,
    ) -> Result<OwnerFence, String> {
        let session = self.session.as_str();
        let owner = self.owner_node.as_str();
        let instance = self.owner_instance.as_str();
        if let Some(previous) = &self.refresh {
            // The one retained row must also identify an exact retry. A change
            // of instance would lose the old label and its epoch domain.
            if previous.owner_instance != instance
                || (self.recovery.is_none()
                    && previous.owner_epoch.checked_add(1) != Some(next_epoch))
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
            if let Some(recovery) = &self.recovery {
                recovery.check(remote, &expected, next_epoch)?;
                // A retained successor cannot prove which earlier epoch was
                // skipped. Require the exact old row under the directory lock
                // even on retry. Never infer the predecessor from current data.
                return OwnerDirectory::open(&self.owner_directory)
                    .and_then(|directory| {
                        directory.refresh_same_node(&expected, instance, next_epoch.get())
                    })
                    .map_err(|error| error.to_string());
            }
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
    fn assignment_requires_an_instance_the_gateway_can_start() -> TestResult {
        let v2 = SELECTION.replace("version = 1", "version = 2") + REFRESH;
        let v3 = recovery_source(42, "previous");
        let mut sources = vec![SELECTION, v2.as_str()];
        if cfg!(feature = "owner-placement-hub-onion") {
            sources.push(v3.as_str());
        }
        let longest = "x".repeat(255);
        let too_long = "x".repeat(256);
        for source in sources {
            for invalid in ["", "owner a", "owner/a", "ä", too_long.as_str()] {
                assert!(SessionSelection::parse(&source.replace("owner-a", invalid)).is_err());
            }
            for valid in ["owner-a.b_c:1", longest.as_str()] {
                SessionSelection::parse(&source.replace("owner-a", valid))
                    .map_err(ctx("startable instance"))?;
            }
        }
        Ok(())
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
            .prepare_assignment("tenant", number(41)?, root.path())
            .map_err(ctx("initial"))?;
        assert_eq!(
            initial
                .prepare_assignment("tenant", number(41)?, root.path())
                .map_err(ctx("initial retry"))?,
            first
        );
        assert!(
            initial
                .prepare_assignment("tenant", number(42)?, root.path())
                .is_err()
        );

        let refresh = selection(&root, true)?;
        let second = refresh
            .prepare_assignment("tenant", number(42)?, root.path())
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
                .prepare_assignment("tenant", number(42)?, root.path())
                .map_err(ctx("retry"))?,
            second
        );
        assert!(
            initial
                .prepare_assignment("tenant", number(42)?, root.path())
                .is_err()
        );
        assert!(
            refresh
                .prepare_assignment("tenant", number(43)?, root.path())
                .is_err()
        );

        let mut wrong_pin = selection(&root, true)?;
        some_or(wrong_pin.refresh.as_mut(), "refresh pin")?.owner_instance = "wrong".into();
        assert!(
            wrong_pin
                .prepare_assignment("tenant", number(42)?, root.path())
                .is_err()
        );
        let pin = some_or(retry.refresh.as_mut(), "refresh pin")?;
        pin.owner_epoch = number(42)?;
        pin.generation = number(2)?;
        let third = retry
            .prepare_assignment("tenant", number(43)?, root.path())
            .map_err(ctx("next refresh"))?;
        assert_eq!(third.generation.get(), 3);
        assert!(
            refresh
                .prepare_assignment("tenant", number(42)?, root.path())
                .is_err()
        );
        assert_eq!(
            retry
                .prepare_assignment("tenant", number(43)?, root.path())
                .map_err(ctx("latest retry"))?,
            third
        );
        Ok(())
    }

    #[test]
    fn planned_refresh_resumes_four_exact_rows_without_a_second_advance() -> TestResult {
        let root = private_root()?;
        let next = number(42)?;
        let mut rows = Vec::new();
        // One stopped host can have sessions from different assignment generations.
        for (name, epoch) in [("chat", 40), ("two", 41), ("three", 41), ("four", 40)] {
            let mut initial = selection(&root, false)?;
            initial.session = harw_types::SessionId::try_from_str(name).map_err(ctx("session"))?;
            let first = initial
                .prepare_assignment("tenant", number(epoch)?, root.path())
                .map_err(ctx("initial assignment"))?;
            let previous = if epoch == 40 {
                OwnerDirectory::open(&initial.owner_directory)
                    .map_err(ctx("open previous directory"))?
                    .refresh_same_node(&first, "owner-a", 41)
                    .map_err(ctx("previous refresh"))?
            } else {
                first
            };
            let mut plan = selection(&root, true)?;
            plan.session = initial.session;
            some_or(plan.refresh.as_mut(), "planned predecessor")?.generation = previous.generation;
            let successor = OwnerFence {
                owner_epoch: next.get(),
                generation: number(previous.generation.get() + 1)?,
                ..previous.clone()
            };
            rows.push((plan, previous, successor));
        }

        // Two writes committed. The operator has no output for the second
        // and must retain the four original selections across the interruption.
        for (plan, _, _) in rows.iter().take(2) {
            plan.prepare_assignment("tenant", next, root.path())
                .map_err(ctx("interrupted refresh"))?;
        }
        // Applying the first row's generation to a different session must fail.
        let mut wrong = selection(&root, true)?;
        wrong.session = harw_types::SessionId::try_from_str("three").map_err(ctx("session"))?;
        some_or(wrong.refresh.as_mut(), "wrong predecessor")?.generation = number(2)?;
        assert!(
            wrong
                .prepare_assignment("tenant", next, root.path())
                .is_err()
        );
        let directory = OwnerDirectory::open(&root.path().join("owners"))
            .map_err(ctx("reopen partial directory"))?;
        for (index, (plan, previous, successor)) in rows.iter().enumerate() {
            let current = directory
                .current("tenant", plan.session.as_str())
                .map_err(ctx("check partial result"))?;
            let expected = if index < 2 { successor } else { previous };
            assert_eq!(current.as_ref(), Some(expected));
        }
        for (plan, _, successor) in rows {
            let result = plan
                .prepare_assignment("tenant", next, root.path())
                .map_err(ctx("resume exact plan"))?;
            assert_eq!(result, successor);
            assert!(
                plan.prepare_assignment("tenant", number(43)?, root.path())
                    .is_err()
            );
            assert_eq!(
                directory
                    .current("tenant", plan.session.as_str())
                    .map_err(ctx("read final assignment"))?,
                Some(successor)
            );
        }
        Ok(())
    }

    #[test]
    fn refresh_never_provisions_or_adopts_another_assignment() -> TestResult {
        let root = private_root()?;
        let refresh = selection(&root, true)?;
        let next = number(42)?;
        assert!(
            refresh
                .prepare_assignment("tenant", next, root.path())
                .is_err()
        );
        assert!(!refresh.owner_directory.exists());
        let initial = selection(&root, false)?;
        let first = initial
            .prepare_assignment("tenant", number(41)?, root.path())
            .map_err(ctx("initial"))?;
        let directory = OwnerDirectory::open(&refresh.owner_directory).map_err(ctx("open"))?;

        assert!(
            refresh
                .prepare_assignment("foreign", next, root.path())
                .is_err()
        );
        assert!(
            directory
                .current("foreign", "chat")
                .map_err(ctx("foreign scope"))?
                .is_none()
        );
        let mut wrong = selection(&root, true)?;
        wrong.owner_node =
            harw_types::NodeId::try_from_str("other-node").map_err(ctx("other node"))?;
        assert!(
            wrong
                .prepare_assignment("tenant", next, root.path())
                .is_err()
        );
        let mut wrong = selection(&root, true)?;
        wrong.owner_instance = "other".into();
        assert!(
            wrong
                .prepare_assignment("tenant", next, root.path())
                .is_err()
        );
        some_or(wrong.refresh.as_mut(), "refresh pin")?.owner_instance = "other".into();
        assert!(
            wrong
                .prepare_assignment("tenant", next, root.path())
                .is_err()
        );
        let mut wrong = selection(&root, true)?;
        some_or(wrong.refresh.as_mut(), "refresh pin")?.owner_epoch = number(40)?;
        assert!(
            wrong
                .prepare_assignment("tenant", next, root.path())
                .is_err()
        );
        for generation in [2, u64::MAX] {
            let mut wrong = selection(&root, true)?;
            some_or(wrong.refresh.as_mut(), "refresh pin")?.generation = number(generation)?;
            assert!(
                wrong
                    .prepare_assignment("tenant", next, root.path())
                    .is_err()
            );
        }
        assert_eq!(
            directory
                .current("tenant", "chat")
                .map_err(ctx("original row"))?,
            Some(first)
        );
        Ok(())
    }

    fn recovery_source(stopped: u64, pin: &str) -> String {
        let v3 = SELECTION.replace("version = 1", "version = 3");
        let digest = blake3::hash(pin.as_bytes());
        format!(
            "{v3}{REFRESH}\n[recovery]\nstopped_epoch = {stopped}\nowner_pin_blake3 = \"{digest}\"\n"
        )
    }

    #[test]
    fn recovery_is_explicit_and_never_downgrades_to_refresh_or_initial() -> TestResult {
        let source = recovery_source(43, "previous");
        assert_eq!(
            SessionSelection::parse(&source).is_ok(),
            cfg!(feature = "owner-placement-hub-onion")
        );
        for malformed in [
            source.replace("version = 3", "version = 1"),
            source.replace("version = 3", "version = 2"),
            source.replace(REFRESH, ""),
            source.replace("stopped_epoch = 43", ""),
            source.replace("stopped_epoch = 43", "stopped_epoch = 0"),
            source.replace("owner_pin_blake3", "pin"),
            format!("{source}allow_stale = true"),
            SELECTION.replace("version = 1", "version = 3") + REFRESH,
        ] {
            assert!(SessionSelection::parse(&malformed).is_err());
        }
        Ok(())
    }

    #[cfg(feature = "owner-placement-hub-onion")]
    mod recovery {
        use std::os::unix::fs::PermissionsExt as _;

        use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;

        use super::*;

        const PIN: &str = "owner-placement-hub.toml";

        fn write(root: &Path, name: &str, data: &str) -> TestResult {
            let path = root.join(name);
            std::fs::write(&path, data).map_err(ctx("private fixture"))?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(ctx("fixture mode"))
        }

        fn previous_pin(root: &Path) -> TestResult<String> {
            let hub = "11".repeat(ML_DSA_65_PUBLIC_KEY_LEN);
            let process = "22".repeat(ML_DSA_65_PUBLIC_KEY_LEN);
            let device = "33".repeat(ML_DSA_65_PUBLIC_KEY_LEN);
            let mut pin = format!(
                r#"
                onion_locator = "ceirceirceirceirceirceirceirceirceirceirceirceircei7l4yd.onion:443"
                node_id = "hub"
                public_key_hex = "{hub}"
                owner_epoch = 41
                process_public_key_hex = "{process}"
            "#
            );
            for session in ["chat", "two", "three", "four"] {
                pin.push_str(&format!(
                    r#"
                    [[report_assignments]]
                    tenant = "tenant"
                    session = "{session}"
                    generation = 1
                "#
                ));
            }
            write(root, PIN, &pin)?;
            write(
                root,
                "node-peers.conf",
                &format!("hub|{hub}\nphone-node|{device}\n"),
            )?;
            write(
                root,
                "node-devices.conf",
                "phone-node|phone|tenant|owner|active|phone\n",
            )?;
            Ok(pin)
        }

        fn recover(root: &Path, stopped: u64, pin: &str) -> TestResult<SessionSelection> {
            let mut selected = SessionSelection::parse(&recovery_source(stopped, pin))
                .map_err(ctx("recovery selection"))?;
            selected.owner_directory = root.join("owners");
            Ok(selected)
        }

        #[test]
        fn recovery_advances_four_exact_rows_once_after_one_or_two_unplanned_starts() -> TestResult
        {
            for stopped in [42, 43] {
                let root = private_root()?;
                let remote = root.path();
                let pin = previous_pin(remote)?;
                let next = number(stopped + 1)?;
                let mut initial = selection(&root, false)?;
                let mut regular = selection(&root, true)?;
                let mut recovery = recover(remote, stopped, &pin)?;
                assert!(recovery.prepare_assignment("tenant", next, remote).is_err());
                assert!(!recovery.owner_directory.exists());
                for session in ["chat", "two", "three", "four"] {
                    initial.session =
                        harw_types::SessionId::try_from_str(session).map_err(ctx("session"))?;
                    regular.session = initial.session.clone();
                    recovery.session = initial.session.clone();
                    let first = initial
                        .prepare_assignment("tenant", number(41)?, remote)
                        .map_err(ctx("initial"))?;
                    assert!(regular.prepare_assignment("tenant", next, remote).is_err());
                    let advanced = recovery
                        .prepare_assignment("tenant", next, remote)
                        .map_err(ctx("recovery"))?;
                    assert_eq!(
                        advanced,
                        OwnerFence {
                            owner_epoch: next.get(),
                            generation: number(2)?,
                            ..first
                        }
                    );
                    assert!(recovery.prepare_assignment("tenant", next, remote).is_err());
                    let directory = OwnerDirectory::open(&recovery.owner_directory)
                        .map_err(ctx("reopen directory"))?;
                    assert_eq!(
                        directory
                            .current("tenant", session)
                            .map_err(ctx("current"))?,
                        Some(advanced)
                    );
                }
            }
            Ok(())
        }

        #[test]
        fn recovery_refuses_a_mismatched_host_predecessor_or_assignment() -> TestResult {
            let root = private_root()?;
            let remote = root.path();
            let pin = previous_pin(remote)?;
            let initial = selection(&root, false)?;
            let first = initial
                .prepare_assignment("tenant", number(41)?, remote)
                .map_err(ctx("initial"))?;
            let next = number(44)?;
            for (stopped, target) in [(40, 41), (41, 42), (42, 44), (43, 45), (44, 45)] {
                let wrong = recover(remote, stopped, &pin)?;
                assert!(
                    wrong
                        .prepare_assignment("tenant", number(target)?, remote)
                        .is_err()
                );
            }
            let mut wrong = recover(remote, 43, &pin)?;
            assert!(wrong.prepare_assignment("foreign", next, remote).is_err());
            wrong.owner_instance = "other".into();
            assert!(wrong.prepare_assignment("tenant", next, remote).is_err());
            some_or(wrong.refresh.as_mut(), "refresh")?.owner_instance = "other".into();
            assert!(wrong.prepare_assignment("tenant", next, remote).is_err());
            let mut wrong = recover(remote, 43, &pin)?;
            wrong.owner_node = harw_types::NodeId::try_from_str("other").map_err(ctx("node"))?;
            assert!(wrong.prepare_assignment("tenant", next, remote).is_err());
            let mut wrong = recover(remote, 43, &pin)?;
            some_or(wrong.refresh.as_mut(), "refresh")?.generation = number(2)?;
            assert!(wrong.prepare_assignment("tenant", next, remote).is_err());
            let directory = OwnerDirectory::open(&initial.owner_directory).map_err(ctx("open"))?;
            assert_eq!(
                directory
                    .current("tenant", "chat")
                    .map_err(ctx("current"))?,
                Some(first)
            );
            Ok(())
        }

        #[test]
        fn recovery_checks_private_static_pins_and_the_independent_peer() -> TestResult {
            let root = private_root()?;
            let remote = root.path();
            let pin = previous_pin(remote)?;
            let initial = selection(&root, false)?;
            let first = initial
                .prepare_assignment("tenant", number(41)?, remote)
                .map_err(ctx("initial"))?;
            let next = number(44)?;
            let selected = recover(remote, 43, &pin)?;
            write(remote, PIN, &format!("{pin}\n"))?;
            assert!(selected.prepare_assignment("tenant", next, remote).is_err());
            for wrong in [
                format!("managed_status = true\n{pin}"),
                format!("genesis_status = true\n{pin}"),
                format!("loopback_address = \"127.0.0.1:3210\"\n{pin}"),
                pin.replace(".onion:443", ".onion:0"),
                pin.replace("owner_epoch = 41", "owner_epoch = 42"),
                pin.replace("generation = 1", "generation = 2"),
                pin.replace("\"chat\"", "\"missing\""),
                pin.replace("\"two\"", "\"chat\""),
            ] {
                write(remote, PIN, &wrong)?;
                let selection = recover(remote, 43, &wrong)?;
                assert!(
                    selection
                        .prepare_assignment("tenant", next, remote)
                        .is_err()
                );
            }
            write(remote, PIN, &pin)?;
            write(
                remote,
                "node-devices.conf",
                "hub|device|tenant|owner|active|hub\n",
            )?;
            assert!(selected.prepare_assignment("tenant", next, remote).is_err());
            previous_pin(remote)?;
            let other = "44".repeat(ML_DSA_65_PUBLIC_KEY_LEN);
            write(remote, "node-peers.conf", &format!("hub|{other}\n"))?;
            assert!(selected.prepare_assignment("tenant", next, remote).is_err());
            let directory = OwnerDirectory::open(&initial.owner_directory).map_err(ctx("open"))?;
            assert_eq!(
                directory
                    .current("tenant", "chat")
                    .map_err(ctx("current"))?,
                Some(first)
            );
            Ok(())
        }
    }
}

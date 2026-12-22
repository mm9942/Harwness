//! Separate default circuit groups by service and use fresh groups for retries.

use std::fmt;

use arti_client::StreamPrefs;
use arti_client::config::BoolOrAuto;
use arti_client::isolation::IsolationHelper;

use crate::{IsolationScope, OnionLocator};

#[derive(Clone, PartialEq, Eq)]
struct ServiceIsolation(OnionLocator, IsolationScope);

impl fmt::Debug for ServiceIsolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServiceIsolation(..)")
    }
}

impl IsolationHelper for ServiceIsolation {
    fn compatible_same_type(&self, other: &Self) -> bool {
        self == other
    }

    fn join_same_type(&self, other: &Self) -> Option<Self> {
        (self == other).then(|| self.clone())
    }
}

pub(super) fn owner_status_scope() -> Result<IsolationScope, crate::OnionError> {
    IsolationScope::from_label(b"harw.owner-status.observe")
}

pub(super) fn preferences(
    locator: &OnionLocator,
    scope: IsolationScope,
    fresh: bool,
) -> StreamPrefs {
    let mut prefs = StreamPrefs::new();
    prefs.connect_to_onion_services(BoolOrAuto::Explicit(true));
    if fresh {
        // Retain Arti's guard state while bypassing the previous circuit group.
        prefs.new_isolation_group();
    } else {
        prefs.set_isolation(ServiceIsolation(locator.clone(), scope));
    }
    prefs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_status_circuit_is_isolated_from_chat_at_the_same_locator()
    -> Result<(), crate::OnionError> {
        let locator: OnionLocator =
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?;
        let chat = ServiceIsolation(locator.clone(), IsolationScope::SESSION);
        let status = ServiceIsolation(locator.clone(), owner_status_scope()?);
        let next_status = ServiceIsolation(locator, owner_status_scope()?);
        let other_locator =
            "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443".parse()?;
        let hub = ServiceIsolation(other_locator, owner_status_scope()?);
        assert!(status.compatible_same_type(&next_status));
        assert!(chat.join_same_type(&status).is_none());
        assert!(status.join_same_type(&hub).is_none());
        Ok(())
    }

    #[test]
    fn custom_groups_do_not_join_compatibility_groups_or_other_targets()
    -> Result<(), crate::OnionError> {
        let address = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion";
        let target = OnionLocator::new(address, 443)?;
        let other_port = OnionLocator::new(address, 8443)?;
        let label = IsolationScope::from_label(b"internal/peer-control")?;
        let custom = ServiceIsolation(target.clone(), label);
        assert!(custom.compatible_same_type(&ServiceIsolation(target.clone(), label)));
        assert!(!custom.compatible_same_type(&ServiceIsolation(other_port, label)));
        for reserved in [
            IsolationScope::SESSION,
            IsolationScope::FILES,
            IsolationScope::TERMINAL,
            IsolationScope::OPERATOR_COMMAND,
        ] {
            assert!(
                custom
                    .join_same_type(&ServiceIsolation(target.clone(), reserved))
                    .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn assistant_circuit_is_isolated_at_the_same_locator() -> Result<(), crate::OnionError> {
        let locator: OnionLocator =
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?;
        let assistant = ServiceIsolation(locator.clone(), IsolationScope::ASSISTANT);
        for separate in [
            IsolationScope::SESSION,
            IsolationScope::FILES,
            IsolationScope::TERMINAL,
            IsolationScope::OPERATOR_COMMAND,
            IsolationScope::DOD,
            owner_status_scope()?,
        ] {
            assert!(
                assistant
                    .join_same_type(&ServiceIsolation(locator.clone(), separate))
                    .is_none()
            );
        }
        assert!(assistant.join_same_type(&assistant).is_some());
        Ok(())
    }

    #[test]
    fn files_chat_and_terminal_use_separate_groups_for_the_same_service()
    -> Result<(), crate::OnionError> {
        let locator: OnionLocator =
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?;
        let chat = ServiceIsolation(locator.clone(), IsolationScope::SESSION);
        let files = ServiceIsolation(locator.clone(), IsolationScope::FILES);
        let terminal = ServiceIsolation(locator.clone(), IsolationScope::TERMINAL);
        let command = ServiceIsolation(locator, IsolationScope::OPERATOR_COMMAND);
        assert!(files.compatible_same_type(&files));
        assert!(!chat.compatible_same_type(&files));
        assert!(files.join_same_type(&chat).is_none());
        assert!(!files.compatible_same_type(&terminal));
        assert!(!chat.compatible_same_type(&terminal));
        assert!(terminal.join_same_type(&terminal).is_some());
        assert!(!command.compatible_same_type(&chat));
        assert!(!command.compatible_same_type(&files));
        assert!(!command.compatible_same_type(&terminal));
        Ok(())
    }
}

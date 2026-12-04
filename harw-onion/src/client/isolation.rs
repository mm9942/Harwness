//! Separate default circuit groups by service and use fresh groups for retries.

use std::fmt;

use arti_client::StreamPrefs;
use arti_client::config::BoolOrAuto;
use arti_client::isolation::IsolationHelper;

use crate::{IsolationScope, OnionLocator};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    Session,
    Files,
    AgentTools,
    Terminal,
    OperatorCommand,
    Dod,
    Scoped(IsolationScope),
}

impl Purpose {
    pub(super) fn from_scope(scope: IsolationScope) -> Self {
        if scope == IsolationScope::SESSION {
            Self::Session
        } else if scope == IsolationScope::FILES {
            Self::Files
        } else {
            Self::Scoped(scope)
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ServiceIsolation(OnionLocator, Purpose);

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

pub(super) fn preferences(locator: &OnionLocator, purpose: Purpose, fresh: bool) -> StreamPrefs {
    let mut prefs = StreamPrefs::new();
    prefs.connect_to_onion_services(BoolOrAuto::Explicit(true));
    if fresh {
        // Retain Arti's guard state while bypassing the previous circuit group.
        prefs.new_isolation_group();
    } else {
        prefs.set_isolation(ServiceIsolation(locator.clone(), purpose));
    }
    prefs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_channels_use_separate_groups_for_the_same_service() -> Result<(), crate::OnionError> {
        let locator: OnionLocator =
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?;
        let chat = ServiceIsolation(locator.clone(), Purpose::Session);
        let files = ServiceIsolation(locator.clone(), Purpose::Files);
        let terminal = ServiceIsolation(locator.clone(), Purpose::Terminal);
        let dod = ServiceIsolation(locator.clone(), Purpose::Dod);
        let command = ServiceIsolation(locator, Purpose::OperatorCommand);
        assert!(files.compatible_same_type(&files));
        assert!(!chat.compatible_same_type(&files));
        assert!(files.join_same_type(&chat).is_none());
        assert!(!files.compatible_same_type(&terminal));
        assert!(!chat.compatible_same_type(&terminal));
        assert!(terminal.join_same_type(&terminal).is_some());
        assert!(dod.join_same_type(&dod).is_some());
        assert!(!dod.compatible_same_type(&chat));
        assert!(!dod.compatible_same_type(&files));
        assert!(!dod.compatible_same_type(&terminal));
        assert!(command.join_same_type(&command).is_some());
        for other in [&chat, &files, &terminal, &dod] {
            assert!(!command.compatible_same_type(other));
        }
        Ok(())
    }
}

//! Inventory of local operator entry points, independent of model tools.
//! Reading this list never authorizes or reserves work, creates a grant,
//! changes the Persona, or contacts a provider.

use std::{collections::BTreeMap, num::NonZeroU64, path::Path};

use harw_authority::Permission;

use harw_runtime::uia_capabilities::Capability;
use harw_session_host::{HostError, uia_grants::PersonalUiaGrantState};
use harw_types::{DeviceId, PermissionTier};
use serde::Serialize;

use super::Target;
use crate::{
    personal_uia_cycle, personal_uia_grant::active_device, personal_uia_lifecycle,
    personal_uia_outreach, personal_uia_persona::learning, personal_uia_workbench,
};

#[derive(Serialize)]
pub(super) struct WorkPolicy {
    approval: &'static str,
    egress: &'static str,
    /// Absent permission metadata never grants unrestricted access.
    registry_permission: BTreeMap<String, Option<Permission>>,
    /// Complete policy. The legacy single field above cannot authorize use.
    requirements: BTreeMap<String, harw_registry_defaults::authority::ToolNeeds>,
}

pub(super) fn work_policy(capabilities: &[Capability]) -> WorkPolicy {
    let registry_permission: BTreeMap<String, Option<Permission>> = capabilities
        .iter()
        .filter_map(|row| match row {
            Capability::Direct { tool } | Capability::Delegated { tool } => Some((
                tool.canonical_name.clone(),
                harw_registry_defaults::authority::tool_permission(&tool.canonical_name),
            )),
            _ => None,
        })
        .collect();
    let requirements = registry_permission.keys().map(String::as_str)
        .chain(harw_registry_defaults::capability_catalog::UNBOUND_SURFACES.iter().copied())
        .map(|name| (name.to_owned(), harw_registry_defaults::authority::tool_needs(name)))
        .collect();
    WorkPolicy {
        requirements,
        approval: "always_ask",
        egress: "executor_and_current_sandbox",
        registry_permission,
    }
}

/// A change is always checked by its command's actual admission. Neither
/// this report nor a model's description can satisfy a confirmation.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Access {
    ReadOnly,
    CheckAtUse,
    NeedsReview,
    NeedsReceipt,
    NeedsRuleAssignment,
    NeedsNotebook,
    NeedsWorkSession,
    NoCurrentGrant,
    NoDeviceApproval,
    NeedsActiveInstance,
    NoLiveEpoch,
    Unavailable,
}

#[derive(Serialize)]
struct Route {
    command: &'static str,
    status: Access,
}

#[derive(Serialize)]
pub(super) struct Operations {
    device: DeviceId,
    membership_revision: u64,
    coordinator_epoch: Option<NonZeroU64>,
    send_grant_revision: Option<NonZeroU64>,
    routes: Vec<Route>,
}

#[derive(PartialEq, Eq)]
struct Authority {
    epoch: Option<NonZeroU64>,
    owner: bool,
    approval: bool,
    local_writer: bool,
    active: bool,
    send: Option<PersonalUiaGrantState>,
}

impl Authority {
    fn current(home: &Path, target: &Target) -> Result<Self, HostError> {
        let epoch = target
            .with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
                if !record.lifecycle.visible_at(epoch) {
                    return Err(HostError::Revoked);
                }
                Ok(epoch)
            })
            .ok();
        target.with_current_work_directory(|_, record| {
            if !personal_uia_lifecycle::hosted_here(home, record)
                || harw_home::active_profile_name(home) != target.profile_name()
                || record.lifecycle.minimum_epoch.is_some() && epoch.is_none()
            {
                return Err(HostError::Revoked);
            }
            let device = active_device(target.remote_dir(), target.member())?;
            let owner = device.tier == PermissionTier::Owner;
            Ok(Self {
                epoch,
                owner,
                approval: owner && device.approve_optin,
                local_writer: personal_uia_cycle::require_local_writer(target).is_ok(),
                active: record.is_active(),
                send: target.current_send_grant().ok(),
            })
        })
    }

    fn send_access(&self, approval: bool, allowed: Access) -> Access {
        if !self.active {
            Access::NeedsActiveInstance
        } else if self.epoch.is_none() {
            Access::NoLiveEpoch
        } else if self.send.is_none() {
            Access::NoCurrentGrant
        } else if approval && !self.approval {
            Access::NoDeviceApproval
        } else {
            allowed
        }
    }

    fn cycle(&self, prepare: bool) -> Access {
        if !self.local_writer {
            return Access::Unavailable;
        }
        let allowed = if prepare
            && !self.send.as_ref().is_some_and(|grant| {
                harw_session_host::uia_grants::permits_personal_cycle(&grant.capabilities)
            }) {
            Access::NoCurrentGrant
        } else {
            Access::NeedsReceipt
        };
        self.send_access(prepare, allowed)
    }
}

impl Operations {
    pub(super) fn summary(&self) -> impl Iterator<Item = String> + '_ {
        self.routes.iter().map(|route| {
            let status = match route.status {
                Access::ReadOnly => "read only",
                Access::CheckAtUse => "checked on use",
                Access::NeedsReview => "explicit review",
                Access::NeedsReceipt => "requires exact evidence and review",
                Access::NeedsRuleAssignment => "requires a separate rule assignment",
                Access::NeedsNotebook => "requires notebook enrollment",
                Access::NeedsWorkSession => "inspect with --purpose work",
                Access::NoCurrentGrant => "no current grant",
                Access::NoDeviceApproval => "requires Owner approval on this device",
                Access::NeedsActiveInstance => "requires an active instance",
                Access::NoLiveEpoch => "no verified coordinator epoch",
                Access::Unavailable => "unavailable",
            };
            format!("{} · {status}", route.command)
        })
    }
}

pub(super) fn inventory(
    home: &Path,
    target: &Target,
    mounted: bool,
) -> Result<Operations, HostError> {
    use Access::*;
    let before = Authority::current(home, target)?;
    let notebook = personal_uia_workbench::enabled_for(home, target);
    let controls = personal_uia_outreach::controls_for(target);
    let learning = learning::review_access(home, target);
    let after = Authority::current(home, target)?;
    if before != after {
        return Err(HostError::Revoked);
    }
    let mut routes = Vec::new();
    let mut add = |command, status| routes.push(Route { command, status });
    add("harw uia memory spaces status", ReadOnly);
    add(
        "harw uia lifecycle status",
        if before.epoch.is_none() {
            NoLiveEpoch
        } else if before.owner {
            ReadOnly
        } else {
            NoDeviceApproval
        },
    );
    add(
        "harw uia outreach status",
        match controls {
            Ok(true) => ReadOnly,
            Ok(false) => NoDeviceApproval,
            Err(_) => Unavailable,
        },
    );
    let notebook_read = match notebook {
        Ok(true) => ReadOnly,
        Ok(false) => NeedsNotebook,
        Err(_) => Unavailable,
    };
    add(
        "harw uia notebook list",
        before.send_access(true, notebook_read),
    );
    for command in [
        "harw uia notebook diagnose inspect",
        "harw uia notebook diagnose requester allow",
        "harw uia notebook diagnose requester approve-capture",
        "harw uia notebook anniversary",
        "harw uia notebook research",
    ] {
        add(
            command,
            before.send_access(
                true,
                if notebook_read == ReadOnly {
                    NeedsReview
                } else {
                    notebook_read
                },
            ),
        );
    }
    add(
        "harw setup plan --step check-device",
        before.send_access(true, NeedsReview),
    );
    for command in [
        "harw uia notebook research --source",
        "harw setup plan --step handoff",
    ] {
        add(
            command,
            before.send_access(
                true,
                if notebook_read == ReadOnly {
                    NeedsReceipt
                } else {
                    notebook_read
                },
            ),
        );
    }
    // Local profile selection uses the setup journal and fresh operator
    // confirmation. The conversation grant cannot authorize a profile edit.
    add("harw setup status", ReadOnly);
    add("harw setup plan --step select-uia", NeedsReview);
    add(
        "harw setup plan --step select-uia --expect-proposal",
        NeedsReceipt,
    );
    add("harw setup plan --step restore-selection", NeedsReceipt);
    add(
        "harw uia persona show",
        if learning.as_ref().is_ok_and(|r| r.persona) {
            ReadOnly
        } else {
            Unavailable
        },
    );
    add(
        "harw uia persona learning status",
        if learning.as_ref().is_ok_and(|r| r.controls) {
            ReadOnly
        } else if before.epoch.is_none() {
            NoLiveEpoch
        } else {
            Unavailable
        },
    );
    for (command, allowed, model) in [
        (
            "harw uia persona learning observe",
            learning.as_ref().is_ok_and(|r| r.messages),
            false,
        ),
        (
            "harw uia persona learning evaluate",
            learning.as_ref().is_ok_and(|r| r.work),
            false,
        ),
        (
            "harw uia persona learning evaluate --use-model",
            learning.as_ref().is_ok_and(|r| r.model),
            true,
        ),
    ] {
        add(
            command,
            before.send_access(
                model,
                if allowed {
                    NeedsReceipt
                } else if learning.is_err() {
                    Unavailable
                } else {
                    NoCurrentGrant
                },
            ),
        );
    }
    add("harw uia cycle-personal submit", before.cycle(false));
    add(
        "harw uia cycle-personal prepare-for-device",
        before.cycle(true),
    );
    add(
        "harw uia work",
        if !before.active {
            NeedsActiveInstance
        } else if mounted {
            CheckAtUse
        } else {
            NeedsWorkSession
        },
    );
    add(
        "harw dod assistant show",
        if before.owner {
            NeedsRuleAssignment
        } else {
            NoDeviceApproval
        },
    );
    Ok(Operations {
        device: target.member().device.clone(),
        membership_revision: target.member().issued_revision,
        coordinator_epoch: before.epoch,
        send_grant_revision: before.send.map(|grant| grant.revision),
        routes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantCapability;
    use harw_types::NodeId;
    use jiff::Timestamp;
    #[test]
    fn exact_grant_does_not_authorize_unrelated_actions_or_a_paused_instance()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut authority = Authority {
            epoch: Some(NonZeroU64::MIN),
            owner: true,
            approval: false,
            local_writer: true,
            active: true,
            send: None,
        };
        assert!(authority.cycle(false) == Access::NoCurrentGrant);
        authority.send = Some(PersonalUiaGrantState {
            node: NodeId::try_from_str("device")?,
            key_fingerprint: [7; 32],
            membership_revision: 1,
            revision: NonZeroU64::MIN,
            expires_at: Timestamp::MAX,
            capabilities: vec![
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
            revoked: false,
        });
        assert!(authority.cycle(false) == Access::NeedsReceipt);
        assert!(authority.cycle(true) == Access::NoDeviceApproval);
        authority.approval = true;
        assert!(authority.cycle(true) == Access::NoCurrentGrant);
        authority.active = false;
        assert!(authority.cycle(false) == Access::NeedsActiveInstance);
        authority.active = true;
        authority.epoch = None;
        assert!(authority.cycle(false) == Access::NoLiveEpoch);
        Ok(())
    }
}

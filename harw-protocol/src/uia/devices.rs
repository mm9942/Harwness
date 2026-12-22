//! Devices of the owner that may use one assistant, and their exact rights.
//! This kind lists devices and revokes a grant. Rights are given only through
//! the separate access request, and an owner device keeps them until they are
//! revoked. No key, address or credential crosses this API.

use std::{collections::HashSet, num::NonZeroU64};

use harw_types::{DeviceId, NodeId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    notices::{cursor, label, lower_hex, page, unique},
    scope_id,
};

pub const ASSISTANT_DEVICES_PAGE: u8 = 16;

/// Separate from `AssistantCapability`, whose v1 replies stay unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDeviceRight {
    Discover,
    ReadConversation,
    SendMessage,
    Configure,
    ObserveActivity,
    DelegateTasks,
    ReadPersonaRevision,
    ManageLifecycle,
    CancelTasks,
    SteerTasks,
    AnswerApprovals,
    /// Granted only on the coordinator.
    ManageDevices,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDeviceState {
    /// Enrolled for this owner, but without a grant for this assistant.
    Missing,
    Active,
    Expired,
    Revoked,
    /// The grant names an earlier key or membership of the device.
    Stale,
    /// Valid until revoked, but at rest because the device is not an owner
    /// device now.
    Dormant,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDeviceRow {
    pub device: DeviceId,
    pub node: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The beginning of the key fingerprint, for comparison by a person.
    pub fingerprint: String,
    pub state: AssistantDeviceState,
    pub rights: Vec<AssistantDeviceRight>,
    /// None means the device never had a grant or its revision is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_revision: Option<NonZeroU64>,
    /// None on an active grant means until it is revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<Timestamp>,
    /// The device that asks.
    pub current: bool,
    pub can_revoke: bool,
}

impl AssistantDeviceRow {
    fn valid(&self, can_manage: bool, checked_at: Timestamp) -> bool {
        let revocable = matches!(
            self.state,
            AssistantDeviceState::Active | AssistantDeviceState::Dormant
        );
        let grant = match self.state {
            AssistantDeviceState::Active => {
                !self.rights.is_empty()
                    && self.grant_revision.is_some()
                    && self.expires_at.is_none_or(|time| time > checked_at)
            }
            AssistantDeviceState::Missing => {
                self.rights.is_empty() && self.grant_revision.is_none() && self.expires_at.is_none()
            }
            AssistantDeviceState::Dormant => {
                self.rights.is_empty() && self.grant_revision.is_some() && self.expires_at.is_none()
            }
            AssistantDeviceState::Expired
            | AssistantDeviceState::Revoked
            | AssistantDeviceState::Stale => self.rights.is_empty(),
        };
        grant
            && scope_id(self.device.as_str())
            && scope_id(self.node.as_str())
            && self.label.as_deref().is_none_or(label)
            && (8..=16).contains(&self.fingerprint.len())
            && lower_hex(&self.fingerprint)
            && unique(&self.rights)
            && self.changed_at.is_none_or(|time| time <= checked_at)
            && (!self.can_revoke || (can_manage && revocable))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDevicesAction {
    Page {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        limit: u8,
    },
    /// Takes effect before the next delivery. It only narrows rights, so it
    /// needs no preview.
    Revoke {
        device: DeviceId,
        expected: NonZeroU64,
    },
}

impl AssistantDevicesAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Revoke { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDevicesRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    /// The grant of the asking device.
    pub grant_revision: NonZeroU64,
    pub action: AssistantDevicesAction,
}

impl AssistantDevicesRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantDevicesAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Page { after, limit } => {
                (1..=ASSISTANT_DEVICES_PAGE).contains(limit) && after.as_deref().is_none_or(cursor)
            }
            Revoke { device, expected } => scope_id(device.as_str()) && expected.get() < u64::MAX,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDevicesResult {
    Page {
        rows: Vec<AssistantDeviceRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
    Revoked {
        device: DeviceId,
        revision: NonZeroU64,
    },
    /// The grant changed in the meantime. Nothing was changed.
    Conflict,
    Protected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDevicesReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    /// This device holds the separately granted management right.
    pub can_manage: bool,
    pub result: AssistantDevicesResult,
}

impl AssistantDevicesReply {
    pub fn validate_for(&self, request: &AssistantDevicesRequest) -> Result<(), UiaProtocolError> {
        use AssistantDevicesAction as A;
        use AssistantDevicesResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (A::Page { after, limit }, R::Page { rows, next }) => {
                let mut devices = HashSet::new();
                page(
                    rows.len(),
                    usize::from(*limit),
                    after.as_deref(),
                    next.as_deref(),
                ) && rows.iter().all(|row| {
                    row.valid(self.can_manage, self.checked_at)
                        && devices.insert(row.device.as_str())
                }) && rows.iter().filter(|row| row.current).count() <= 1
            }
            (
                A::Revoke { device, expected },
                R::Revoked {
                    device: found,
                    revision,
                },
            ) => self.can_manage && found == device && revision > expected,
            (A::Revoke { .. }, R::Conflict | R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::notices::fixture::{
        TestResult, at, bindings, fits, request, round, strict, wide,
    };
    use serde_json::{Value, json};

    const HOUR: i64 = 60 * 60;

    fn select(action: AssistantDevicesAction) -> TestResult<AssistantDevicesRequest> {
        Ok(serde_json::from_value(request(None, &action))?)
    }

    fn list() -> AssistantDevicesAction {
        AssistantDevicesAction::Page {
            after: None,
            limit: ASSISTANT_DEVICES_PAGE,
        }
    }

    fn rights() -> Vec<AssistantDeviceRight> {
        vec![
            AssistantDeviceRight::Discover,
            AssistantDeviceRight::ReadConversation,
        ]
    }

    fn row(device: &str) -> TestResult<AssistantDeviceRow> {
        Ok(AssistantDeviceRow {
            device: device.try_into()?,
            node: "host".try_into()?,
            label: Some("Tablet".into()),
            fingerprint: "ab12cd34".into(),
            state: AssistantDeviceState::Active,
            rights: rights(),
            grant_revision: NonZeroU64::new(4),
            expires_at: Some(at(HOUR)?),
            changed_at: Some(at(50)?),
            current: false,
            can_revoke: true,
        })
    }

    fn reply(
        request: &AssistantDevicesRequest,
        result: AssistantDevicesResult,
    ) -> TestResult<AssistantDevicesReply> {
        Ok(AssistantDevicesReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at: at(100)?,
            expires_at: at(48 * HOUR)?,
            can_manage: true,
            result,
        })
    }

    #[test]
    fn a_page_shows_rights_only_for_active_grants() -> TestResult {
        let request = select(list())?;
        let shown = |rows| reply(&request, AssistantDevicesResult::Page { rows, next: None });
        let answer = shown(vec![row("tablet")?])?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action"])?;
        strict(&answer, &["", "/result", "/result/rows/0"])?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantDevicesReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;
        let mut unmanaged = answer;
        unmanaged.can_manage = false;
        assert!(unmanaged.validate_for(&request).is_err());

        let mut revoked = row("tablet")?;
        revoked.state = AssistantDeviceState::Revoked;
        revoked.can_revoke = false;
        let refused = shown(vec![revoked.clone()])?;
        assert!(refused.validate_for(&request).is_err());
        revoked.rights.clear();
        shown(vec![revoked])?.validate_for(&request)?;
        let mut own = row("tablet")?;
        own.current = true;
        shown(vec![own.clone()])?.validate_for(&request)?;
        let mut second = own.clone();
        second.device = "phone".try_into()?;
        let refused = shown(vec![own, second])?;
        assert!(refused.validate_for(&request).is_err());
        let twice = shown(vec![row("tablet")?, row("tablet")?])?;
        assert!(twice.validate_for(&request).is_err());
        let mut lasting = row("tablet")?;
        lasting.expires_at = None;
        shown(vec![lasting.clone()])?.validate_for(&request)?;

        lasting.state = AssistantDeviceState::Dormant;
        assert_eq!(serde_json::to_value(lasting.state)?, "dormant");
        assert!(
            shown(vec![lasting.clone()])?
                .validate_for(&request)
                .is_err()
        );
        lasting.rights.clear();
        shown(vec![lasting.clone()])?.validate_for(&request)?;
        let mut unknown = lasting.clone();
        unknown.grant_revision = None;
        assert!(shown(vec![unknown])?.validate_for(&request).is_err());
        lasting.expires_at = Some(at(HOUR)?);
        assert!(shown(vec![lasting])?.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn this_kind_cannot_give_rights() -> TestResult {
        let grant = json!({
            "device": "tablet", "expected": 3,
            "rights": ["discover", "read_conversation"],
            "expires_at": at(HOUR)?
        });
        for action in [
            json!({"kind": "preview_grant", "grant": grant}),
            json!({
                "kind": "apply_grant", "grant": grant,
                "review": "cd".repeat(32), "review_until": at(150)?,
                "step_up": {"stepup_id": "ab".repeat(16), "hash": "ef".repeat(32)}
            }),
        ] {
            assert!(
                serde_json::from_value::<AssistantDevicesRequest>(request(None, &action)).is_err()
            );
        }
        let revoke = json!({"kind": "revoke", "device": "tablet", "expected": 3});
        serde_json::from_value::<AssistantDevicesRequest>(request(None, &revoke))?.validate()?;
        Ok(())
    }

    #[test]
    fn a_revocation_confirms_the_same_device() -> TestResult {
        let request = select(AssistantDevicesAction::Revoke {
            device: "tablet".try_into()?,
            expected: NonZeroU64::MIN,
        })?;
        assert!(request.action.writes());
        for (device, revision, valid) in [
            ("tablet", 2, true),
            ("tablet", 1, false),
            ("phone", 2, false),
        ] {
            let result = AssistantDevicesResult::Revoked {
                device: device.try_into()?,
                revision: NonZeroU64::new(revision).ok_or("revision")?,
            };
            let answer = reply(&request, result)?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid);
        }
        let page = select(list())?;
        reply(&request, AssistantDevicesResult::Conflict)?.validate_for(&request)?;
        let answer = reply(&page, AssistantDevicesResult::Conflict)?;
        assert!(answer.validate_for(&page).is_err());
        Ok(())
    }

    #[test]
    fn a_full_escaped_page_fits_one_message() -> TestResult {
        use AssistantDeviceRight::*;
        let request: AssistantDevicesRequest =
            serde_json::from_value(wide(request(None, &list())))?;
        let mut rows = Vec::new();
        for index in 0..ASSISTANT_DEVICES_PAGE {
            let mut full = row(&format!("{}{index:0>2}", "\"".repeat(190)))?;
            full.node = "\"".repeat(192).as_str().try_into()?;
            full.label = Some("\"".repeat(256));
            full.fingerprint = "ab".repeat(8);
            full.rights = vec![
                Discover,
                ReadConversation,
                SendMessage,
                Configure,
                ObserveActivity,
                DelegateTasks,
                ReadPersonaRevision,
                ManageLifecycle,
                CancelTasks,
                SteerTasks,
                AnswerApprovals,
                ManageDevices,
            ];
            full.grant_revision = Some(NonZeroU64::MAX);
            rows.push(full);
        }
        let answer = reply(
            &request,
            AssistantDevicesResult::Page {
                rows,
                next: Some("n".repeat(256)),
            },
        )?;
        answer.validate_for(&request)?;
        fits(&answer)
    }
}

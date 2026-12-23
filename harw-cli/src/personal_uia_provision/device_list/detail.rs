//! Exact local instance view. Do not serialize catalog records or device grant rows.

use std::num::NonZeroU64;

use super::{
    AssistantCapability, AssistantInstanceId, DeviceSetup, Grant, Instance, PersonalUiaGrantState,
    PersonalUiaRecord, Serialize,
};
use crate::personal_uia_grant::{GrantTerm, capability_labels, exact_delegate_capabilities};

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ModelBinding {
    Unconfigured,
    Fixed,
    FollowProfile,
    DeviceChoices,
}

#[derive(Serialize)]
pub(super) struct Details {
    model_binding: ModelBinding,
    config_revision: NonZeroU64,
    grant: Option<GrantDetails>,
}

impl Details {
    pub(super) fn new(
        record: &PersonalUiaRecord,
        grant: Option<&PersonalUiaGrantState>,
        status: &Grant,
        delegate_owner: bool,
    ) -> Self {
        let model_binding = if record
            .profile_policy
            .as_ref()
            .is_some_and(|p| p.device_choices.is_some())
        {
            ModelBinding::DeviceChoices
        } else if record.profile_policy.is_some() {
            ModelBinding::FollowProfile
        } else if record.model_route.is_some() {
            ModelBinding::Fixed
        } else {
            ModelBinding::Unconfigured
        };
        Self {
            model_binding,
            config_revision: record.config_revision,
            grant: GrantDetails::for_binding(grant, status, delegate_owner),
        }
    }
}

#[derive(Serialize)]
pub(super) struct GrantDetails {
    revision: NonZeroU64,
    #[serde(flatten)]
    term: GrantTerm,
    permissions: Vec<AssistantCapability>,
}

impl GrantDetails {
    pub(super) fn for_binding(
        row: Option<&PersonalUiaGrantState>,
        status: &Grant,
        delegate_owner: bool,
    ) -> Option<Self> {
        use AssistantCapability::{Discover, ObserveActivity, ReadConversation, SendMessage};

        let row = row?;
        let mut permissions = match status {
            // A re-enrolled device must not inherit details from its previous binding.
            Grant::Stale => return None,
            Grant::Revoked | Grant::Expired | Grant::OwnerRequired => Vec::new(),
            // The inventory reports missing selection access without Discover.
            // A current row can still grant history or activity independently.
            Grant::Missing | Grant::Selection | Grant::History | Grant::Messages => {
                [Discover, ReadConversation, SendMessage, ObserveActivity]
                    .into_iter()
                    .filter(|permission| row.capabilities.contains(permission))
                    .collect()
            }
        };
        if delegate_owner
            && matches!(status, Grant::Messages)
            && exact_delegate_capabilities(&row.capabilities)
        {
            permissions.push(AssistantCapability::DelegateTasks);
        }
        if delegate_owner
            && matches!(status, Grant::Messages)
            && row.capabilities.contains(&AssistantCapability::Configure)
        {
            permissions.push(AssistantCapability::Configure);
        }
        if delegate_owner
            && permissions.contains(&Discover)
            && row
                .capabilities
                .contains(&AssistantCapability::ManageLifecycle)
        {
            permissions.push(AssistantCapability::ManageLifecycle);
        }
        if permissions.contains(&Discover)
            && row
                .capabilities
                .contains(&AssistantCapability::ReadPersonaRevision)
        {
            permissions.push(AssistantCapability::ReadPersonaRevision);
        }
        if delegate_owner
            && matches!(status, Grant::Messages)
            && row
                .capabilities
                .contains(&AssistantCapability::ManageDevices)
        {
            permissions.push(AssistantCapability::ManageDevices);
        }
        Some(Self {
            revision: row.revision,
            term: GrantTerm::new(Some(row.expires_at)),
            permissions,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct InstanceView<'a> {
    version: u8,
    scope: &'static str,
    device: &'a str,
    runtime_verified: bool,
    #[serde(flatten)]
    entry: &'a Instance,
    #[serde(flatten)]
    details: &'a Details,
}

impl DeviceSetup {
    pub(crate) fn instance(&self, id: &AssistantInstanceId) -> Result<InstanceView<'_>, String> {
        if self
            .missing_catalog_instances
            .iter()
            .any(|key| key == id.as_str())
        {
            return Err("Personal-UIA-Katalogeintrag fehlt. Freigabe ungeprüft.".into());
        }
        let entry = self
            .instances
            .iter()
            .find(|row| row.instance_id == id.as_str())
            .ok_or("Keine passende Personal UIA für die exakte Mitgliedschaft.")?;
        Ok(InstanceView {
            version: 1,
            scope: "local_personal_uia_instance",
            device: &self.device,
            runtime_verified: false,
            entry,
            details: &entry.details,
        })
    }
}

impl InstanceView<'_> {
    pub(crate) fn text(&self) -> String {
        let model = match self.details.model_binding {
            ModelBinding::Unconfigured => "fehlt (configure-personal-model)",
            ModelBinding::Fixed => "fest",
            ModelBinding::FollowProfile => "folgt dem Profil",
            ModelBinding::DeviceChoices => "bestätigte Geräteauswahl",
        };
        let current = if self.entry.definition_current {
            "aktuell"
        } else {
            "fehlt oder wurde geändert"
        };
        let mut lines = vec![
            format!(
                "Lokale Einrichtung für Gerät {} (Verbindung ungeprüft)",
                self.device.escape_default()
            ),
            format!("Instanz {}", self.entry.instance_id.escape_default()),
            format!("Gespeicherter Zustand {}", self.entry.lifecycle),
            format!(
                "Definition {} ({current})",
                self.entry.definition_id.escape_default()
            ),
            format!(
                "Modellbindung {model} (Konfigurationsrevision {})",
                self.details.config_revision
            ),
        ];
        if let Some(grant) = &self.details.grant {
            if grant.permissions.is_empty() {
                lines.push(self.entry.device_grant.label().to_owned());
            } else {
                lines.push(format!(
                    "Gespeicherte Rechte für {}",
                    capability_labels(&grant.permissions)
                ));
            }
            let revision = format!("Freigaberevision {}", grant.revision);
            lines.push(match grant.term.label() {
                Some(label) if !matches!(self.entry.device_grant, Grant::Revoked) => {
                    format!("{revision} · {label}")
                }
                _ => revision,
            });
        } else {
            lines.push(self.entry.device_grant.label().to_owned());
        }
        lines.join("\n")
    }
}

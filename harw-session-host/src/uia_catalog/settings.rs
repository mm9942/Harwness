//! Model menus are part of the existing catalog CAS, never browser state.
//! Only the active index and corresponding concrete route can change.

use std::num::NonZeroU64;

use harw_protocol::uia::{
    AssistantModelChoice, AssistantSettingsReply, AssistantSettingsRequest,
    MAX_ASSISTANT_MODEL_CHOICES,
};
use harw_types::{ContentDigest, ModelId, ProviderId, ReasoningEffort};
use serde::{Deserialize, Serialize};

use super::{
    PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaProfilePolicy, PersonalUiaRecord,
};
use crate::HostError;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonalUiaDeviceChoices {
    /// Changes on every new local menu approval, including a restoration.
    pub approved_revision: NonZeroU64,
    pub approved: Vec<AssistantModelChoice>,
    pub selected: u8,
}

impl PersonalUiaDeviceChoices {
    #[must_use]
    pub fn current(&self) -> Option<&AssistantModelChoice> {
        self.approved.get(usize::from(self.selected))
    }

    pub(super) fn validates(
        &self,
        policy: &PersonalUiaProfilePolicy,
        route: &PersonalUiaModelRoute,
    ) -> bool {
        (1..=MAX_ASSISTANT_MODEL_CHOICES).contains(&self.approved.len())
            && self.current().is_some_and(|choice| {
                choice.provider == route.provider.as_str() && choice.model == route.model.as_str()
            })
            && self.approved.iter().enumerate().all(|(index, choice)| {
                choice.validate().is_ok()
                    && !self.approved[..index].contains(choice)
                    && ProviderId::try_from_str(choice.provider.as_str()).is_ok()
                    && ModelId::try_from_str(choice.model.as_str()).is_ok()
                    && policy.destinations.contains_key(&choice.provider)
            })
    }
}

impl PersonalUiaRecord {
    /// Policy equality for a mounted watcher. A new menu, provider pin or
    /// membership always needs a new mount. Changing only the index does not.
    #[must_use]
    pub fn same_route_authority(&self, mounted: &Self) -> bool {
        self.route_authority() == mounted.route_authority()
    }

    fn route_authority(&self) -> Option<PersonalUiaProfilePolicy> {
        let mut policy = self.profile_policy.clone()?;
        if let Some(menu) = &mut policy.device_choices {
            menu.selected = 0;
        }
        Some(policy)
    }

    /// The argument to the existing isolated root composer, never a global
    /// provider setting or a separate grant to change worker budgets.
    #[must_use]
    pub fn device_effort(&self) -> Option<ReasoningEffort> {
        self.profile_policy
            .as_ref()?
            .device_choices
            .as_ref()?
            .current()?
            .effort
            .as_deref()?
            .parse()
            .ok()
    }

    /// Bind one reviewed device permission to the exact definition, canonical
    /// transcript, coordinator and immutable owner-approved menu. Without a
    /// menu the right is only a view of the model. It is bound to the fixed
    /// route or to the followed policy, so pause, resume and a followed model
    /// change keep it.
    pub(crate) fn settings_scope(&self) -> Result<ContentDigest, HostError> {
        let authority = self.route_authority();
        let fixed_route = authority
            .is_none()
            .then_some(self.model_route.as_ref())
            .flatten();
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.device-settings/v1",
            &self.instance,
            &self.coordinator_node,
            self.coordinator_key,
            &self.definition,
            &self.canonical_session,
            authority,
            fixed_route,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(ContentDigest::of(&bytes))
    }

    /// Prepare an exact response before exposing any effect. The locked
    /// compare-and-set below re-reads this whole record before publication.
    pub(crate) fn prepare_settings(
        &self,
        request: &AssistantSettingsRequest,
        grant_revision: NonZeroU64,
    ) -> Result<(Self, AssistantSettingsReply), HostError> {
        if !self.is_active()
            || self.instance != request.instance.key
            || self.coordinator_node != request.instance.coordinator.node
            || self.coordinator_key != request.instance.coordinator.key_fingerprint
            || self.definition != request.definition
            || self.config_revision != request.config_revision
        {
            return Err(HostError::NotFound);
        }
        let mut next = self.clone();
        let menu = next
            .profile_policy
            .as_mut()
            .and_then(|policy| policy.device_choices.as_mut());
        if let Some(change) = &request.change {
            let menu = menu.ok_or(HostError::NotFound)?;
            if change.grant_revision != grant_revision
                || menu.current() == Some(&change.choice)
                || !self.is_active()
            {
                return Err(HostError::Revoked);
            }
            menu.selected = menu
                .approved
                .iter()
                .position(|row| row == &change.choice)
                .and_then(|index| u8::try_from(index).ok())
                .ok_or(HostError::NotFound)?;
            next.model_route = Some(PersonalUiaModelRoute {
                provider: ProviderId::try_from_str(change.choice.provider.as_str())
                    .map_err(|_| HostError::Revoked)?,
                model: ModelId::try_from_str(change.choice.model.as_str())
                    .map_err(|_| HostError::Revoked)?,
            });
            next.config_revision = self
                .config_revision
                .checked_add(1)
                .ok_or(HostError::Revoked)?;
        }
        let reply = AssistantSettingsReply {
            instance: request.instance.clone(),
            definition: next.definition.clone(),
            config_revision: next.config_revision,
            grant_revision,
            current: next.model_route.as_ref().map(|route| AssistantModelChoice {
                provider: route.provider.as_str().to_owned(),
                model: route.model.as_str().to_owned(),
                effort: next.device_effort().map(|effort| effort.to_string()),
            }),
            choices: next
                .profile_policy
                .as_ref()
                .and_then(|p| p.device_choices.as_ref())
                .map_or_else(Vec::new, |menu| menu.approved.clone()),
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if serde_json::to_vec(&reply)
            .map_err(|_| HostError::Revoked)?
            .len()
            > harw_protocol::channel::MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES - 512
        {
            return Err(HostError::Revoked);
        }
        Ok((next, reply))
    }
}

impl PersonalUiaCatalog {
    /// Caller holds membership, grant, carrier and epoch gates. Never upgrade
    /// a shared catalog lock or wait for another writer while holding them.
    pub(crate) fn try_commit_settings(
        &self,
        expected: &PersonalUiaRecord,
        next: &PersonalUiaRecord,
    ) -> Result<(), HostError> {
        let mut allowed = expected.clone();
        let menu = allowed
            .profile_policy
            .as_mut()
            .and_then(|p| p.device_choices.as_mut())
            .ok_or(HostError::Revoked)?;
        let selected = next
            .profile_policy
            .as_ref()
            .and_then(|p| p.device_choices.as_ref())
            .ok_or(HostError::Revoked)?
            .selected;
        if menu.selected == selected || !expected.is_active() || !self.current_turn_route(expected)
        {
            return Err(HostError::Revoked);
        }
        menu.selected = selected;
        allowed.model_route = next.model_route.clone();
        allowed.config_revision = expected
            .config_revision
            .checked_add(1)
            .ok_or(HostError::Revoked)?;
        if &allowed != next {
            return Err(HostError::Revoked);
        }
        self.commit(Some(expected.config_revision), next, Some(expected))
    }
}

#[cfg(test)]
mod tests;

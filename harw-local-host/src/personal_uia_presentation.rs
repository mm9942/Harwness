//! Presentation from the exact locally approved definition and catalog entry.

use std::{num::NonZeroU64, sync::Arc};

use harw_agent_dsl::roles::AgentRoleId;
use harw_protocol::uia::{
    AssistantAvailability, AssistantCapability, AssistantInstanceRef,
    AssistantPersonaRevisionReply, AssistantPersonaRevisionRequest, AssistantPresentationSnapshot,
    is_safe_display_name,
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    AssistantPresentationProvider, HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::ContentDigest;
use jiff::Timestamp;

type Availability =
    dyn Fn(&AssistantInstanceRef, NonZeroU64) -> AssistantAvailability + Send + Sync;
type DisplayName = dyn Fn(&AssistantInstanceRef, &PersonalUiaRecord) -> Result<Option<String>, HostError>
    + Send
    + Sync;

type OwnerPersona = dyn Fn(&AssistantInstanceRef, &PersonalUiaRecord) -> Result<(Option<String>, u64), HostError>
    + Send
    + Sync;

enum OwnerProjection {
    Name(Arc<DisplayName>),
    Persona(Arc<OwnerPersona>),
}

/// A read-only adapter for one trusted, pinned snapshot of the installed UIA
/// definitions. A coordinator reports service availability for the exact
/// instance and configuration revision it has already mounted.
pub struct CatalogPersonalUiaPresentation {
    catalog: Arc<PersonalUiaCatalog>,
    definitions: Arc<ConfigAgents>,
    availability: Arc<Availability>,
    history_available: bool,
    owner: Option<OwnerProjection>,
}

impl CatalogPersonalUiaPresentation {
    #[must_use]
    pub fn new(
        catalog: Arc<PersonalUiaCatalog>,
        definitions: Arc<ConfigAgents>,
        availability: Arc<Availability>,
    ) -> Self {
        Self {
            catalog,
            definitions,
            availability,
            history_available: false,
            owner: None,
        }
    }

    /// Read the confirmed name from the selected coordinator's live Persona.
    #[must_use]
    pub fn with_owner_display_name(
        mut self,
        read: impl Fn(&AssistantInstanceRef, &PersonalUiaRecord) -> Result<Option<String>, HostError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.owner = Some(OwnerProjection::Name(Arc::new(read)));
        self
    }

    /// Read the name override and revision from one confirmed Persona snapshot.
    /// The host authorizes revision reads separately and holds the catalog
    /// binding during such reads. Do not query the catalog from this callback.
    #[must_use]
    pub fn with_owner_persona(
        mut self,
        read: impl Fn(
            &AssistantInstanceRef,
            &PersonalUiaRecord,
        ) -> Result<(Option<String>, u64), HostError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.owner = Some(OwnerProjection::Persona(Arc::new(read)));
        self
    }

    /// Advertise the independently mounted reader subject to the viewer's grant.
    #[must_use]
    pub fn with_history(mut self, available: bool) -> Self {
        self.history_available = available;
        self
    }

    fn installed_uia_matches(&self, record: &PersonalUiaRecord) -> bool {
        self.definitions
            .executable_agents
            .get(&record.definition.id)
            .is_some_and(|executable| {
                executable.role() == AgentRoleId::UserInterface
                    && executable
                        .snapshot_id()
                        .to_string()
                        .parse::<ContentDigest>()
                        .ok()
                        == Some(record.definition.digest)
            })
    }

    fn effective_name(
        &self,
        record: &PersonalUiaRecord,
        approved_name: Option<String>,
    ) -> Option<String> {
        approved_name
            .or_else(|| {
                self.definitions
                    .agent_irs
                    .get(&record.definition.id)
                    .and_then(|definition| definition.name.clone())
            })
            .filter(|name| is_safe_display_name(name))
    }
}

fn same_owner(instance: &AssistantInstanceRef, viewer: &VerifiedUserMembership) -> bool {
    let scope = &instance.key.scope;
    viewer.tenant == scope.tenant && viewer.user_id == scope.user_id
}

impl AssistantPresentationProvider for CatalogPersonalUiaPresentation {
    fn read_presentation(
        &self,
        instance: &AssistantInstanceRef,
        viewer: &VerifiedUserMembership,
        include_history: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
        if !same_owner(instance, viewer) {
            return Ok(None);
        }
        let Some(record) = self.catalog.read_for_coordinator(instance)? else {
            return Ok(None);
        };
        if !self.installed_uia_matches(&record) {
            return Ok(None);
        }
        let approved_name = match &self.owner {
            Some(OwnerProjection::Name(read)) => read(instance, &record)?,
            Some(OwnerProjection::Persona(read)) => read(instance, &record)?.0,
            None => None,
        };
        let Some(display_name) = self.effective_name(&record, approved_name) else {
            return Ok(None);
        };
        let last_verified_unix = u64::try_from(Timestamp::now().as_second())
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| {
                HostError::Storage("personal UIA presentation time unavailable".into())
            })?;
        let availability = if record.is_active() {
            (self.availability)(instance, record.config_revision)
        } else {
            AssistantAvailability::Offline
        };
        let mut capabilities = vec![AssistantCapability::Discover];
        if self.history_available && include_history {
            capabilities.push(AssistantCapability::ReadConversation);
        }
        Ok(Some(AssistantPresentationSnapshot {
            instance: instance.clone(),
            display_name,
            description: None,
            avatar: None,
            definition: record.definition,
            config_revision: record.config_revision,
            availability,
            last_verified_unix,
            capabilities,
            unread_count: None,
        }))
    }

    fn persona_revision_available(&self) -> bool {
        matches!(&self.owner, Some(OwnerProjection::Persona(_)))
    }

    fn read_persona_revision(
        &self,
        request: &AssistantPersonaRevisionRequest,
        record: &PersonalUiaRecord,
        viewer: &VerifiedUserMembership,
    ) -> Result<Option<AssistantPersonaRevisionReply>, HostError> {
        let Some(OwnerProjection::Persona(read)) = &self.owner else {
            return Ok(None);
        };
        // The host has already locked this exact catalog row and checked
        // the live epoch and grant. Never re-enter the catalog here.
        let instance = &request.instance;
        if request.validate().is_err()
            || !same_owner(instance, viewer)
            || record.instance != instance.key
            || record.coordinator_node != instance.coordinator.node
            || record.coordinator_key != instance.coordinator.key_fingerprint
            || record.config_revision != request.config_revision
            || record.definition != request.definition
            || !self.installed_uia_matches(record)
        {
            return Ok(None);
        }
        let (approved_name, persona_revision) = read(instance, record)?;
        let Some(display_name) = self.effective_name(record, approved_name) else {
            return Ok(None);
        };
        let reply = AssistantPersonaRevisionReply {
            instance: instance.clone(),
            config_revision: record.config_revision,
            definition: record.definition.clone(),
            display_name,
            persona_revision,
        };
        Ok(reply.validate_for(request).is_ok().then_some(reply))
    }
}

#[cfg(test)]
mod tests;

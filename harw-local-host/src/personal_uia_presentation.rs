//! Presentation from the exact locally approved definition and catalog entry.

use std::{num::NonZeroU64, sync::Arc};

use harw_agent_dsl::roles::AgentRoleId;
use harw_protocol::uia::{
    AssistantAvailability, AssistantCapability, AssistantInstanceRef,
    AssistantPresentationSnapshot, is_safe_display_name,
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    AssistantPresentationProvider, HostError, membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::ContentDigest;
use jiff::Timestamp;

type Availability =
    dyn Fn(&AssistantInstanceRef, NonZeroU64) -> AssistantAvailability + Send + Sync;
type DisplayName = dyn Fn(&AssistantInstanceRef, &PersonalUiaRecord) -> Result<Option<String>, HostError>
    + Send
    + Sync;

/// A read-only adapter for one trusted, pinned snapshot of the installed UIA
/// definitions. A coordinator reports service availability for the exact
/// instance and configuration revision it has already mounted.
pub struct CatalogPersonalUiaPresentation {
    catalog: Arc<PersonalUiaCatalog>,
    definitions: Arc<ConfigAgents>,
    availability: Arc<Availability>,
    history_available: bool,
    owner_display_name: Option<Arc<DisplayName>>,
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
            owner_display_name: None,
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
        self.owner_display_name = Some(Arc::new(read));
        self
    }

    /// Advertise the independently mounted reader subject to the viewer's grant.
    #[must_use]
    pub fn with_history(mut self, available: bool) -> Self {
        self.history_available = available;
        self
    }
}

impl AssistantPresentationProvider for CatalogPersonalUiaPresentation {
    fn read_presentation(
        &self,
        instance: &AssistantInstanceRef,
        viewer: &VerifiedUserMembership,
        include_history: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
        let scope = &instance.key.scope;
        if viewer.tenant != scope.tenant || viewer.user_id != scope.user_id {
            return Ok(None);
        }
        let Some(record) = self.catalog.read_for_coordinator(instance)? else {
            return Ok(None);
        };
        let Some(executable) = self
            .definitions
            .executable_agents
            .get(&record.definition.id)
        else {
            return Ok(None);
        };
        if executable.role() != AgentRoleId::UserInterface
            || executable
                .snapshot_id()
                .to_string()
                .parse::<ContentDigest>()
                .ok()
                != Some(record.definition.digest)
        {
            return Ok(None);
        }
        let approved_name = match &self.owner_display_name {
            Some(read) => read(instance, &record)?,
            None => None,
        };
        let Some(display_name) = approved_name.as_ref().or_else(|| self
            .definitions
            .agent_irs
            .get(&record.definition.id)
            .and_then(|definition| definition.name.as_ref()))
            .filter(|name| is_safe_display_name(name))
        else {
            return Ok(None);
        };
        let last_verified_unix = u64::try_from(Timestamp::now().as_second())
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| {
                HostError::Storage("personal UIA presentation time unavailable".into())
            })?;
        let availability = (self.availability)(instance, record.config_revision);
        let mut capabilities = vec![AssistantCapability::Discover];
        if self.history_available && include_history {
            capabilities.push(AssistantCapability::ReadConversation);
        }
        Ok(Some(AssistantPresentationSnapshot {
            instance: instance.clone(),
            display_name: display_name.clone(),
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
}

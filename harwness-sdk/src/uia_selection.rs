//! Presentation state for one explicitly selected personal assistant.

use harw_protocol::uia::{
    AssistantInstanceKey, AssistantInstanceRef, AssistantPresentationSnapshot, UiaProtocolError,
};

/// Outcome of applying a presentation from the authenticated coordinator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PersonalUiaUpdate {
    /// The current selection now uses the refreshed presentation.
    Applied,
    /// There is no current selection to refresh.
    Unselected,
    /// The refresh identifies another instance or owner scope.
    DifferentInstance,
    /// The coordinator pin or authority epoch has changed.
    DifferentCoordinator,
    /// The update predates the last verified presentation or settings revision.
    StaleRevision,
    /// Two presentations disagree about configuration at the same revision.
    ConflictingRevision,
    /// A newer refresh or a selection change invalidated this request.
    Superseded,
}

/// A pending refresh for one selection. Starting another refresh or clearing
/// the selection invalidates the previous ticket.
pub struct PersonalUiaRefresh(u64);

/// Retains the selected identity independently of its display name and model.
/// Callers must supply presentations only from their authorized, authenticated
/// discovery connection and clear this state when that authority is revoked.
#[derive(Default)]
pub struct PersonalUiaSelection {
    presentation: Option<AssistantPresentationSnapshot>,
    #[cfg(feature = "onion")]
    receipts: crate::assistant_submit_receipt::AssistantReceiptSelection,
    // Only a verified handover at the same configuration preserves this
    // identity. Submit receipts still belong to their original epoch.
    #[cfg(feature = "onion")]
    activity: std::sync::Arc<()>,
    last_request: u64,
    pending: Option<u64>,
}

impl PersonalUiaSelection {
    /// Select a discovered instance after explicit user action.
    ///
    /// # Errors
    /// Rejects a malformed presentation and retains the current selection.
    pub fn select(
        &mut self,
        presentation: AssistantPresentationSnapshot,
    ) -> Result<(), UiaProtocolError> {
        presentation.validate()?;
        self.update_bindings(&presentation, false);
        self.presentation = Some(presentation);
        self.pending = None;
        Ok(())
    }

    /// Stable identity of the explicitly selected personal assistant.
    #[must_use]
    pub fn selected(&self) -> Option<&AssistantInstanceKey> {
        self.presentation.as_ref().map(|view| &view.instance.key)
    }

    /// Exact selected identity and the last authorized coordinator epoch.
    #[must_use]
    pub fn selected_ref(&self) -> Option<&AssistantInstanceRef> {
        self.presentation.as_ref().map(|view| &view.instance)
    }

    /// Last accepted presentation for the selection.
    #[must_use]
    pub fn presentation(&self) -> Option<&AssistantPresentationSnapshot> {
        self.presentation.as_ref()
    }

    /// Reserve a refresh before sending a request to the current authenticated
    /// coordinator. Drop the ticket if the transport grants or route change.
    pub fn begin_refresh(&mut self) -> Option<PersonalUiaRefresh> {
        self.presentation.as_ref()?;
        self.last_request = self.last_request.checked_add(1)?;
        self.pending = Some(self.last_request);
        Some(PersonalUiaRefresh(self.last_request))
    }

    /// Apply a refresh on the current coordinator. A coordinator handover
    /// requires authorized rediscovery by the transport before selecting again.
    ///
    /// # Errors
    /// Rejects a malformed presentation and retains the current selection.
    pub fn refresh(
        &mut self,
        ticket: PersonalUiaRefresh,
        next: AssistantPresentationSnapshot,
    ) -> Result<PersonalUiaUpdate, UiaProtocolError> {
        self.apply(ticket, next, false)
    }

    #[cfg(feature = "onion")]
    pub(crate) fn apply_reauthorization(
        &mut self,
        ticket: PersonalUiaRefresh,
        next: AssistantPresentationSnapshot,
    ) -> Result<PersonalUiaUpdate, UiaProtocolError> {
        self.apply(ticket, next, true)
    }

    fn apply(
        &mut self,
        ticket: PersonalUiaRefresh,
        next: AssistantPresentationSnapshot,
        require_new_epoch: bool,
    ) -> Result<PersonalUiaUpdate, UiaProtocolError> {
        let Some(current) = &self.presentation else {
            return Ok(PersonalUiaUpdate::Unselected);
        };
        if self.pending != Some(ticket.0) {
            return Ok(PersonalUiaUpdate::Superseded);
        }
        self.pending = None;
        next.validate()?;
        if current.instance.key != next.instance.key {
            return Ok(PersonalUiaUpdate::DifferentInstance);
        }
        let current_coordinator = &current.instance.coordinator;
        let next_coordinator = &next.instance.coordinator;
        let accepted_epoch = if require_new_epoch {
            next_coordinator.epoch > current_coordinator.epoch
        } else {
            next_coordinator.epoch == current_coordinator.epoch
        };
        if current_coordinator.node != next_coordinator.node
            || current_coordinator.key_fingerprint != next_coordinator.key_fingerprint
            || !accepted_epoch
        {
            return Ok(PersonalUiaUpdate::DifferentCoordinator);
        }
        if current.config_revision > next.config_revision
            || current.last_verified_unix > next.last_verified_unix
        {
            return Ok(PersonalUiaUpdate::StaleRevision);
        }
        if (current.config_revision == next.config_revision
            && (current.display_name != next.display_name
                || current.description != next.description
                || current.avatar != next.avatar
                || current.definition != next.definition))
            || (current.definition.id == next.definition.id
                && current.definition.revision == next.definition.revision
                && current.definition.digest != next.definition.digest)
        {
            return Ok(PersonalUiaUpdate::ConflictingRevision);
        }
        self.update_bindings(&next, require_new_epoch);
        self.presentation = Some(next);
        Ok(PersonalUiaUpdate::Applied)
    }

    /// Drop presentation state after logout, profile switch or revocation.
    pub fn clear(&mut self) {
        #[cfg(feature = "onion")]
        {
            self.receipts = Default::default();
            self.activity = Default::default();
        }
        self.presentation = None;
        self.pending = None;
    }

    fn update_bindings(&mut self, next: &AssistantPresentationSnapshot, reauthorized: bool) {
        #[cfg(feature = "onion")]
        {
            // An explicit selection can replace the compiled definition even
            // when the coordinator and numeric revision happen to be equal.
            let same_configuration = self.presentation().is_some_and(|view| {
                view.config_revision == next.config_revision && view.definition == next.definition
            });
            let same_instance = self.selected_ref() == Some(&next.instance);
            if !same_configuration || !same_instance {
                self.receipts = Default::default();
            }
            if !same_configuration || (!same_instance && !reauthorized) {
                self.activity = Default::default();
            }
        }
        #[cfg(not(feature = "onion"))]
        let _ = (next, reauthorized);
    }

    #[cfg(feature = "onion")]
    pub(crate) fn activity_generation(&self) -> std::sync::Weak<()> {
        std::sync::Arc::downgrade(&self.activity)
    }

    #[cfg(feature = "onion")]
    pub(crate) fn receipt_selection(
        &self,
    ) -> &crate::assistant_submit_receipt::AssistantReceiptSelection {
        &self.receipts
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use harw_protocol::uia::{
        AssistantAvailability, AssistantCapability, AssistantInstanceId, AssistantInstanceRef,
        AssistantScope, CoordinatorRef, DefinitionRef,
    };
    use harw_types::{ContentDigest, NodeId, TenantId};

    use super::*;

    fn snapshot() -> Result<AssistantPresentationSnapshot, Box<dyn std::error::Error>> {
        let revision = NonZeroU64::MIN;
        Ok(AssistantPresentationSnapshot {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: NodeId::try_from_str("owner")?,
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::try_from_str("tenant")?,
                        user_id: "user".into(),
                    },
                    instance_id: AssistantInstanceId::parse("assistant-1")?,
                },
                coordinator: CoordinatorRef {
                    node: NodeId::try_from_str("coordinator")?,
                    key_fingerprint: [2; 32],
                    epoch: revision,
                },
            },
            display_name: "Alice".into(),
            description: None,
            avatar: None,
            definition: DefinitionRef {
                id: "alice".into(),
                revision,
                digest: ContentDigest::of(b"alice"),
            },
            config_revision: revision,
            availability: AssistantAvailability::Available,
            last_verified_unix: revision,
            capabilities: vec![AssistantCapability::Discover],
            unread_count: None,
        })
    }

    #[test]
    fn names_do_not_replace_selected_identity_or_fence() -> Result<(), Box<dyn std::error::Error>> {
        let mut selection = PersonalUiaSelection::default();
        let initial = snapshot()?;
        selection.select(initial.clone())?;

        let mut different_issuer = initial.clone();
        different_issuer.instance.key.scope.issuer_key_fingerprint = [3; 32];
        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.refresh(ticket, different_issuer)?,
            PersonalUiaUpdate::DifferentInstance,
        );

        let mut different_epoch = initial.clone();
        different_epoch.instance.coordinator.epoch = NonZeroU64::new(2).unwrap();
        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.refresh(ticket, different_epoch)?,
            PersonalUiaUpdate::DifferentCoordinator,
        );

        let mut renamed = initial.clone();
        renamed.display_name = "Alfred".into();
        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.refresh(ticket, renamed.clone())?,
            PersonalUiaUpdate::ConflictingRevision
        );
        renamed.config_revision = NonZeroU64::new(2).unwrap();
        let older = selection.begin_refresh().ok_or("refresh missing")?;
        let newer = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.refresh(newer, renamed)?,
            PersonalUiaUpdate::Applied
        );
        assert_eq!(
            selection.refresh(older, initial.clone())?,
            PersonalUiaUpdate::Superseded
        );
        assert!(selection.selected() == Some(&initial.instance.key));
        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.refresh(ticket, initial.clone())?,
            PersonalUiaUpdate::StaleRevision
        );
        assert_eq!(selection.presentation().unwrap().display_name, "Alfred");

        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        selection.clear();
        assert_eq!(
            selection.refresh(ticket, initial)?,
            PersonalUiaUpdate::Unselected
        );
        assert!(selection.presentation().is_none());
        Ok(())
    }

    #[cfg(feature = "onion")]
    #[test]
    fn reauthorization_advances_only_the_same_coordinator_epoch()
    -> Result<(), Box<dyn std::error::Error>> {
        let initial = snapshot()?;
        let mut later = initial.clone();
        later.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("later epoch")?;
        let mut selection = PersonalUiaSelection::default();
        selection.select(initial.clone())?;

        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.refresh(ticket, later.clone())?,
            PersonalUiaUpdate::DifferentCoordinator
        );
        let mut other_pin = later.clone();
        other_pin.instance.coordinator.key_fingerprint = [9; 32];
        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.apply_reauthorization(ticket, other_pin)?,
            PersonalUiaUpdate::DifferentCoordinator
        );
        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.apply_reauthorization(ticket, later.clone())?,
            PersonalUiaUpdate::Applied
        );
        let ticket = selection.begin_refresh().ok_or("refresh missing")?;
        assert_eq!(
            selection.apply_reauthorization(ticket, initial)?,
            PersonalUiaUpdate::DifferentCoordinator
        );
        assert!(selection.selected_ref() == Some(&later.instance));
        Ok(())
    }
}

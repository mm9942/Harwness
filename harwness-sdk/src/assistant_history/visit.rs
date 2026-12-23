//! Owned history channel for adapters that cannot hold a self-borrow.
//! The caller still supplies a live selection on each bounded read.

use std::{num::NonZeroU16, sync::Weak};

use harw_session_remote::{AssistantHistoryConnection, ConnectCancellation};

use crate::{
    AssistantCapability, AssistantHistoryCursor, AssistantHistoryObservation,
    AssistantHistoryPageWithParts, AssistantHistoryPart, AssistantHistoryPartCursor,
    AssistantPresentationSnapshot, PersonalUiaSelection, RemoteCallErrorKind, SdkError,
};

/// An owned read-only history channel, tied to one selection and epoch.
/// Carries no submit proof and cannot be rebound after logout or a handover.
pub struct AssistantHistoryVisit {
    channel: AssistantHistoryConnection,
    generation: Weak<()>,
    snapshot: AssistantPresentationSnapshot,
    cancel: ConnectCancellation,
}

impl AssistantHistoryVisit {
    pub(crate) fn new(
        channel: AssistantHistoryConnection,
        selection: &PersonalUiaSelection,
        snapshot: &AssistantPresentationSnapshot,
        cancel: ConnectCancellation,
    ) -> Self {
        Self {
            channel,
            generation: selection.activity_generation(),
            snapshot: snapshot.clone(),
            cancel,
        }
    }

    fn check(&self, selection: &PersonalUiaSelection) -> crate::Result<()> {
        if self.generation.ptr_eq(&selection.activity_generation())
            && selection.presentation().is_some_and(|view| {
                view.instance == self.snapshot.instance
                    && view.config_revision == self.snapshot.config_revision
                    && view.definition == self.snapshot.definition
                    && view
                        .capabilities
                        .contains(&AssistantCapability::ReadConversation)
            })
        {
            Ok(())
        } else {
            self.cancel.cancel();
            Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
        }
    }

    /// Request a chronological page on the same connection.
    ///
    /// # Errors
    /// Rejects stale selections, foreign cursors and refused or revoked reads.
    pub async fn page(
        &self,
        selection: &PersonalUiaSelection,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantHistoryPageWithParts> {
        self.observed_page(selection, before, limit)
            .await
            .map(|row| row.page)
    }

    /// Return capture times from the same authorized page when negotiated.
    ///
    /// # Errors
    /// Rejects stale selections, foreign cursors and refused or revoked reads.
    pub async fn observed_page(
        &self,
        selection: &PersonalUiaSelection,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
    ) -> crate::Result<AssistantHistoryObservation> {
        self.check(selection)?;
        self.channel
            .history_with_observations(
                &self.snapshot.instance,
                self.snapshot.config_revision,
                before,
                limit,
                &self.cancel,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Request a text continuation for this visit's last page.
    ///
    /// # Errors
    /// Rejects stale selections, foreign cursors and refused or revoked reads.
    pub async fn part(
        &self,
        selection: &PersonalUiaSelection,
        cursor: &AssistantHistoryPartCursor,
    ) -> crate::Result<AssistantHistoryPart> {
        self.check(selection)?;
        self.channel
            .history_part(
                &self.snapshot.instance,
                self.snapshot.config_revision,
                cursor,
                &self.cancel,
            )
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}

impl Drop for AssistantHistoryVisit {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

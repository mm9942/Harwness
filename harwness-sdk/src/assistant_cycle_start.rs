//! Explicit owner confirmation of one separately approved read-only cycle.

use harw_protocol::uia::AssistantCyclePreview;
use harw_session_remote::{AssistantCycleStartConnection, ConnectCancellation};

use crate::{
    AssistantCycleOffer, AssistantCycleStartReply, AssistantOwnerWorkReference,
    AssistantSubmitReceipt, MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES, PersonalUiaSelection,
    RemoteCallErrorKind, SdkError,
};

/// An outstanding preview on its original, independently authorized connection.
/// Keep it local and show the offer to the owner. Drop to decline. The proof
/// cannot be exported or restored on a different connection.
pub struct AssistantCycleConfirmation {
    channel: AssistantCycleStartConnection,
    preview: AssistantCyclePreview,
    receipt: AssistantSubmitReceipt,
    cancellation: ConnectCancellation,
}

pub(crate) fn selected_source(
    selection: &PersonalUiaSelection,
    receipt: &AssistantSubmitReceipt,
) -> crate::Result<AssistantOwnerWorkReference> {
    if !selection.receipt_selection().contains(receipt) {
        return Err(unavailable());
    }
    let source = receipt.export_owner_work_reference()?;
    let selected = selection.presentation().ok_or_else(unavailable)?;
    if selected.instance != source.instance || selected.config_revision != source.config_revision {
        return Err(unavailable());
    }
    Ok(source)
}

fn unavailable() -> SdkError {
    SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied)
}

fn activity_document(offer: &AssistantCycleOffer) -> crate::Result<Vec<u8>> {
    let invalid = || SdkError::RemoteCall(RemoteCallErrorKind::Protocol);
    offer.validate().map_err(|_| invalid())?;
    let bytes = serde_json::to_vec(&offer.activity).map_err(|_| invalid())?;
    if bytes.len() > MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES {
        return Err(invalid());
    }
    Ok(bytes)
}

impl AssistantCycleConfirmation {
    pub(crate) fn new(
        channel: AssistantCycleStartConnection,
        preview: AssistantCyclePreview,
        receipt: AssistantSubmitReceipt,
        cancellation: ConnectCancellation,
    ) -> crate::Result<Self> {
        // Require a recoverable status selector before permitting confirmation.
        activity_document(&preview.offer)?;
        Ok(Self {
            channel,
            preview,
            receipt,
            cancellation,
        })
    }

    /// The exact redacted offer, including its original message reference,
    /// schedule, approval digest, read counts, token budget and activity IDs.
    #[must_use]
    pub fn offer(&self) -> &AssistantCycleOffer {
        &self.preview.offer
    }

    /// Save this private status selector before confirming. Import it with
    /// [`PersonalUiaSelection::import_activity`] and call
    /// [`crate::AssistantPresentationClient::read_activity`] for an independent
    /// status check. Observation still requires its own current grant.
    ///
    /// # Errors
    /// Refuses revoked receipts, invalid offers or oversized selectors.
    pub fn export_activity(&self) -> crate::Result<Vec<u8>> {
        if self.receipt.export_owner_work_reference()? != self.preview.offer.source {
            return Err(unavailable());
        }
        activity_document(self.offer())
    }

    /// Echo the original preview once, only after explicit owner confirmation.
    /// Admission does not establish that the cycle ran or completed.
    ///
    /// # Errors
    /// Refuses a changed selection, receipt, connection or offer. A lost
    /// response leaves the outcome unknown. Use the saved activity selector
    /// for status recovery and do not resubmit the start.
    pub async fn confirm(
        self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantCycleStartReply> {
        if selected_source(selection, &self.receipt)? != self.preview.offer.source {
            return Err(unavailable());
        }
        self.channel
            .confirm(&self.preview, &self.cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::AssistantPresentationSnapshot;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn fixture() -> TestResult<(PersonalUiaSelection, AssistantCycleOffer)> {
        let instance = json!({
            "key": {
                "scope": {
                    "issuer": "fixture-host", "issuer_key_fingerprint": vec![2u8; 32],
                    "tenant": "fixture-tenant", "user_id": "fixture-user",
                },
                "instance_id": "fixture-instance",
            },
            "coordinator": {
                "node": "fixture-host", "key_fingerprint": vec![2u8; 32], "epoch": 1,
            },
        });
        let snapshot: AssistantPresentationSnapshot = serde_json::from_value(json!({
            "instance": instance, "display_name": "Fixture",
            "definition": {"id": "test", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 1, "availability": "available",
            "last_verified_unix": 1, "capabilities": ["discover"],
        }))?;
        let mut selection = PersonalUiaSelection::default();
        selection.select(snapshot)?;
        let offer = serde_json::from_value(json!({
            "source": {
                "version": 1, "instance": instance, "config_revision": 1,
                "client_request_id": "request", "user_message": "message",
                "assistant_message": "reply", "text_digest": "01".repeat(32),
            },
            "activity": {
                "instance": instance, "config_revision": 1,
                "trigger_id": "trigger", "work_id": "work",
            },
            "approval_digest": "02".repeat(32), "due_at": "2030-01-01T00:00:00Z",
            "expires_at": "2030-01-01T01:00:00Z", "read_targets": 1,
            "token_budget": 1000, "checks": 1,
        }))?;
        Ok((selection, offer))
    }

    #[test]
    fn pre_confirmation_export_contains_only_the_original_activity_selector() -> TestResult {
        let (mut owner, offer) = fixture()?;
        let bytes = activity_document(&offer)?;
        assert!(bytes == serde_json::to_vec(&offer.activity)?);
        let reference = owner.import_activity(&bytes)?;
        assert!(reference.request(&owner)? == offer.activity);
        let (other, _) = fixture()?;
        assert!(reference.request(&other).is_err());
        let mut changed = owner.presentation().ok_or("selection missing")?.clone();
        changed.config_revision = changed.config_revision.checked_add(1).ok_or("revision")?;
        owner.select(changed)?;
        assert!(reference.request(&owner).is_err());
        assert!(owner.import_activity(&bytes).is_err());
        Ok(())
    }

    #[test]
    fn activity_recovery_rejects_an_offer_bound_to_a_different_owner() -> TestResult {
        let (_, mut offer) = fixture()?;
        offer.activity.instance.key.scope.user_id = "other".into();
        assert!(activity_document(&offer).is_err());
        Ok(())
    }
}

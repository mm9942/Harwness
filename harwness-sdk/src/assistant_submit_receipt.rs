//! One prepared Personal UIA submission and its read-only recovery handle.

use std::sync::{Arc, Mutex, PoisonError, Weak};

use harw_session_remote::{
    AssistantSubmitIntent as RemoteSubmitIntent, AssistantSubmitReceiptHandle as RemoteReceipt,
};

pub use harw_session_remote::AssistantSubmitStatus;

use crate::{AssistantOwnerWorkReference, AssistantSubmissionError, RemoteCallErrorKind, SdkError};

/// One private attempt to send exactly the message it was prepared for.
/// Keep its receipt handle before starting an ambiguous network operation.
pub struct AssistantSubmitIntent {
    pub(crate) inner: RemoteSubmitIntent,
    receipt: AssistantSubmitReceipt,
}

impl AssistantSubmitIntent {
    pub(crate) fn new(
        inner: RemoteSubmitIntent,
        selection: &AssistantReceiptSelection,
    ) -> Result<Self, AssistantSubmissionError> {
        let receipt = selection.track(inner.receipt_handle())?;
        Ok(Self { inner, receipt })
    }

    /// Retain the opaque request identity before attempting the send.
    #[must_use]
    pub fn receipt_handle(&self) -> AssistantSubmitReceipt {
        self.receipt.clone()
    }
}

/// Read-only status handle for one attempted send. It is valid only for the
/// same selected assistant, configuration, enrolled device and coordinator.
#[derive(Clone)]
pub struct AssistantSubmitReceipt(Arc<SelectionReceipt>);

struct SelectionReceipt {
    selection: Weak<()>,
    remote: RemoteReceipt,
}

impl AssistantSubmitReceipt {
    /// Whether there is an attempted send to look up.
    #[must_use]
    pub fn is_recoverable(&self) -> bool {
        self.0.selection.upgrade().is_some() && self.0.remote.is_recoverable()
    }

    /// Whether this selection retains a verified completed receipt for export.
    #[must_use]
    pub fn has_owner_work_reference(&self) -> bool {
        self.0.selection.upgrade().is_some() && self.0.remote.has_owner_work_reference()
    }

    /// Retrieve completed source metadata for an explicit export. The
    /// receiving host independently verifies the durable receipt.
    /// # Errors
    /// Refuses unconfirmed receipts and retired selections.
    pub fn export_owner_work_reference(&self) -> crate::Result<AssistantOwnerWorkReference> {
        let _selection = self
            .0
            .selection
            .upgrade()
            .ok_or_else(|| SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))?;
        self.0
            .remote
            .export_owner_work_reference()
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// Forget the retained request identity and cancel its lookups.
    pub fn purge(&self) {
        self.0.remote.purge();
    }

    pub(crate) fn remote(&self) -> &RemoteReceipt {
        &self.0.remote
    }
}

#[derive(Default)]
pub(crate) struct AssistantReceiptSelection {
    generation: Arc<()>,
    handles: Mutex<Vec<Weak<SelectionReceipt>>>,
}

impl AssistantReceiptSelection {
    pub(crate) fn track(
        &self,
        remote: RemoteReceipt,
    ) -> Result<AssistantSubmitReceipt, AssistantSubmissionError> {
        let mut handles = self
            .handles
            .lock()
            .map_err(|_| AssistantSubmissionError::Unavailable)?;
        handles.retain(|handle| handle.strong_count() > 0);
        let receipt = Arc::new(SelectionReceipt {
            selection: Arc::downgrade(&self.generation),
            remote,
        });
        handles.push(Arc::downgrade(&receipt));
        Ok(AssistantSubmitReceipt(receipt))
    }

    pub(crate) fn contains(&self, receipt: &AssistantSubmitReceipt) -> bool {
        self.matches_generation(&receipt.0.selection)
    }

    pub(crate) fn generation(&self) -> Weak<()> {
        Arc::downgrade(&self.generation)
    }

    pub(crate) fn matches_generation(&self, generation: &Weak<()>) -> bool {
        Weak::ptr_eq(generation, &self.generation())
    }
}

impl Drop for AssistantReceiptSelection {
    fn drop(&mut self) {
        for handle in self
            .handles
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            if let Some(handle) = handle.upgrade() {
                handle.remote.purge();
            }
        }
    }
}

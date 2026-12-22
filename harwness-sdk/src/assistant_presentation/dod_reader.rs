//! Dedicated observer channel. Sharing the enrolled transport keeps the
//! original device pin and managed route without granting answer authority.
use std::sync::Arc;

use super::AssistantPresentationClient;
use crate::{DodClient, DodError, DodSnapshot, SdkError};

/// DoD observation on a single, independently authenticated visit. This
/// reader cannot prepare, send or reconcile a triage answer.
pub struct DodReader(DodClient);

impl AssistantPresentationClient {
    /// Use the selected gateway and enrolled signer for an independent DoD
    /// read. UIA grants provide no DoD authorization.
    ///
    /// # Errors
    /// Refuses a profile inconsistent with the enrolled route or pin.
    pub fn open_dod_reader(&self) -> crate::Result<DodReader> {
        match &self.managed {
            Some(owner) => {
                DodClient::from_managed_rollover(self.profile.clone(), Arc::clone(owner))
                    .map_err(SdkError::from_rollover)
            }
            None => self.context.dod(&self.profile),
        }
        .map(DodReader)
    }
}

impl DodReader {
    /// Read only current advisory assignments for this independently
    /// authenticated operator visit. This cannot prepare a triage answer.
    /// Like [`Self::read`], it carries the context of each assignment when
    /// the host offers it.
    ///
    /// # Errors
    /// Returns an error when the narrow read is unsupported or access expired.
    pub async fn read_assignments(&self) -> Result<DodSnapshot, DodError> {
        self.0.read_assignments().await
    }

    /// Request a fresh observation and the independently admitted inbox.
    /// No previous snapshot or cached assignment is used.
    ///
    /// # Errors
    /// Reports an unavailable source, withdrawn visit or invalid projection.
    pub async fn read(&self) -> Result<DodSnapshot, DodError> {
        self.0.read(None).await
    }
}

//! Die dauerhaften Schritte einer Änderung und was aus ihr geworden ist.

use harw_home::ProjectMemoryError;
use harw_memory::ProjectPartError;
use harw_protocol::project_memory::{ProjectMemoryChange, ProjectMemoryView};
use harw_session_host::HostError;
use harw_session_host::index::{Admitted, ProjectMemoryOutcome};
use harw_session_store::SessionStoreError;

/// Warum eine Änderung nicht zu Ende ging.
pub(super) enum Stop {
    /// Nicht mehr zugelassen, bevor etwas geschrieben wurde.
    Refused(HostError),
    /// Nichts geändert: das Projekt hat inzwischen diese Revision.
    Conflict(u64),
    /// Nichts geändert.
    Unavailable,
    /// Ein Schritt kann gewirkt haben.
    Uncertain,
}

/// Fehler eines einzelnen Schritts.
pub(super) enum StepError {
    Memory(ProjectMemoryError),
    Other,
}

impl From<ProjectMemoryError> for StepError {
    fn from(error: ProjectMemoryError) -> Self {
        Self::Memory(error)
    }
}

impl From<ProjectPartError> for StepError {
    fn from(_: ProjectPartError) -> Self {
        Self::Other
    }
}

impl From<SessionStoreError> for StepError {
    fn from(_: SessionStoreError) -> Self {
        Self::Other
    }
}

/// Die dauerhaften Schritte einer Änderung. Jeder wird direkt vorher zugelassen, und nach
/// dem ersten heißt kein Fehler mehr "nichts geändert".
pub(super) struct Steps<'a> {
    admitted: Admitted<'a>,
    begun: bool,
}

impl<'a> Steps<'a> {
    pub(super) fn new(admitted: Admitted<'a>) -> Self {
        Self {
            admitted,
            begun: false,
        }
    }

    pub(super) fn run<T, E: Into<StepError>>(
        &mut self,
        step: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, Stop> {
        if let Err(error) = (self.admitted)() {
            return Err(if self.begun {
                Stop::Uncertain
            } else {
                Stop::Refused(error)
            });
        }
        match step().map_err(Into::into) {
            Ok(value) => {
                self.begun = true;
                Ok(value)
            }
            Err(StepError::Memory(error)) if !self.begun && is_definite(&error) => {
                Err(match error {
                    ProjectMemoryError::RevisionConflict { actual, .. } => Stop::Conflict(actual),
                    _ => Stop::Unavailable,
                })
            }
            Err(_) => Err(Stop::Uncertain),
        }
    }
}

/// Bei einem Dateisystemfehler ist offen, ob der Schritt schon gespeichert war.
pub(super) fn is_definite(error: &ProjectMemoryError) -> bool {
    !matches!(error, ProjectMemoryError::Home(_))
}

/// Was eine Änderung geworden ist, als Antwort. Fehlertexte bleiben hier.
pub(super) fn change_outcome(
    result: Result<ProjectMemoryView, Stop>,
) -> Result<ProjectMemoryOutcome<ProjectMemoryChange>, HostError> {
    Ok(ProjectMemoryOutcome::Done(match result {
        Ok(memory) => ProjectMemoryChange::Applied {
            memory: Box::new(memory),
        },
        Err(Stop::Refused(error)) => return Err(error),
        Err(Stop::Conflict(revision)) => ProjectMemoryChange::Conflict { revision },
        Err(Stop::Unavailable) => ProjectMemoryChange::Unavailable,
        Err(Stop::Uncertain) => ProjectMemoryChange::Unknown,
    }))
}

//! Pure protocol for an externally authorized Harw job owner. No queue or I/O.
use crate::{Error, SourceRef};
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Browser {
        work: u64,
        edition: u64,
        approved_chapters: u64,
    },
    Reader {
        series: u64,
        work: u64,
        edition: u64,
    },
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    pub source: SourceRef,
    pub scope: Scope,
    pub structural_id: u64,
    pub cutoff_revision: u64,
    pub memory_revision: u64,
    pub projection_permit_ref: u64,
    pub resolution_revision: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Context,
    Terms,
    Translate,
    Relations,
    Verify,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub max_tokens: u32,
    pub max_cost_micros: u64,
    pub deadline_ms: u64,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FunctionRequest {
    pub job: u64,
    pub attempt: u64,
    pub piece: Piece,
    pub stage: Stage,
    pub budget: Budget,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Paused,
    Cancelled,
    Failed,
    Unknown,
    Committed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Pause,
    Resume,
    Cancel,
    Reconcile,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JobReceipt {
    pub request: FunctionRequest,
    pub sequence: u64,
    pub state: JobState,
    pub completed_pieces: u32,
    pub total_pieces: u32,
    pub usage_tokens: Option<u32>,
    pub result_ref: Option<u64>,
}
impl FunctionRequest {
    pub fn validate(&self) -> Result<(), Error> {
        use crate::Dialect;
        let p = self.piece;
        let scope_ok = match (p.source.dialect, p.scope) {
            (
                Dialect::Browser,
                Scope::Browser {
                    work,
                    edition,
                    approved_chapters,
                },
            ) => work > 0 && edition > 0 && approved_chapters > 0,
            (
                Dialect::Reader,
                Scope::Reader {
                    series,
                    work,
                    edition,
                },
            ) => series > 0 && work > 0 && edition > 0,
            _ => false,
        };
        if !scope_ok
            || [
                self.job,
                self.attempt,
                p.source.document,
                p.source.revision,
                p.structural_id,
                p.cutoff_revision,
                p.projection_permit_ref,
                p.resolution_revision,
                self.budget.deadline_ms,
            ]
            .contains(&0)
            || self.budget.max_tokens == 0
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
impl JobReceipt {
    pub fn check(&self, expected: &FunctionRequest, after: u64) -> Result<(), Error> {
        expected.validate()?;
        if self.request != *expected || self.sequence <= after {
            return Err(Error::Stale);
        }
        if self.total_pieces == 0
            || self.completed_pieces > self.total_pieces
            || self.result_ref == Some(0)
            || (self.state == JobState::Committed
                && (self.request.stage != Stage::Verify
                    || self.result_ref.is_none()
                    || self.completed_pieces != self.total_pieces))
            || (self.state != JobState::Committed && self.result_ref.is_some())
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    pub fn permits_control(&self, command: Control) -> bool {
        matches!(
            (self.state, command),
            (JobState::Unknown, Control::Reconcile)
                | (JobState::Paused, Control::Resume | Control::Cancel)
                | (
                    JobState::Running | JobState::Queued,
                    Control::Pause | Control::Cancel
                )
        )
    }
}
/// Trusted implementers must check live grants, job ownership, role and quotas.
/// All numeric references are local lookups, never bearer authority.
pub trait TranslationJobPort {
    fn submit_reviewed(
        &self,
        plan: &crate::private_job::JobPlan,
        request: crate::private_job::StageRequest,
    ) -> Result<crate::private_job::StageResult, Error>;
    fn committed_piece(
        &self,
        job: crate::private_job::JobRef,
        piece: crate::private_job::PieceRef,
    ) -> Result<Option<crate::private_job::PieceReceipt>, Error>;
    fn observe(&self, job: crate::private_job::JobRef, after: u64) -> Result<JobReceipt, Error>;
    fn control(
        &self,
        job: crate::private_job::JobRef,
        expected_sequence: u64,
        command: Control,
    ) -> Result<JobReceipt, Error>;
}

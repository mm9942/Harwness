//! Separate bounded command-evidence strand, not the WorkStateV1 tensor.
//! These are observations of a command expectation, not semantic judgments
//! about the user's entire Goal. Owners must independently verify provenance.
use super::NativeWorkProjectionError;
use crate::verify_exec::{NativeExpectation, RetainedProcessDisposition};
use serde::Serialize;

pub const MAX_OBLIGATIONS: usize = 512;
pub const MAX_RECORDS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandObligationKind {
    Criterion,
    Invariant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceEpoch {
    ExactGoalRevision,
    PriorGoalRevision,
}

/// The caller must establish the exact admitted subject and process receipt
/// independently. Unavailable includes missing/corrupt/unverifiable retained
/// records; it never becomes a negative observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandObservation {
    Retained {
        expectation: NativeExpectation,
        process: RetainedProcessDisposition,
        output_truncated: bool,
    },
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceRelation {
    NoVerifiedObservation,
    Supports,
    Contradicts,
    Conflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceCoverage {
    NoRecords,
    AllRecordedVerified,
    Partial,
    Unavailable,
}

/// Counts are for retained command observations, not the probability of
/// correctness. Keep operational disposition orthogonal to expectation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct EvidenceChannel {
    supports: u16,
    contradicts: u16,
    succeeded: u16,
    failed: u16,
    truncated: u16,
    unavailable: u16,
}

impl EvidenceChannel {
    pub fn relation(self) -> EvidenceRelation {
        match (self.supports != 0, self.contradicts != 0) {
            (false, false) => EvidenceRelation::NoVerifiedObservation,
            (true, false) => EvidenceRelation::Supports,
            (false, true) => EvidenceRelation::Contradicts,
            (true, true) => EvidenceRelation::Conflict,
        }
    }

    pub fn coverage(self) -> EvidenceCoverage {
        match (self.supports != 0 || self.contradicts != 0, self.unavailable != 0) {
            (false, false) => EvidenceCoverage::NoRecords,
            (true, false) => EvidenceCoverage::AllRecordedVerified,
            (true, true) => EvidenceCoverage::Partial,
            (false, true) => EvidenceCoverage::Unavailable,
        }
    }

    /// Verified support, contradiction, process success, failure, truncated
    /// output, unavailable record count. Zero is observed zero in this
    /// coverage window, not a proof that a command completed.
    pub fn counts(self) -> [u16; 6] {
        [self.supports, self.contradicts, self.succeeded, self.failed, self.truncated, self.unavailable]
    }

    /// Independent, explicit relation/coverage one-hots plus exact raw
    /// counts. Layout: counts[6], relation[4], coverage[4]. No missing
    /// value is implicitly encoded as a successful zero.
    pub fn features(self) -> [f32; 14] {
        let mut out = [0.0; 14];
        for (slot, count) in out[..6].iter_mut().zip(self.counts()) {
            *slot = f32::from(count);
        }
        let relation = match self.relation() {
            EvidenceRelation::NoVerifiedObservation => 0,
            EvidenceRelation::Supports => 1,
            EvidenceRelation::Contradicts => 2,
            EvidenceRelation::Conflict => 3,
        };
        let coverage = match self.coverage() {
            EvidenceCoverage::NoRecords => 0,
            EvidenceCoverage::AllRecordedVerified => 1,
            EvidenceCoverage::Partial => 2,
            EvidenceCoverage::Unavailable => 3,
        };
        out[6 + relation] = 1.0;
        out[10 + coverage] = 1.0;
        out
    }

    fn observe(&mut self, observation: CommandObservation) {
        let CommandObservation::Retained { expectation, process, output_truncated } = observation else {
            self.unavailable += 1;
            return;
        };
        match expectation {
            NativeExpectation::Met => self.supports += 1,
            NativeExpectation::Violated => self.contradicts += 1,
        }
        match process {
            RetainedProcessDisposition::Succeeded => self.succeeded += 1,
            RetainedProcessDisposition::Failed => self.failed += 1,
        }
        self.truncated += u16::from(output_truncated);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommandEvidenceRow {
    kind: CommandObligationKind,
    current: EvidenceChannel,
    prior: EvidenceChannel,
}

impl CommandEvidenceRow {
    pub fn kind(&self) -> CommandObligationKind { self.kind }
    pub fn current(&self) -> EvidenceChannel { self.current }
    pub fn prior(&self) -> EvidenceChannel { self.prior }
}

/// Advisory input in original admitted command order. No raw exit codes,
/// commands, source IDs, grants, or inferred goal verdicts cross this ABI.
/// A host-owned exact receipt is separate from this anonymous projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommandEvidenceInput {
    rows: Vec<CommandEvidenceRow>,
}

impl CommandEvidenceInput {
    /// This is a pure projection, not an admission API. The trusted caller
    /// must first validate record identity, attribution and provenance and
    /// reject replay. The model cannot obtain a grant by constructing input.
    pub fn from_observations(
        kinds: &[CommandObligationKind],
        records: impl IntoIterator<Item = (usize, EvidenceEpoch, CommandObservation)>,
    ) -> Result<Self, NativeWorkProjectionError> {
        use NativeWorkProjectionError::{Inconsistent, Unsupported};
        if kinds.len() > MAX_OBLIGATIONS {
            return Err(Unsupported);
        }
        let mut rows: Vec<_> = kinds.iter().map(|&kind| CommandEvidenceRow {
            kind, current: EvidenceChannel::default(), prior: EvidenceChannel::default(),
        }).collect();
        for (n, (index, epoch, observation)) in records.into_iter().enumerate() {
            if n >= MAX_RECORDS {
                return Err(Unsupported);
            }
            let row = rows.get_mut(index).ok_or(Inconsistent)?;
            match epoch {
                EvidenceEpoch::ExactGoalRevision => row.current.observe(observation),
                EvidenceEpoch::PriorGoalRevision => row.prior.observe(observation),
            }
        }
        Ok(Self { rows })
    }

    pub fn rows(&self) -> &[CommandEvidenceRow] { &self.rows }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CommandObligationKind::{Criterion, Invariant};
    use EvidenceEpoch::{ExactGoalRevision as Now, PriorGoalRevision as Before};
    use NativeExpectation::{Met, Violated};
    use RetainedProcessDisposition::{Failed, Succeeded};

    fn observed(expectation: NativeExpectation, process: RetainedProcessDisposition) -> CommandObservation {
        CommandObservation::Retained { expectation, process, output_truncated: false }
    }

    #[test]
    fn exact_and_prior_epochs_preserve_missing_conflict_and_exit_disposition() {
        let input = CommandEvidenceInput::from_observations(
            &[Criterion, Criterion, Invariant, Invariant],
            [
                (0, Before, observed(Met, Succeeded)),
                (0, Now, CommandObservation::Unavailable),
                (1, Now, observed(Met, Failed)), // expected nonzero normal exit
                (1, Now, observed(Violated, Succeeded)),
                (1, Now, CommandObservation::Unavailable),
                (2, Now, CommandObservation::Retained {
                    expectation: Met, process: Succeeded, output_truncated: true,
                }),
            ],
        ).unwrap();
        let r = input.rows();
        assert_eq!(r[0].prior().relation(), EvidenceRelation::Supports);
        assert_eq!(r[0].current().relation(), EvidenceRelation::NoVerifiedObservation);
        assert_eq!(r[0].current().coverage(), EvidenceCoverage::Unavailable);
        assert_eq!(r[1].current().relation(), EvidenceRelation::Conflict);
        assert_eq!(r[1].current().coverage(), EvidenceCoverage::Partial);
        assert_eq!(r[1].current().counts(), [1,1,1,1,0,1]);
        assert_eq!(r[2].kind(), Invariant);
        assert_eq!(r[2].current().counts(), [1,0,1,0,1,0]);
        assert_eq!(r[2].current().coverage(), EvidenceCoverage::AllRecordedVerified);
        assert_eq!(r[3].current().coverage(), EvidenceCoverage::NoRecords);
    }

    #[test]
    fn no_obligations_is_not_an_observed_pass_and_limits_refuse() {
        assert!(CommandEvidenceInput::from_observations(&[], []).unwrap().rows().is_empty());
        assert_eq!(CommandEvidenceInput::from_observations(&[], [(0, Now, CommandObservation::Unavailable)]),
            Err(NativeWorkProjectionError::Inconsistent));
        assert_eq!(CommandEvidenceInput::from_observations(&[Criterion; MAX_OBLIGATIONS + 1], []),
            Err(NativeWorkProjectionError::Unsupported));
        assert_eq!(CommandEvidenceInput::from_observations(&[Criterion],
            std::iter::repeat((0, Now, CommandObservation::Unavailable)).take(MAX_RECORDS + 1)),
            Err(NativeWorkProjectionError::Unsupported));
    }
}

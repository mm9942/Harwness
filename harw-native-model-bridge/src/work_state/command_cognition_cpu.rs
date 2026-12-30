//! Separately versioned, untrained cognitive command-review architecture.
//! It interprets anonymous paired observations, never commands, identifiers,
//! permissions or user text. Scores prioritize inspection hypotheses only.
//! Eligibility is a deterministic observation mask, not a learned verdict.
use super::command_evidence_cpu::CommandEvidenceCognitionInput;
use harw_native_model::{Cancellation, Engine, Error, VerifiedPackage};
use harw_plan_bridge::native_work_state::command_evidence::{
    CommandEvidenceRow, CommandObligationKind, EvidenceCoverage, EvidenceRelation,
};

pub const COMMAND_COGNITION_INTERFACE_V1: &[u8] =
    b"harwness.command-cognition/v1:CommandEvidenceCognitionInput->CommandCognitionReviews;factory/v1:VerifiedPackage->CommandCognitionCpu";
const MAGIC: &[u8; 8] = b"HWCCOG01";
const WIDTH: usize = 8;
const CHANNEL_SIZE: usize = (14 + WIDTH + 1) * WIDTH;
const CROSS_START: usize = 2 * CHANNEL_SIZE;
const HEAD_START: usize = CROSS_START + (4 * WIDTH + 2 + 1) * WIDTH;
const COUNT: usize = HEAD_START + (WIDTH + 1) * 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum CommandReviewKind {
    Abstain,
    InspectCoverage,
    InspectContradiction,
    InspectTruncation,
    InspectTemporalDifference,
    InspectProcessFailure,
}
impl CommandReviewKind {
    pub const ALL: [Self; 6] = [
        Self::Abstain, Self::InspectCoverage, Self::InspectContradiction,
        Self::InspectTruncation, Self::InspectTemporalDifference, Self::InspectProcessFailure,
    ];
}

/// Per-obligation uncalibrated scores, not confidence or success/failure.
/// Ineligible scores are not exposed as actionable proposals.
pub struct CommandCognitionRow {
    eligible: [bool; 6],
    scores: [f64; 6],
}
impl CommandCognitionRow {
    pub fn score(&self, kind: CommandReviewKind) -> Option<f64> {
        self.eligible[kind as usize].then_some(self.scores[kind as usize])
    }
}

/// All original rows remain in order. No aggregation over obligations.
pub struct CommandCognitionReviews(Vec<CommandCognitionRow>);
impl CommandCognitionReviews {
    pub fn rows(&self) -> &[CommandCognitionRow] { &self.0 }
}

/// Concrete portable engine, not a default model or executable grant.
pub struct CommandCognitionCpu {
    weights: [f32; COUNT],
}

pub fn command_cognition_cpu_v1_factory(package: VerifiedPackage<'_>)
    -> Result<CommandCognitionCpu, Error>
{
    if package.interface() != COMMAND_COGNITION_INTERFACE_V1 {
        return Err(Error::PackageMismatch);
    }
    CommandCognitionCpu::decode(package.weights())
}

impl CommandCognitionCpu {
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != MAGIC.len() + COUNT * 4 || !bytes.starts_with(MAGIC) {
            return Err(Error::PackageMismatch);
        }
        let mut weights = [0.0; COUNT];
        for (out, chunk) in weights.iter_mut().zip(bytes[MAGIC.len()..].chunks_exact(4)) {
            let raw = <[u8; 4]>::try_from(chunk).map_err(|_| Error::PackageMismatch)?;
            *out = f32::from_le_bytes(raw);
            if !out.is_finite() || out.abs() > 10_000.0 { return Err(Error::PackageMismatch); }
        }
        Ok(Self { weights })
    }
}

fn layer<const N: usize, const M: usize>(weights: &[f32], inputs: [f64; N], relu: bool) -> [f64; M] {
    std::array::from_fn(|j| {
        let row = &weights[j * (N + 1)..(j + 1) * (N + 1)];
        let value = row[1..].iter().zip(inputs)
            .fold(f64::from(row[0]), |sum, (w, x)| sum + f64::from(*w) * x);
        if relu { value.max(0.0) } else { value }
    })
}

fn bounded(value: f64) -> f64 { value / (1.0 + value.abs()) }

fn channel(facts: [f32; 14], embedding: &[f64; WIDTH]) -> [f64; 14 + WIDTH] {
    let mut features = [0.; 14 + WIDTH];
    features[..14].copy_from_slice(&facts.map(f64::from));
    // Scale only the learned path; exact factual counts and categorical
    // masks remain separate. Prevent huge upstream activations dominating.
    features[14..].copy_from_slice(&embedding.map(bounded));
    features
}

fn observed_candidates(row: &CommandEvidenceRow) -> [bool; 6] {
    let current = row.current();
    let prior = row.prior();
    let a = current.relation();
    let b = prior.relation();
    let contradictory = |relation| matches!(relation, EvidenceRelation::Contradicts | EvidenceRelation::Conflict);
    let [_, _, _, failed_now, truncated_now, _] = current.counts();
    let [_, _, _, failed_prior, truncated_prior, _] = prior.counts();
    [
        true,
        current.coverage() != EvidenceCoverage::AllRecordedVerified
            || prior.coverage() != EvidenceCoverage::AllRecordedVerified,
        contradictory(a) || contradictory(b),
        truncated_now != 0 || truncated_prior != 0,
        a != EvidenceRelation::NoVerifiedObservation
            && b != EvidenceRelation::NoVerifiedObservation && a != b,
        failed_now != 0 || failed_prior != 0,
    ]
}

fn check_cancel(cancel: &Cancellation) -> Result<(), Error> {
    if cancel.requested() { Err(Error::Cancelled) } else { Ok(()) }
}

impl Engine for CommandCognitionCpu {
    type Request = CommandEvidenceCognitionInput;
    type Response = CommandCognitionReviews;
    fn infer(&self, request: Self::Request, cancel: &Cancellation) -> Result<Self::Response, Error> {
        check_cancel(cancel)?;
        let mut output = Vec::with_capacity(request.rows().len());
        for (fact, embedded) in request.rows() {
            check_cancel(cancel)?;
            let current: [f64; WIDTH] = layer(&self.weights[..CHANNEL_SIZE],
                channel(fact.current().features(), embedded.current()), true);
            let prior: [f64; WIDTH] = layer(&self.weights[CHANNEL_SIZE..CROSS_START],
                channel(fact.prior().features(), embedded.prior()), true);
            let mut cross = [0.; 4 * WIDTH + 2];
            cross[..WIDTH].copy_from_slice(&current);
            cross[WIDTH..2*WIDTH].copy_from_slice(&prior);
            for j in 0..WIDTH { cross[2*WIDTH+j] = current[j] - prior[j]; }
            cross[3*WIDTH..4*WIDTH].copy_from_slice(&embedded.fused().map(bounded));
            cross[4*WIDTH + match fact.kind() {
                CommandObligationKind::Criterion => 0,
                CommandObligationKind::Invariant => 1,
            }] = 1.0;
            check_cancel(cancel)?;
            let related: [f64; WIDTH] = layer(&self.weights[CROSS_START..HEAD_START], cross, true);
            let scores: [f64; 6] = layer(&self.weights[HEAD_START..], related, false);
            if current.iter().chain(&prior).chain(&related).chain(&scores).any(|x| !x.is_finite()) {
                return Err(Error::Unavailable);
            }
            output.push(CommandCognitionRow { eligible: observed_candidates(fact), scores });
        }
        check_cancel(cancel)?;
        Ok(CommandCognitionReviews(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::command_evidence_cpu::{
        command_evidence_cpu_v1_factory, CommandEvidenceCpu, COMMAND_EVIDENCE_INTERFACE_V1,
    };
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel, PackagePin};
    use harw_plan_bridge::native_work_state::command_evidence::{
        CommandEvidenceInput, CommandObservation, EvidenceEpoch,
    };
    use harw_plan_bridge::verify_exec::{NativeExpectation, RetainedProcessDisposition};

    fn fixture() -> CommandEvidenceCognitionInput {
        use CommandObligationKind::{Criterion, Invariant};
        use CommandObservation::{Retained, Unavailable};
        use EvidenceEpoch::{ExactGoalRevision as Now, PriorGoalRevision as Before};
        use NativeExpectation::{Met, Violated};
        use RetainedProcessDisposition::{Failed, Succeeded};
        let facts = CommandEvidenceInput::from_observations(&[Invariant, Criterion], [
            (0, Now, Retained { expectation: Met, process: Failed, output_truncated: false }),
            (0, Now, Unavailable), (0, Now, Unavailable),
            (0, Before, Retained { expectation: Violated, process: Succeeded, output_truncated: false }),
            (0, Before, Retained { expectation: Violated, process: Failed, output_truncated: false }),
        ]).unwrap();
        let mut bytes = b"HWCEV001".to_vec();
        bytes.extend([0u8; 392*4]);
        let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let scope = ContentDigest::of(b"synthetic first stage");
        let pin = PackagePin {
            interface: ContentDigest::of(COMMAND_EVIDENCE_INTERFACE_V1),
            weights: ContentDigest::of(bytes),
        };
        let model = NativeModel::<CommandEvidenceCpu>::default();
        model.start(pin, COMMAND_EVIDENCE_INTERFACE_V1, bytes, scope, command_evidence_cpu_v1_factory).unwrap();
        let embedded = model.infer_pinned(scope, pin, facts.clone()).unwrap();
        model.stop().unwrap();
        CommandEvidenceCognitionInput::from_rechecked_projection(facts.clone(), &facts, embedded).unwrap()
    }

    #[test]
    fn distinct_paths_and_fact_masks_through_pinned_packages() {
        use CommandReviewKind::*;
        let mut w = [0.0_f32; COUNT];
        w[1] = 2.0;
        w[CHANNEL_SIZE + 2] = 3.0;
        w[CROSS_START + 1] = 1.0;
        w[CROSS_START + 9] = 1.0;
        w[CROSS_START + 17] = 1.0;
        w[CROSS_START + 34] = 5.0;
        w[HEAD_START + 2*9 + 1] = 1.0;
        // A large learned score cannot invent a truncated output.
        w[HEAD_START + 3*9] = 5000.0;
        let mut bytes = MAGIC.to_vec();
        for x in w { bytes.extend_from_slice(&x.to_le_bytes()); }
        let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let scope = ContentDigest::of(b"synthetic second stage");
        let pin = PackagePin {
            interface: ContentDigest::of(COMMAND_COGNITION_INTERFACE_V1),
            weights: ContentDigest::of(bytes),
        };
        let model = NativeModel::<CommandCognitionCpu>::default();
        model.start(pin, COMMAND_COGNITION_INTERFACE_V1, bytes, scope, command_cognition_cpu_v1_factory).unwrap();
        let output = model.infer_pinned(scope, pin, fixture()).unwrap();
        assert_eq!(output.rows().len(), 2);
        let row = &output.rows()[0];
        assert_eq!(row.score(InspectContradiction), Some(9.0));
        assert_eq!(row.score(InspectTruncation), None);
        assert!(row.score(InspectTemporalDifference).is_some());
        assert!(row.score(InspectCoverage).is_some());
        assert!(row.score(InspectProcessFailure).is_some());
        assert!(output.rows()[1].score(InspectCoverage).is_some());
        assert_eq!(output.rows()[1].score(InspectContradiction), None);
        assert_eq!(output.rows()[1].score(InspectTemporalDifference), None);
        assert!(matches!(model.infer_pinned_cancellable(scope, pin, fixture(), || true), Err(Error::Cancelled)));
        model.stop().unwrap();
        let wrong_pin = PackagePin { interface: ContentDigest::of(COMMAND_EVIDENCE_INTERFACE_V1), ..pin };
        assert_eq!(model.start(wrong_pin, COMMAND_EVIDENCE_INTERFACE_V1, bytes, scope,
            command_cognition_cpu_v1_factory), Err(Error::PackageMismatch));
        assert!(CommandCognitionCpu::decode(&bytes[..bytes.len()-1]).is_err());
    }
}

//! Optional neural feature strand for independently observed command evidence.
//! Current and predecessor paths have distinct parameters and are exposed
//! separately before fusion. No logits, truth claims, grants or actions.
use harw_native_model::{Cancellation, Engine, Error, VerifiedPackage};
use harw_plan_bridge::native_work_state::command_evidence::{
    CommandEvidenceInput, CommandEvidenceRow, CommandObligationKind,
};

pub const COMMAND_EVIDENCE_INTERFACE_V1: &[u8] =
    b"harwness.command-evidence/v1:CommandEvidenceInput->CommandEvidenceEmbeddings;factory/v1:VerifiedPackage->CommandEvidenceCpu";
/// Exact host projection interface; this is not the bare encoder output.
pub const COMMAND_EVIDENCE_PAIRING_INTERFACE_V1: &[u8] =
    b"harwness.command-pairing/v1:CommandEvidenceInput+CommandEvidenceEmbeddings+RecheckedProjection->CommandEvidenceCognitionInput";
const MAGIC: &[u8; 8] = b"HWCEV001";
const WIDTH: usize = 8;
const CHANNEL_SIZE: usize = 15 * WIDTH;
const FUSION_START: usize = 2 * CHANNEL_SIZE;
const COUNT: usize = FUSION_START + 19 * WIDTH;

/// Opaque untrained architecture. The compiler must explicitly choose and
/// pin supplied weights; no ambient registry entry or product is installed.
pub struct CommandEvidenceCpu {
    weights: [f32; COUNT],
}

#[derive(Clone, PartialEq)]
pub struct CommandEvidenceEmbedding {
    current: [f64; WIDTH],
    prior: [f64; WIDTH],
    fused: [f64; WIDTH],
}
impl CommandEvidenceEmbedding {
    pub fn current(&self) -> &[f64; WIDTH] { &self.current }
    pub fn prior(&self) -> &[f64; WIDTH] { &self.prior }
    pub fn fused(&self) -> &[f64; WIDTH] { &self.fused }
}

#[derive(Clone, PartialEq)]
pub struct CommandEvidenceEmbeddings(Vec<CommandEvidenceEmbedding>);
impl CommandEvidenceEmbeddings {
    /// Original command order. No aggregation over the Goal or loss of the
    /// distinction between invariant and criterion within the input owner.
    pub fn rows(&self) -> &[CommandEvidenceEmbedding] { &self.0 }

    /// Canonical anonymous encoder egress pin: row count, then exact LE
    /// f64 bits for current/prior/fused channels in original order.
    /// No source identity, grants, or raw command are included here.
    pub fn payload_digest(&self) -> std::io::Result<harw_digest::ContentDigest> {
        harw_digest::ContentDigest::of_domain_stream("harw.command-evidence-egress/v1", |writer| {
            writer.write_all(&(self.0.len() as u64).to_le_bytes())?;
            for row in &self.0 {
                for value in row.current.iter().chain(&row.prior).chain(&row.fused) {
                    writer.write_all(&value.to_le_bytes())?;
                }
            }
            Ok(())
        })
    }
}

/// Anonymous, typed cognition input for an independent downstream strand.
/// This does not change the V1 encoder request, response, or weight format.
/// Factual observation channels remain separate from learned embeddings,
/// so a collapsed/zero embedding cannot erase absence or contradiction.
pub struct CommandEvidenceCognitionInput {
    facts: CommandEvidenceInput,
    embeddings: CommandEvidenceEmbeddings,
}

impl CommandEvidenceCognitionInput {
    /// The physical host must prove that `before` is the input of this
    /// specific inference and `after` its bounded same-source readback.
    /// This pure check only compares their anonymous projections; it is
    /// not source provenance, a model authorization, or evidence of truth.
    /// Reject a changed projection even with the same row count or vectors.
    pub fn from_rechecked_projection(
        before: CommandEvidenceInput,
        after: &CommandEvidenceInput,
        embeddings: CommandEvidenceEmbeddings,
    ) -> Result<Self, Error> {
        if &before != after || before.rows().is_empty()
            || before.rows().len() != embeddings.rows().len()
            || embeddings.rows().iter().any(|row|
                row.current.iter().chain(&row.prior).chain(&row.fused)
                    .any(|value| !value.is_finite()))
        {
            return Err(Error::Unavailable);
        }
        Ok(Self { facts: before, embeddings })
    }

    pub fn facts(&self) -> &CommandEvidenceInput { &self.facts }
    pub fn embeddings(&self) -> &CommandEvidenceEmbeddings { &self.embeddings }

    /// Different identifier from bare encoder egress. Bind the exact
    /// factual kind and independent current/prior six-count vectors in
    /// order, and the complete learned egress digest. Relation/coverage
    /// masks are deterministic from these stored counts. No identities,
    /// raw source, paths or model authority enter the numeric payload pin.
    pub fn payload_digest(&self) -> std::io::Result<harw_digest::ContentDigest> {
        let vectors=self.embeddings.payload_digest()?;
        harw_digest::ContentDigest::of_domain_stream("harw.command-cognition-ingress/v1", |writer| {
            writer.write_all(&(self.facts.rows().len() as u64).to_le_bytes())?;
            for row in self.facts.rows() {
                writer.write_all(&[match row.kind() {
                    CommandObligationKind::Criterion=>0,
                    CommandObligationKind::Invariant=>1,
                }])?;
                for count in row.current().counts().into_iter().chain(row.prior().counts()) {
                    writer.write_all(&count.to_le_bytes())?;
                }
            }
            writer.write_all(vectors.as_bytes())?;
            Ok(())
        })
    }

    /// Original obligation order; the matching factual row is inseparable
    /// from its anonymous current/prior/fused output when traversing pairs.
    /// No pooling over unrelated criteria or invariants.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = (&CommandEvidenceRow, &CommandEvidenceEmbedding)> {
        self.facts.rows().iter().zip(self.embeddings.rows())
    }
}

/// Selected package factory, not a live owner or inference authorization.
pub fn command_evidence_cpu_v1_factory(
    package: VerifiedPackage<'_>,
) -> Result<CommandEvidenceCpu, Error> {
    if package.interface() != COMMAND_EVIDENCE_INTERFACE_V1 {
        return Err(Error::PackageMismatch);
    }
    CommandEvidenceCpu::decode(package.weights())
}

impl CommandEvidenceCpu {
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != MAGIC.len() + COUNT * 4 || !bytes.starts_with(MAGIC) {
            return Err(Error::PackageMismatch);
        }
        let mut weights = [0.0; COUNT];
        for (out, chunk) in weights.iter_mut().zip(bytes[MAGIC.len()..].chunks_exact(4)) {
            let raw = <[u8; 4]>::try_from(chunk).map_err(|_| Error::PackageMismatch)?;
            *out = f32::from_le_bytes(raw);
            if !out.is_finite() || out.abs() > 10_000.0 {
                return Err(Error::PackageMismatch);
            }
        }
        Ok(Self { weights })
    }
}

fn layer<const N: usize>(weights: &[f32], inputs: [f64; N]) -> [f64; WIDTH] {
    std::array::from_fn(|j| {
        let row = &weights[j * (N + 1)..(j + 1) * (N + 1)];
        let mut value = f64::from(row[0]);
        for (w, x) in row[1..].iter().zip(inputs) {
            value += f64::from(*w) * x;
        }
        value.max(0.0)
    })
}

fn check_cancel(cancel: &Cancellation) -> Result<(), Error> {
    if cancel.requested() { Err(Error::Cancelled) } else { Ok(()) }
}

impl Engine for CommandEvidenceCpu {
    type Request = CommandEvidenceInput;
    type Response = CommandEvidenceEmbeddings;
    fn infer(&self, request: Self::Request, cancel: &Cancellation) -> Result<Self::Response, Error> {
        check_cancel(cancel)?;
        let mut output = Vec::with_capacity(request.rows().len());
        for row in request.rows() {
            check_cancel(cancel)?;
            let current = layer(&self.weights[..CHANNEL_SIZE], row.current().features().map(f64::from));
            let prior = layer(&self.weights[CHANNEL_SIZE..FUSION_START], row.prior().features().map(f64::from));
            let mut input = [0.0; 2 * WIDTH + 2];
            input[..WIDTH].copy_from_slice(&current);
            input[WIDTH..2*WIDTH].copy_from_slice(&prior);
            input[2*WIDTH + match row.kind() {
                CommandObligationKind::Criterion => 0,
                CommandObligationKind::Invariant => 1,
            }] = 1.0;
            let fused = layer(&self.weights[FUSION_START..], input);
            if current.iter().chain(&prior).chain(&fused).any(|x| !x.is_finite()) {
                return Err(Error::Unavailable);
            }
            output.push(CommandEvidenceEmbedding { current, prior, fused });
        }
        check_cancel(cancel)?;
        Ok(CommandEvidenceEmbeddings(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel, PackagePin};
    use harw_plan_bridge::native_work_state::command_evidence::{
        CommandObservation, EvidenceEpoch,
    };
    use harw_plan_bridge::verify_exec::{NativeExpectation, RetainedProcessDisposition};

    fn fixture() -> (Vec<u8>, CommandEvidenceInput) {
        use CommandObligationKind::Invariant;
        use CommandObservation::{Retained, Unavailable};
        use EvidenceEpoch::{ExactGoalRevision as Now, PriorGoalRevision as Before};
        use NativeExpectation::{Met, Violated};
        use RetainedProcessDisposition::{Failed, Succeeded};
        let mut w = [0.0_f32; COUNT];
        w[1] = 2.0;
        w[CHANNEL_SIZE + 2] = 3.0;
        w[FUSION_START + 1] = 1.0;
        w[FUSION_START + 9] = 1.0;
        w[FUSION_START + 18] = 5.0;
        w[15 + 14] = 1.0;
        w[CHANNEL_SIZE + 15 + 11] = 1.0;
        let mut bytes = MAGIC.to_vec();
        for x in w { bytes.extend_from_slice(&x.to_le_bytes()); }
        let input = CommandEvidenceInput::from_observations(&[Invariant], [
            (0, Now, Retained { expectation: Met, process: Failed, output_truncated: false }),
            (0, Now, Unavailable),
            (0, Now, Unavailable),
            (0, Before, Retained { expectation: Violated, process: Succeeded, output_truncated: false }),
            (0, Before, Retained { expectation: Violated, process: Failed, output_truncated: false }),
        ]).unwrap();
        (bytes, input)
    }

    #[test]
    fn exact_reference_fixture_through_verified_package() {
        let (bytes, input) = fixture();
        let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let scope = ContentDigest::of(b"synthetic command coverage fixture");
        let pin = PackagePin {
            interface: ContentDigest::of(COMMAND_EVIDENCE_INTERFACE_V1),
            weights: ContentDigest::of(bytes),
        };
        let model = NativeModel::<CommandEvidenceCpu>::default();
        model.start(pin, COMMAND_EVIDENCE_INTERFACE_V1, bytes, scope, command_evidence_cpu_v1_factory).unwrap();
        let embedded = model.infer_pinned(scope, pin, input.clone()).unwrap();
        let row = &embedded.rows()[0];
        assert_eq!(*row.current(), [2.,0.,0.,0.,0.,0.,0.,0.]);
        assert_eq!(*row.prior(), [6.,0.,0.,0.,0.,0.,0.,0.]);
        assert_eq!(*row.fused(), [13.,0.,0.,0.,0.,0.,0.,0.]);
        assert!(matches!(model.infer_pinned_cancellable(scope, pin, input, || true), Err(Error::Cancelled)));
        model.stop().unwrap();
        let wrong = b"foreign/v1";
        let wrong_pin = PackagePin { interface: ContentDigest::of(wrong), ..pin };
        assert_eq!(model.start(wrong_pin, wrong, bytes, scope, command_evidence_cpu_v1_factory), Err(Error::PackageMismatch));
    }

    #[test]
    fn paired_payload_pins_include_facts_and_order(){
        use CommandObligationKind::{Criterion,Invariant};
        use EvidenceEpoch::ExactGoalRevision;
        use CommandObservation::{Retained,Unavailable};
        use NativeExpectation::Met;
        use RetainedProcessDisposition::Succeeded;
        let support=Retained{expectation:Met,process:Succeeded,output_truncated:false};
        let first=CommandEvidenceInput::from_observations(&[Criterion,Invariant],[
            (0,ExactGoalRevision,support),(1,ExactGoalRevision,Unavailable)]).unwrap();
        let reordered=CommandEvidenceInput::from_observations(&[Invariant,Criterion],[
            (1,ExactGoalRevision,support),(0,ExactGoalRevision,Unavailable)]).unwrap();
        let missing=CommandEvidenceInput::from_observations(&[Criterion,Invariant],[
            (0,ExactGoalRevision,support)]).unwrap();
        let row=CommandEvidenceEmbedding{current:[0.;WIDTH],prior:[0.;WIDTH],fused:[0.;WIDTH]};
        let hidden=CommandEvidenceEmbeddings(vec![row;2]);
        let bare=hidden.payload_digest().unwrap();
        let a=CommandEvidenceCognitionInput::from_rechecked_projection(first.clone(),&first,hidden.clone()).unwrap();
        let b=CommandEvidenceCognitionInput::from_rechecked_projection(reordered.clone(),&reordered,hidden.clone()).unwrap();
        let c=CommandEvidenceCognitionInput::from_rechecked_projection(missing.clone(),&missing,hidden.clone()).unwrap();
        assert_eq!(a.embeddings().payload_digest().unwrap(),bare);
        assert_eq!(b.embeddings().payload_digest().unwrap(),bare);
        assert_ne!(a.payload_digest().unwrap(),bare);
        assert_ne!(a.payload_digest().unwrap(),b.payload_digest().unwrap());
        assert_ne!(a.payload_digest().unwrap(),c.payload_digest().unwrap());
        assert_eq!(a.payload_digest().unwrap(),a.payload_digest().unwrap());
        let mut changed=hidden;
        changed.0[1].prior[0]=1.;
        let d=CommandEvidenceCognitionInput::from_rechecked_projection(first.clone(),&first,changed).unwrap();
        assert_ne!(a.embeddings().payload_digest().unwrap(),d.embeddings().payload_digest().unwrap());
        assert_ne!(a.payload_digest().unwrap(),d.payload_digest().unwrap());
    }

    #[test]
    fn paired_cognition_preserves_facts_despite_equal_embeddings() {
        use harw_plan_bridge::native_work_state::command_evidence::{
            EvidenceCoverage, EvidenceRelation,
        };
        use CommandObligationKind::{Criterion, Invariant};
        use EvidenceEpoch::{ExactGoalRevision as Now, PriorGoalRevision as Before};
        use CommandObservation::{Retained, Unavailable};
        use NativeExpectation::{Met, Violated};
        use RetainedProcessDisposition::Succeeded;
        let support = Retained { expectation: Met, process: Succeeded, output_truncated: false };
        let contradiction = Retained { expectation: Violated, process: Succeeded, output_truncated: false };
        let facts = CommandEvidenceInput::from_observations(&[Criterion, Invariant, Criterion], [
            (0, Now, support), (0, Before, contradiction), (1, Now, contradiction),
            (1, Before, Unavailable), (2, Before, support),
        ]).unwrap();
        let same_count_changed = CommandEvidenceInput::from_observations(&[Criterion, Invariant, Criterion], [
            (0, Now, contradiction), (0, Before, support), (1, Now, support),
            (1, Before, Unavailable), (2, Before, support),
        ]).unwrap();
        let zero = CommandEvidenceEmbedding { current: [0.; WIDTH], prior: [0.; WIDTH], fused: [0.; WIDTH] };
        let hidden = CommandEvidenceEmbeddings(vec![zero.clone(); 3]);
        assert!(CommandEvidenceCognitionInput::from_rechecked_projection(
            facts.clone(), &same_count_changed, hidden.clone()).is_err());
        assert!(CommandEvidenceCognitionInput::from_rechecked_projection(
            facts.clone(), &facts, CommandEvidenceEmbeddings(vec![zero.clone(); 2])).is_err());
        let mut malformed = hidden.clone();
        malformed.0[1].prior[0] = f64::NAN;
        assert!(CommandEvidenceCognitionInput::from_rechecked_projection(
            facts.clone(), &facts, malformed).is_err());
        let paired = CommandEvidenceCognitionInput::from_rechecked_projection(
            facts.clone(), &facts, hidden).unwrap();
        let rows: Vec<_> = paired.rows().collect();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|(_, embedded)| *embedded == &zero));
        assert_eq!(rows[0].0.kind(), Criterion);
        assert_eq!(rows[1].0.kind(), Invariant);
        assert_eq!(rows[0].0.current().relation(), EvidenceRelation::Supports);
        assert_eq!(rows[0].0.prior().relation(), EvidenceRelation::Contradicts);
        assert_eq!(rows[1].0.current().relation(), EvidenceRelation::Contradicts);
        assert_eq!(rows[1].0.prior().coverage(), EvidenceCoverage::Unavailable);
        assert_eq!(rows[2].0.current().coverage(), EvidenceCoverage::NoRecords);
        assert_eq!(rows[2].0.prior().relation(), EvidenceRelation::Supports);
        let empty = CommandEvidenceInput::from_observations(&[], []).unwrap();
        assert!(CommandEvidenceCognitionInput::from_rechecked_projection(empty.clone(),
            &empty, CommandEvidenceEmbeddings(vec![])).is_err());
    }

    #[test]
    fn empty_input_and_malformed_weights() {
        let (mut bytes, _) = fixture();
        let model = CommandEvidenceCpu::decode(&bytes).unwrap();
        let input = CommandEvidenceInput::from_observations(&[], []).unwrap();
        assert!(model.infer(input, &Cancellation::default()).unwrap().rows().is_empty());
        assert!(CommandEvidenceCpu::decode(&bytes[..bytes.len()-1]).is_err());
        bytes[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert!(CommandEvidenceCpu::decode(&bytes).is_err());
    }
}

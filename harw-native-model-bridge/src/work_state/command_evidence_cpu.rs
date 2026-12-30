//! Optional neural feature strand for independently observed command evidence.
//! Current and predecessor paths have distinct parameters and are exposed
//! separately before fusion. No logits, truth claims, grants or actions.
use harw_native_model::{Cancellation, Engine, Error, VerifiedPackage};
use harw_plan_bridge::native_work_state::command_evidence::{
    CommandEvidenceInput, CommandObligationKind,
};

pub const COMMAND_EVIDENCE_INTERFACE_V1: &[u8] =
    b"harwness.command-evidence/v1:CommandEvidenceInput->CommandEvidenceEmbeddings;factory/v1:VerifiedPackage->CommandEvidenceCpu";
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
}

/// Selected package factory, not a live owner or inference authorization.
pub fn command_evidence_cpu_v1_factory(
    package: VerifiedPackage<'static>,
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

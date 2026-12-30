//! Optional portable CPU engine for the existing text-free WorkStateV1 ABI.
//! The distinct HWGNN001 payload describes a new, untrained architecture;
//! it does not interpret any historical model's weights. Only a selected
//! verified package can construct an engine; this is not an installed host.
use super::{ErasedWorkEngine, NativeWorkAdvice};
use harw_native_model::{Cancellation, Engine, Error, VerifiedPackage};
use harw_plan_bridge::native_work_state::NativeWorkState;

const INTERFACE: &[u8] =
    b"harwness.work-state/v1:NativeWorkState->NativeWorkAdvice;factory/v1:VerifiedPackage->ErasedWorkEngine";
const SCHEMA: &str = "harw.work-state.advice-input/v1";
const MAGIC: &[u8; 8] = b"HWGNN001";
const WIDTH: usize = 16;
const NODE_END: usize = 25 * WIDTH;
const RELATION_END: usize = NODE_END + 49 * WIDTH;
const GLOBAL_END: usize = RELATION_END + 16 * WIDTH;
const FUSION_END: usize = GLOBAL_END + 33 * WIDTH;
const COUNT: usize = FUSION_END + 17 * 10;

struct GraphCpu {
    weights: [f32; COUNT],
}

/// Explicit compiler/host factory choice. There are no default weights,
/// implicit registry entries, source reads, permissions or model activation.
pub fn graph_cpu_v1_factory(package: VerifiedPackage<'static>) -> Result<ErasedWorkEngine, Error> {
    if package.interface() != INTERFACE {
        return Err(Error::PackageMismatch);
    }
    Ok(ErasedWorkEngine::new(GraphCpu::decode(package.weights())?))
}

impl GraphCpu {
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

    fn scores(&self, state: &NativeWorkState, cancel: &Cancellation) -> Result<[f64; 10], Error> {
        check_cancel(cancel)?;
        let count = validate(state)?;
        let mut node = [[0.0; WIDTH]; 6];
        for (i, features) in state.nodes.iter().enumerate() {
            if state.present[i] {
                node[i] = layer(&self.weights[..NODE_END], features.map(f64::from), true);
            }
            check_cancel(cancel)?;
        }
        let mut pooled = [0.0; WIDTH];
        for i in 0..6 {
            if !state.present[i] {
                continue;
            }
            let mut relation = [0.0; 3 * WIDTH];
            relation[..WIDTH].copy_from_slice(&node[i]);
            for (j, neighbor) in node.iter().enumerate() {
                if state.dependencies[i][j] == 1.0 {
                    for (k, value) in neighbor.iter().enumerate() {
                        relation[WIDTH + k] += *value;
                    }
                }
                if state.dependencies[j][i] == 1.0 {
                    for (k, value) in neighbor.iter().enumerate() {
                        relation[2 * WIDTH + k] += *value;
                    }
                }
            }
            let related: [f64; WIDTH] =
                layer(&self.weights[NODE_END..RELATION_END], relation, true);
            for (acc, value) in pooled.iter_mut().zip(related) {
                *acc += value;
            }
            check_cancel(cancel)?;
        }
        let mut fusion = [0.0; 2 * WIDTH];
        for (out, value) in fusion[..WIDTH].iter_mut().zip(pooled) {
            *out = value / count as f64;
        }
        let global: [f64; WIDTH] = layer(
            &self.weights[RELATION_END..GLOBAL_END], state.global.map(f64::from), true,
        );
        fusion[WIDTH..].copy_from_slice(&global);
        check_cancel(cancel)?;
        let hidden: [f64; WIDTH] = layer(&self.weights[GLOBAL_END..FUSION_END], fusion, true);
        let scores: [f64; 10] = layer(&self.weights[FUSION_END..], hidden, false);
        check_cancel(cancel)?;
        if scores.iter().any(|x| !x.is_finite()) {
            return Err(Error::Unavailable);
        }
        Ok(scores)
    }
}

fn layer<const N: usize, const M: usize>(
    weights: &[f32], inputs: [f64; N], relu: bool,
) -> [f64; M] {
    // All lengths are fixed by the internal offsets, not supplied by a pack.
    std::array::from_fn(|j| {
        let row = &weights[j * (N + 1)..(j + 1) * (N + 1)];
        let mut sum = f64::from(row[0]);
        for (w, x) in row[1..].iter().zip(inputs) {
            sum += f64::from(*w) * x;
        }
        if relu { sum.max(0.0) } else { sum }
    })
}

fn check_cancel(cancel: &Cancellation) -> Result<(), Error> {
    if cancel.requested() { Err(Error::Cancelled) } else { Ok(()) }
}

fn validate(state: &NativeWorkState) -> Result<usize, Error> {
    let count = state.present.iter().filter(|&&p| p).count();
    if state.schema != SCHEMA || count == 0
        || state.nodes.iter().flatten().chain(&state.global)
            .any(|x| !x.is_finite() || x.abs() > 100_000.0)
    {
        return Err(Error::Unavailable);
    }
    for i in 0..6 {
        if !state.present[i] && state.nodes[i].iter().any(|&x| x != 0.0) {
            return Err(Error::Unavailable);
        }
        for j in 0..6 {
            let edge = state.dependencies[i][j];
            if (edge != 0.0 && edge != 1.0)
                || (edge == 1.0 && (i == j || !state.present[i] || !state.present[j]))
            {
                return Err(Error::Unavailable);
            }
        }
    }
    // A six-node DAG can always be stripped of its roots in six passes.
    let mut pending = state.present;
    for _ in 0..6 {
        let before = pending;
        for i in 0..6 {
            if before[i] && !(0..6).any(|j| before[j] && state.dependencies[i][j] == 1.0) {
                pending[i] = false;
            }
        }
        if !pending.iter().any(|&p| p) {
            return Ok(count);
        }
        if pending == before {
            break;
        }
    }
    Err(Error::Unavailable)
}

fn advice(scores: [f64; 10]) -> NativeWorkAdvice {
    use NativeWorkAdvice::*;
    let labels = [
        Abstain, ReviewDelegate, ReviewContinue, ReviewRespawn, ReviewVerification,
        ReviewJudge, ReviewCompletion, ReviewEscalation, ReviewGiveUp, WaitOrTerminal,
    ];
    let mut best = 0;
    let mut tied = false;
    for i in 1..scores.len() {
        if scores[i] > scores[best] {
            best = i;
            tied = false;
        } else if scores[i] == scores[best] {
            tied = true;
        }
    }
    if tied { Abstain } else { labels[best] }
}

impl Engine for GraphCpu {
    type Request = NativeWorkState;
    type Response = NativeWorkAdvice;
    fn infer(&self, request: Self::Request, cancel: &Cancellation) -> Result<Self::Response, Error> {
        let result = advice(self.scores(&request, cancel)?);
        check_cancel(cancel)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_digest::ContentDigest;
    use harw_native_model::{NativeModel, PackagePin};

    fn fixture() -> (Vec<u8>, NativeWorkState) {
        let mut w = [0.0_f32; COUNT];
        w[1] = 1.0;
        w[NODE_END + 1] = 1.0;
        w[NODE_END + 49 + 17] = 2.0;
        w[NODE_END + 2 * 49 + 33] = 3.0;
        w[RELATION_END + 1] = 1.0;
        for i in 0..3 {
            w[GLOBAL_END + i * 33 + 1 + i] = 1.0;
            w[FUSION_END + (i + 1) * 17 + 1 + i] = 1.0;
        }
        w[GLOBAL_END + 3 * 33 + 17] = 1.0;
        w[FUSION_END + 4 * 17 + 4] = 1.0;
        let mut bytes = MAGIC.to_vec();
        for x in w { bytes.extend_from_slice(&x.to_le_bytes()); }
        let mut state = NativeWorkState {
            schema: SCHEMA, nodes: [[0.0; 24]; 6], dependencies: [[0.0; 6]; 6],
            present: [true, true, false, false, false, false], global: [0.0; 15],
        };
        state.nodes[0][0] = 2.0;
        state.nodes[1][0] = 6.0;
        state.dependencies[1][0] = 1.0;
        state.global[0] = 9.0;
        (bytes, state)
    }

    #[test]
    fn exact_directional_and_global_paths_match_reference_fixture() {
        let (bytes, mut state) = fixture();
        let model = GraphCpu::decode(&bytes).unwrap();
        let cancel = Cancellation::default();
        assert_eq!(model.scores(&state, &cancel).unwrap(), [0.,4.,2.,9.,9.,0.,0.,0.,0.,0.]);
        assert_eq!(model.infer(state.clone(), &cancel).unwrap(), NativeWorkAdvice::Abstain);
        state.dependencies[1][0] = 0.0;
        state.dependencies[0][1] = 1.0;
        assert_eq!(model.scores(&state, &cancel).unwrap(), [0.,4.,6.,3.,9.,0.,0.,0.,0.,0.]);
        assert_eq!(model.infer(state, &cancel).unwrap(), NativeWorkAdvice::ReviewVerification);
    }

    #[test]
    fn masked_permutation_and_malformed_inputs() {
        let (bytes, mut state) = fixture();
        let model = GraphCpu::decode(&bytes).unwrap();
        let cancel = Cancellation::default();
        let order = [4,1,3,5,0,2];
        let reordered = NativeWorkState {
            schema: SCHEMA,
            nodes: order.map(|i| state.nodes[i]),
            dependencies: order.map(|i| order.map(|j| state.dependencies[i][j])),
            present: order.map(|i| state.present[i]),
            global: state.global,
        };
        assert_eq!(model.scores(&state, &cancel), model.scores(&reordered, &cancel));
        state.nodes[2][0] = 1.0;
        assert_eq!(model.scores(&state, &cancel), Err(Error::Unavailable));
        state.nodes[2][0] = 0.0;
        state.dependencies[0][1] = 1.0;
        assert_eq!(model.scores(&state, &cancel), Err(Error::Unavailable));
        state.dependencies[0][1] = 0.0;
        state.dependencies[0][2] = 1.0;
        assert_eq!(model.scores(&state, &cancel), Err(Error::Unavailable));
    }

    #[test]
    fn factory_requires_verified_interface_and_layout() {
        let (bytes, state) = fixture();
        // Fixture allocation only, never a compiled default weight package.
        let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let scope = ContentDigest::of(b"synthetic graph fixture");
        let pin = PackagePin {
            interface: ContentDigest::of(INTERFACE),
            weights: ContentDigest::of(bytes),
        };
        let model = NativeModel::<ErasedWorkEngine>::default();
        model.start(pin, INTERFACE, bytes, scope, graph_cpu_v1_factory).unwrap();
        assert_eq!(model.infer(scope, state.clone()).unwrap(), NativeWorkAdvice::Abstain);
        // The real slot supplies the cooperative cancellation probe to the engine.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert_eq!(model.infer_pinned_cancellable(scope, pin, state, move || {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 5
        }), Err(Error::Cancelled));
        model.stop().unwrap();
        let foreign = b"foreign/v1";
        let wrong = PackagePin { interface: ContentDigest::of(foreign), ..pin };
        assert_eq!(model.start(wrong, foreign, bytes, scope, graph_cpu_v1_factory), Err(Error::PackageMismatch));
        assert!(GraphCpu::decode(&bytes[..bytes.len()-1]).is_err());
        let mut invalid = bytes.to_vec();
        invalid[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(GraphCpu::decode(&invalid).is_err());
    }
}

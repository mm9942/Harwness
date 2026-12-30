//! Versioned declaration of model-internal signal pathways, separate from the
//! original model pack and direct-context ABIs. A checked graph proves the
//! declared topology and the selected compiled bindings only. It never grants
//! access, starts a worker, interprets a signal, or proves live execution.
use super::{ArtifactDigest, Requirement, canonical_json};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphSchema {
    #[serde(rename = "harwness.signal-graph/v1")]
    V1,
}

/// Semantic identity is independent of tensor width, representation, host and
/// whether the selected implementation uses any neural computation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StrandKind {
    SignalRecognition, Intent, EntityResolution, Temporal, Explorer, Relevance,
    EvidenceRelation, Causality, Dependency, Contradiction, Recall, Consolidation,
    Generalization, GoalProgress, PlanAdaptation, WorkState, ToolSelection,
    Resource, Delegation, OutcomeReview, ErrorLearning, Escalation, Anomaly,
    InformationFlow, SelfEvaluation, DensityBoiling, MemoryContextReview, DreamContextReview,
    ToolDiscovery, ToolSchemaBinding, ToolArgumentPlanning, InvocationEligibility,
    DelegationEligibility, DelegationGrantReview, ElevationRequestReview, ShellExecutionReview,
    JobAdmission, JobLifecycle, ExecutionReceipt, WorkbenchContext, WorkbenchEffectReview,
    ModelRouting, InformationPriority, InformationGap, HypothesisFormation, HypothesisComparison,
    ConsistencyReview, AnomalyAssessment, NextAction, InformationSynthesis, EvidenceQuality,
    CounterexampleSearch,
    Aggregation, DistributionAnalysis, TrendDetection, TendencyAssessment, OutcomeRate,
    EfficiencyAssessment, RegressionDetection, ResonanceAssessment, CoverageAssessment,
    CrossSourceCorrelation, UncertaintyAssessment, DataQuality, BaselineComparison,
    ChangePointDetection,
    EvidenceMemoryReview, EvidenceDreamReview, EvidenceWorkReview, CommandEvidenceEncoding, LocalMemoryFeatureEncoding, LocalDreamFeedbackEncoding, LocalDiaryDensityEncoding, LocalWorkbenchDensityEncoding, LocalGoalHistoryEncoding, LocalPlanHistoryEncoding, LocalJobHistoryEncoding, CommandCognitionReview,
}

impl StrandKind {
    pub const ALL: [Self; 78] = [
        Self::SignalRecognition, Self::Intent, Self::EntityResolution,
        Self::Temporal, Self::Explorer, Self::Relevance, Self::EvidenceRelation,
        Self::Causality, Self::Dependency, Self::Contradiction, Self::Recall,
        Self::Consolidation, Self::Generalization, Self::GoalProgress,
        Self::PlanAdaptation, Self::WorkState, Self::ToolSelection, Self::Resource,
        Self::Delegation, Self::OutcomeReview, Self::ErrorLearning, Self::Escalation,
        Self::Anomaly, Self::InformationFlow, Self::SelfEvaluation, Self::DensityBoiling,
        Self::MemoryContextReview, Self::DreamContextReview,
        Self::ToolDiscovery,
        Self::ToolSchemaBinding,
        Self::ToolArgumentPlanning,
        Self::InvocationEligibility,
        Self::DelegationEligibility,
        Self::DelegationGrantReview,
        Self::ElevationRequestReview,
        Self::ShellExecutionReview,
        Self::JobAdmission,
        Self::JobLifecycle,
        Self::ExecutionReceipt,
        Self::WorkbenchContext,
        Self::WorkbenchEffectReview,
        Self::ModelRouting,
        Self::InformationPriority,
        Self::InformationGap,
        Self::HypothesisFormation,
        Self::HypothesisComparison,
        Self::ConsistencyReview,
        Self::AnomalyAssessment,
        Self::NextAction,
        Self::InformationSynthesis,
        Self::EvidenceQuality,
        Self::CounterexampleSearch,
        Self::Aggregation,
        Self::DistributionAnalysis,
        Self::TrendDetection,
        Self::TendencyAssessment,
        Self::OutcomeRate,
        Self::EfficiencyAssessment,
        Self::RegressionDetection,
        Self::ResonanceAssessment,
        Self::CoverageAssessment,
        Self::CrossSourceCorrelation,
        Self::UncertaintyAssessment,
        Self::DataQuality,
        Self::BaselineComparison,
        Self::ChangePointDetection,
        Self::EvidenceMemoryReview, Self::EvidenceDreamReview, Self::EvidenceWorkReview,
        Self::CommandEvidenceEncoding, Self::LocalMemoryFeatureEncoding, Self::LocalDreamFeedbackEncoding, Self::LocalDiaryDensityEncoding, Self::LocalWorkbenchDensityEncoding, Self::LocalGoalHistoryEncoding, Self::LocalPlanHistoryEncoding, Self::LocalJobHistoryEncoding, Self::CommandCognitionReview,
    ];

    /// Baseline activation for a product definition, not an instruction to run.
    /// No user turn needs to repeat these defaults. The product compiler may
    /// override them in a reviewed profile; the runtime must enforce budgets.
    #[must_use]
    pub const fn default_activation(self) -> Activation {
        match self {
            Self::Consolidation | Self::Generalization | Self::SelfEvaluation
            | Self::DensityBoiling => Activation::IdleWindow,
            Self::Explorer | Self::Recall | Self::ToolSelection | Self::MemoryContextReview
            | Self::DreamContextReview | Self::ToolDiscovery | Self::ToolSchemaBinding
            | Self::ToolArgumentPlanning | Self::WorkbenchContext | Self::ModelRouting
            | Self::HypothesisFormation | Self::HypothesisComparison | Self::NextAction
            | Self::InformationSynthesis | Self::CounterexampleSearch
            | Self::CrossSourceCorrelation | Self::BaselineComparison
            | Self::ResonanceAssessment | Self::EvidenceMemoryReview | Self::EvidenceDreamReview
            | Self::EvidenceWorkReview | Self::CommandEvidenceEncoding | Self::LocalMemoryFeatureEncoding | Self::LocalDreamFeedbackEncoding | Self::LocalDiaryDensityEncoding | Self::LocalWorkbenchDensityEncoding | Self::LocalGoalHistoryEncoding | Self::LocalPlanHistoryEncoding | Self::LocalJobHistoryEncoding | Self::CommandCognitionReview => Activation::OnDemand,
            _ => Activation::OnSignal,
        }
    }
}

/// Cross-cutting diagnostic candidates. A semantic inconsistency is not
/// necessarily a security finding, and a statistical deviation is not
/// by itself a contradiction. Any strand may report these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiagnosticKind {
    MissingObservation, Contradiction, TemporalMismatch, Ambiguity,
    UnexpectedTransition, DistributionShift, ResourceDeviation,
    InvalidBinding, InconsistentOutcome, Unknown,
}

/// Host-correlated observation reference. This describes a diagnostic
/// candidate, not an authenticated receipt, an alarm or an instruction.
/// A consumer still verifies the actual originating observation and policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticSignal {
    pub source: StrandKind,
    pub observation: ArtifactDigest,
    pub kind: DiagnosticKind,
}
impl DiagnosticSignal {
    #[must_use]
    pub fn matches(self, source: StrandKind, observation: ArtifactDigest) -> bool {
        self.source == source && self.observation == observation && nonzero(observation)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Activation { OnSignal, OnDemand, IdleWindow }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Processing {
    Deterministic, Neural, Hybrid,
    /// Existing ABI metadata does not establish how its factory computes.
    Unspecified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Timing { SameCycle, NextCycle }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub max_events_per_cycle: u32,
    pub max_millis_per_event: u32,
}

/// A legacy fixed budget keeps its original named-field wire shape. A
/// hosted Work strand instead inherits its actual admitted WorkDriver budget
/// (the existing owner enforces that budget); no invented wall-clock limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BudgetPolicy {
    Fixed(Budget),
    Inherited(HostBudget),
}
impl From<Budget> for BudgetPolicy {
    fn from(value: Budget) -> Self { Self::Fixed(value) }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostBudget { pub inherit: HostBudgetKind }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostBudgetKind {
    HostedWorkV1, LiveClaimWorkV1, RecallReviewV1, SessionContextReviewV1, DirectContextReviewV1,
    MemoryContextReviewV1, DreamContextReviewV1,
    EvidenceMemoryReviewV1, EvidenceDreamReviewV1, EvidenceWorkReviewV1, ToolSelectionReviewV1,
    CommandEvidenceEncodingV1, LocalMemoryFeatureEncodingV1, LocalDreamFeedbackEncodingV1, LocalDiaryDensityEncodingV1, LocalWorkbenchDensityEncodingV1, LocalGoalHistoryEncodingV1, LocalPlanHistoryEncodingV1, LocalJobHistoryEncodingV1, CommandCognitionReviewV1,
}
impl BudgetPolicy {
    fn valid(self, kind: StrandKind, activation: Activation) -> bool {
        match self {
            Self::Fixed(b) => b.max_events_per_cycle > 0 && b.max_millis_per_event > 0,
            Self::Inherited(HostBudget { inherit }) => activation == Activation::OnDemand
                && match inherit {
                    HostBudgetKind::HostedWorkV1 | HostBudgetKind::LiveClaimWorkV1 =>
                        kind == StrandKind::WorkState,
                    HostBudgetKind::RecallReviewV1 => kind == StrandKind::Recall,
                    HostBudgetKind::SessionContextReviewV1 | HostBudgetKind::DirectContextReviewV1 =>
                        kind == StrandKind::Relevance,
                    HostBudgetKind::MemoryContextReviewV1 => kind == StrandKind::MemoryContextReview,
                    HostBudgetKind::DreamContextReviewV1 => kind == StrandKind::DreamContextReview,
                    HostBudgetKind::EvidenceMemoryReviewV1 => kind == StrandKind::EvidenceMemoryReview,
                    HostBudgetKind::EvidenceDreamReviewV1 => kind == StrandKind::EvidenceDreamReview,
                    HostBudgetKind::EvidenceWorkReviewV1 => kind == StrandKind::EvidenceWorkReview,
                    HostBudgetKind::ToolSelectionReviewV1 => kind == StrandKind::ToolSelection,
                    HostBudgetKind::CommandEvidenceEncodingV1 => kind == StrandKind::CommandEvidenceEncoding,
                    HostBudgetKind::CommandCognitionReviewV1 => kind == StrandKind::CommandCognitionReview,
                    HostBudgetKind::LocalMemoryFeatureEncodingV1 => kind == StrandKind::LocalMemoryFeatureEncoding,
                    HostBudgetKind::LocalDreamFeedbackEncodingV1 => kind == StrandKind::LocalDreamFeedbackEncoding,
                    HostBudgetKind::LocalDiaryDensityEncodingV1 => kind == StrandKind::LocalDiaryDensityEncoding,
                    HostBudgetKind::LocalWorkbenchDensityEncodingV1 => kind == StrandKind::LocalWorkbenchDensityEncoding,
                    HostBudgetKind::LocalGoalHistoryEncodingV1 => kind == StrandKind::LocalGoalHistoryEncoding,
                    HostBudgetKind::LocalPlanHistoryEncodingV1 => kind == StrandKind::LocalPlanHistoryEncoding,
                    HostBudgetKind::LocalJobHistoryEncodingV1 => kind == StrandKind::LocalJobHistoryEncoding,
                },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub processing: Processing,
    /// Exact reviewed implementation/package pin, not a moving model name.
    pub implementation: ArtifactDigest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    pub from: StrandKind,
    /// Exact semantic wire contract of the producer that the receiver accepts.
    pub schema: ArtifactDigest,
    pub timing: Timing,
    pub requirement: Requirement,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Strand {
    pub kind: StrandKind,
    pub requirement: Requirement,
    pub activation: Activation,
    pub budget: BudgetPolicy,
    pub input_schema: ArtifactDigest,
    pub output_schema: ArtifactDigest,
    pub binding: Option<Binding>,
    pub inputs: Vec<Port>,
}

impl Strand {
    /// Product-author defaults, materialized as part of the reviewed graph.
    /// The caller sets actual schema and implementation pins, never fabricated
    /// placeholders for yet-unimplemented providers.
    #[must_use]
    pub fn product_default(kind: StrandKind, requirement: Requirement, budget: BudgetPolicy,
        input_schema: ArtifactDigest, output_schema: ArtifactDigest, binding: Option<Binding>) -> Self {
        Self { kind, requirement, activation: kind.default_activation(), budget,
            input_schema, output_schema, binding, inputs: Vec::new() }
    }

    /// The consumer's accepted producer contracts are independently pinned
    /// by its compiled inventory, not merely asserted by the graph.
    pub fn port_digest(&self) -> Result<ArtifactDigest, GraphError> {
        let v = serde_json::to_value(&self.inputs).map_err(|_| GraphError::Declaration)?;
        Ok(ArtifactDigest::of(&canonical_json(&v)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalGraph {
    pub schema: GraphSchema,
    pub owner: ArtifactDigest,
    pub strands: Vec<Strand>,
}

/// Trusted build inventory, not deserializable candidate metadata. Actual
/// linked factories, authenticated packages and live admission still belong
/// to their respective owners; do not reconstruct this from an untrusted IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Installed {
    pub kind: StrandKind,
    pub input_schema: ArtifactDigest,
    pub output_schema: ArtifactDigest,
    pub port_schema: ArtifactDigest,
    pub binding: Binding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphError {
    Pin, Declaration, Duplicate, Binding, Missing(StrandKind), Forbidden(StrandKind),
    PortSchema, Cycle,
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "incompatible signal graph ({self:?})")
    }
}
impl std::error::Error for GraphError {}

/// Non-wire, passive topology observation; explicitly not an activation.
#[derive(Clone)]
pub struct CheckedGraph {
    digest: ArtifactDigest,
    order: Vec<StrandKind>,
}
impl CheckedGraph {
    #[must_use]
    pub fn digest(&self) -> ArtifactDigest { self.digest }
    #[must_use]
    pub fn order(&self) -> &[StrandKind] { &self.order }
}

impl Installed {
    /// Exact existing combined ABI, with domain-separated endpoint IDs.
    /// No new codec or representation is inferred. Only a checked product
    /// owner may call this with its actual reviewed provider/interface.
    pub(crate) fn single_abi(kind: StrandKind, domain: &[u8], interface: &[u8],
        pack: ArtifactDigest, processing: Processing) -> Self {
        let endpoint = |direction: &[u8]| {
            let mut bytes = domain.to_vec();
            bytes.extend_from_slice(direction);
            bytes.extend_from_slice(interface);
            ArtifactDigest::of(&bytes)
        };
        Self {
            kind,
            input_schema: endpoint(b"/ingress/v1\0"),
            output_schema: endpoint(b"/egress/v1\0"),
            port_schema: ArtifactDigest::of(b"[]"),
            binding: Binding { processing, implementation: pack },
        }
    }
}

/// A real installed ABI and the existing owner fence it must inherit. This
/// is compiler-owned input, not a deserializable user request.
pub(crate) struct ProductStrand {
    pub installed: Installed,
    pub requirement: Requirement,
    pub budget_owner: HostBudgetKind,
}

/// Passive checked build profile shared across product families. Construction
/// requires actual independently checked inventory; no absent component is
/// declared installed. This token has no callable, grant or scheduler.
pub struct BoundProfile {
    graph: SignalGraph,
    checked: CheckedGraph,
    bytes: Vec<u8>,
}
impl BoundProfile {
    pub(crate) fn from_product(owner: ArtifactDigest, components: &[ProductStrand])
        -> Result<Self, GraphError> {
        let mut strands = Vec::with_capacity(components.len());
        let mut installed = Vec::with_capacity(components.len());
        for component in components {
            let i = component.installed;
            let mut strand = Strand::product_default(
                i.kind, component.requirement,
                BudgetPolicy::Inherited(HostBudget { inherit: component.budget_owner }),
                i.input_schema, i.output_schema, Some(i.binding),
            );
            strand.activation = Activation::OnDemand;
            strands.push(strand);
            installed.push(i);
        }
        let graph = SignalGraph::product_profile(owner, strands);
        let value = serde_json::to_value(&graph).map_err(|_| GraphError::Declaration)?;
        let bytes = canonical_json(&value);
        let checked = graph.check(owner, ArtifactDigest::of(&bytes), &installed)?;
        Ok(Self { graph, checked, bytes })
    }
    #[must_use]
    pub fn graph(&self) -> &SignalGraph { &self.graph }
    #[must_use]
    pub fn checked(&self) -> &CheckedGraph { &self.checked }
    #[must_use]
    pub fn bytes(&self) -> &[u8] { &self.bytes }
    /// Compare exact versioned profile bytes and independently selected digest.
    /// Does not authorize the underlying read or model execution.
    pub fn verify(&self, pin: ArtifactDigest, bytes: &[u8]) -> Result<(), GraphError> {
        if pin != self.checked.digest() || bytes != self.bytes.as_slice() {
            return Err(GraphError::Pin);
        }
        Ok(())
    }
}

fn nonzero(pin: ArtifactDigest) -> bool { pin.as_bytes() != &[0; 32] }

impl SignalGraph {
    /// Immutable product profile; per-turn declarations are not required.
    #[must_use]
    pub fn product_profile(owner: ArtifactDigest, mut strands: Vec<Strand>) -> Self {
        strands.sort_by_key(|s| s.kind);
        Self { schema: GraphSchema::V1, owner, strands }
    }

    pub fn digest(&self) -> Result<ArtifactDigest, GraphError> {
        let v = serde_json::to_value(self).map_err(|_| GraphError::Declaration)?;
        Ok(ArtifactDigest::of(&canonical_json(&v)))
    }

    /// Check an independently reviewed profile and compiled inventory.
    /// Required absence is refused, optional uninstalled edges remain absent,
    /// and explicit forbidden providers can never be selected. A NextCycle
    /// edge is not a same-cycle dependency; its epoch and bounded delivery
    /// must be checked by the future runtime owner.
    pub fn check(&self, expected_owner: ArtifactDigest, expected_graph: ArtifactDigest,
                 installed: &[Installed]) -> Result<CheckedGraph, GraphError> {
        if !nonzero(expected_owner) || self.owner != expected_owner
            || !nonzero(expected_graph) || self.digest()? != expected_graph {
            return Err(GraphError::Pin);
        }
        let mut nodes = BTreeMap::new();
        for n in &self.strands {
            if nodes.insert(n.kind, n).is_some() { return Err(GraphError::Duplicate); }
            if !nonzero(n.input_schema) || !nonzero(n.output_schema)
                || !n.budget.valid(n.kind, n.activation)
                || n.binding.is_some_and(|b| !nonzero(b.implementation)) {
                return Err(GraphError::Declaration);
            }
            if n.requirement == Requirement::Forbidden && (n.binding.is_some() || !n.inputs.is_empty()) {
                return Err(GraphError::Forbidden(n.kind));
            }
        }
        let mut actual = BTreeMap::new();
        for i in installed {
            if actual.insert(i.kind, i).is_some() { return Err(GraphError::Duplicate); }
            if !nodes.contains_key(&i.kind) { return Err(GraphError::Binding); }
        }
        let mut active = BTreeSet::new();
        for (&kind, n) in &nodes {
            let port_digest = n.port_digest()?;
            match (n.requirement, n.binding, actual.get(&kind)) {
                (Requirement::Forbidden, _, Some(_)) => return Err(GraphError::Forbidden(kind)),
                (Requirement::Required, None, _) | (Requirement::Required, _, None) =>
                    return Err(GraphError::Missing(kind)),
                (Requirement::Optional | Requirement::Forbidden, None, None) => {},
                (Requirement::Optional, Some(_), None) => return Err(GraphError::Missing(kind)),
                (Requirement::Required | Requirement::Optional, Some(b), Some(i))
                    if b == i.binding && n.input_schema == i.input_schema
                        && n.output_schema == i.output_schema
                        && port_digest == i.port_schema => { active.insert(kind); },
                _ => return Err(GraphError::Binding),
            }
        }
        let mut incoming = BTreeMap::<StrandKind, BTreeSet<StrandKind>>::new();
        for (&kind, n) in &nodes {
            let mut ports = BTreeSet::new();
            for p in &n.inputs {
                if !ports.insert((p.from, p.timing)) { return Err(GraphError::Duplicate); }
                if p.requirement == Requirement::Forbidden { return Err(GraphError::Declaration); }
                let source = nodes.get(&p.from).ok_or(GraphError::Missing(p.from))?;
                if !nonzero(p.schema) || p.schema != source.output_schema { return Err(GraphError::PortSchema); }
                if source.requirement == Requirement::Forbidden { return Err(GraphError::Forbidden(p.from)); }
                if active.contains(&kind) {
                    if !active.contains(&p.from) && p.requirement == Requirement::Required {
                        return Err(GraphError::Missing(p.from));
                    }
                    if active.contains(&p.from) && p.timing == Timing::SameCycle {
                        incoming.entry(kind).or_default().insert(p.from);
                    }
                }
            }
        }
        // A small fixed catalog: deterministic topological ordering without
        // depending on wire declaration order or starting any component.
        let mut remaining = active;
        let mut order = Vec::with_capacity(remaining.len());
        while !remaining.is_empty() {
            let ready = remaining.iter().copied().find(|k|
                incoming.get(k).is_none_or(|deps| deps.is_disjoint(&remaining)))
                .ok_or(GraphError::Cycle)?;
            remaining.remove(&ready);
            order.push(ready);
        }
        Ok(CheckedGraph { digest: expected_graph, order })
    }
}

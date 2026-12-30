//! Declaration tests: no model inference, runtime admission or authority.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{Requirement, signal_graph::*};

fn pin(text: &str) -> ArtifactDigest { ArtifactDigest::of(text.as_bytes()) }
fn node(kind: StrandKind) -> Strand {
    Strand {
        kind, requirement: Requirement::Required,
        activation: kind.default_activation(),
        budget: Budget { max_events_per_cycle: 2, max_millis_per_event: 10 }.into(),
        input_schema: pin("local ingress"),
        output_schema: pin(&format!("{kind:?} output")),
        binding: Some(Binding { processing: Processing::Hybrid, implementation: pin("implementation") }),
        inputs: vec![],
    }
}
fn graph() -> SignalGraph {
    let source = node(StrandKind::EvidenceRelation);
    let mut target = node(StrandKind::OutcomeReview);
    target.inputs.push(Port { from: source.kind, schema: source.output_schema,
        timing: Timing::SameCycle, requirement: Requirement::Required });
    SignalGraph { schema: GraphSchema::V1, owner: pin("owner"), strands: vec![source, target] }
}
fn check(graph: &SignalGraph) -> Result<CheckedGraph, GraphError> {
    let mut inventory = Vec::new();
    for s in &graph.strands {
        if let Some(binding) = s.binding {
            inventory.push(Installed { kind: s.kind, input_schema: s.input_schema, output_schema: s.output_schema,
                port_schema: s.port_digest()?, binding });
        }
    }
    graph.check(graph.owner, graph.digest()?, &inventory)
}

#[test]
fn catalog_distinguishes_all_78_families() {
    assert_eq!(StrandKind::ALL.len(), 78);
    assert_eq!(StrandKind::ALL.into_iter().collect::<std::collections::BTreeSet<_>>().len(), 78);
    assert_eq!(StrandKind::Consolidation.default_activation(), Activation::IdleWindow);
    assert_eq!(StrandKind::CommandEvidenceEncoding.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::CommandCognitionReview.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::LocalMemoryFeatureEncoding.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::LocalDreamFeedbackEncoding.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::LocalDiaryDensityEncoding.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::LocalWorkbenchDensityEncoding.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::LocalGoalHistoryEncoding.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::LocalPlanHistoryEncoding.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::LocalJobHistoryEncoding.default_activation(), Activation::OnDemand);
}

#[test]
fn reviewed_graph_orders_producer_before_consumer() -> Result<(), GraphError> {
    let checked = check(&graph())?;
    assert_eq!(checked.order(), &[StrandKind::EvidenceRelation, StrandKind::OutcomeReview]);
    Ok(())
}

#[test]
fn mismatched_schema_and_missing_required_provider_refuse() -> Result<(), GraphError> {
    let mut g = graph();
    g.strands[1].inputs[0].schema = pin("not the producer output");
    assert_eq!(check(&g).err(), Some(GraphError::PortSchema));
    let g = graph();
    assert_eq!(g.check(g.owner, g.digest()?, &[]).err(), Some(GraphError::Missing(StrandKind::EvidenceRelation)));
    Ok(())
}

#[test]
fn optional_absence_is_explicit_and_never_satisfies_required_edge() -> Result<(), GraphError> {
    let mut g = graph();
    g.strands[0].requirement = Requirement::Optional;
    g.strands[0].binding = None;
    assert_eq!(check(&g).err(), Some(GraphError::Missing(StrandKind::EvidenceRelation)));
    g.strands[1].inputs[0].requirement = Requirement::Optional;
    assert_eq!(check(&g)?.order(), &[StrandKind::OutcomeReview]);
    Ok(())
}

#[test]
fn graph_pins_and_feedback_are_not_implicit() -> Result<(), GraphError> {
    let mut g = graph();
    let digest = g.digest()?;
    let source = g.strands[1].kind;
    let schema = g.strands[1].output_schema;
    g.strands[0].inputs.push(Port { from: source, schema, timing: Timing::SameCycle, requirement: Requirement::Required });
    assert_eq!(g.check(g.owner, digest, &[]).err(), Some(GraphError::Pin));
    assert_eq!(check(&g).err(), Some(GraphError::Cycle));
    g.strands[0].inputs[0].timing = Timing::NextCycle;
    assert_eq!(check(&g)?.order(), &[StrandKind::EvidenceRelation, StrandKind::OutcomeReview]);
    Ok(())
}

#[test]
fn forbidden_or_unreviewed_provider_is_rejected() -> Result<(), GraphError> {
    let mut g = graph();
    g.strands[0].requirement = Requirement::Forbidden;
    assert_eq!(check(&g).err(), Some(GraphError::Forbidden(StrandKind::EvidenceRelation)));
    let g = graph();
    let mut inventory = Vec::new();
    for s in &g.strands {
        if let Some(binding) = s.binding {
            inventory.push(Installed { kind: s.kind, input_schema: s.input_schema, output_schema: s.output_schema,
                port_schema: s.port_digest()?, binding });
        }
    }
    inventory[0].binding.implementation = pin("different compiled component");
    assert_eq!(g.check(g.owner, g.digest()?, &inventory).err(), Some(GraphError::Binding));
    inventory[0].binding = g.strands[0].binding.ok_or(GraphError::Declaration)?;
    inventory[1].port_schema = pin("different receiver contract");
    assert_eq!(g.check(g.owner, g.digest()?, &inventory).err(), Some(GraphError::Binding));
    Ok(())
}

#[test]
fn product_defaults_are_materialized_once_not_per_turn() -> Result<(), GraphError> {
    let source = node(StrandKind::EvidenceRelation);
    let s = Strand::product_default(source.kind, source.requirement, source.budget,
        source.input_schema, source.output_schema, source.binding);
    assert_eq!(s.activation, Activation::OnSignal);
    let g = SignalGraph::product_profile(pin("owner"), vec![s]);
    assert_eq!(check(&g)?.order(), &[StrandKind::EvidenceRelation]);
    Ok(())
}

#[test]
fn hosted_budget_cannot_be_inherited_by_other_strands() {
    let mut g = graph();
    g.strands[0].budget = BudgetPolicy::Inherited(HostBudget { inherit: HostBudgetKind::HostedWorkV1 });
    assert_eq!(check(&g).err(), Some(GraphError::Declaration));
}

#[test]
fn diagnostic_origin_is_per_strand_not_an_implicit_dod_activation() {
    for source in StrandKind::ALL {
        let signal = DiagnosticSignal {
            source, observation: pin("observed revision"), kind: DiagnosticKind::Contradiction,
        };
        assert!(signal.matches(source, pin("observed revision")));
        assert!(!signal.matches(source, pin("different revision")));
        let narrowed = SignalGraph::product_profile(pin("owner"), vec![node(source)]);
        assert_eq!(narrowed.strands.len(), 1);
    }
    assert_eq!(StrandKind::ToolArgumentPlanning.default_activation(), Activation::OnDemand);
    assert_eq!(StrandKind::JobLifecycle.default_activation(), Activation::OnSignal);
    assert_eq!(StrandKind::HypothesisComparison.default_activation(), Activation::OnDemand);
}

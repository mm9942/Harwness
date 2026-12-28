//! Synthetic, offline label extraction from the existing deterministic Harw
//! Plan/Goal/WorkDriver APIs. Not a scheduler, provider, or production capture.
//! All examples are invented; no file content, shell command, or model is run.
use harw_plan::goal::{Goal, GoalId, GoalStatus, Invariant, evaluate_goal_with_evidence};
use harw_plan::{Criterion, EvidenceKind, EvidenceRef, PathOrSymbol, Plan, PlanId, PlanNode, PlanNodeKind, PlanNodeStatus, RevisionId, TaskId, VerificationStep};
use harw_plan_bridge::work_driver::{BudgetUsageSnapshot, JudgeVerdict, VerificationState, WorkDriveInput, WorkDriveLimits, WorkDriveStep, WorkDriver, WorkScope, WorkerOutcome, WorkerResultSummary, WorkerState};
use serde_json::{Value,json};
use std::io::{self,Write};
use time::{Duration,OffsetDateTime};

const DOMAINS: [&str; 6] = ["engineering", "scientific", "document", "business", "fragment-analysis", "data-quality"];
const SHAPES: [&str; 5] = ["chain", "fork-join", "independent", "diamond", "two-lanes"];
const PHASES: [&str; 15] = ["initial", "partial", "worker_running", "worker_failed", "worker_blocked", "verification_red", "verification_green", "judge_missing", "budget_exhausted", "revision_changed", "invalidated", "partial_worker", "context_exhausted", "judge_requested", "terminal_goal"];

fn path(domain: &str, family: usize, k: usize) -> String { format!("fixture/{domain}/f{family}/artifact-{k}.txt") }
fn receipt(path: String, now: OffsetDateTime) -> EvidenceRef {
    // These are simulated evidence references, not receipts from an actual run.
    EvidenceRef {kind:EvidenceKind::Diff, locator:path, attached_at:now, actor:"synthetic-fixture".into(),digest:None}
}
fn dependencies(shape: usize, k: usize) -> Vec<TaskId> {
    let indices: Vec<usize> = match (shape,k) {
        (0,k) if k>0 => vec![k-1], (1,1|2) => vec![0], (1,3) => vec![1,2],
        (3,1|2) => vec![0], (3,3) => vec![1,2], (3,k) if k>3 => vec![3],
        (4,k) if k>=2 => vec![k-2], _ => vec![]};
    indices.into_iter().map(|j|TaskId::new(format!("task-{j}"))).collect()
}
fn work_scope(node: &PlanNode,k:usize)->WorkScope {
    WorkScope{id:format!("plan-{}@1",node.id.as_str()),summary:node.objective.clone(),owned_paths:vec![match &node.write_scope[0] {PathOrSymbol::Path(p)=>p.clone(),PathOrSymbol::Symbol{path,..}=>path.clone()}],criteria:vec![k]}
}
fn make_worker(node:&PlanNode,k:usize,outcome:Option<WorkerOutcome>)->WorkerState {
    WorkerState{worker_id:format!("worker-{k}"),scope:work_scope(node,k),attempts:1,
        last_result:outcome.map(|outcome| WorkerResultSummary{outcome,summary:"synthetic observation".into(),artifacts:vec![],suggested_next:None,criteria_addressed:vec![k]}),context_tokens_used:1200,cache_hit_ratio:None}
}
fn one(domain_ix:usize,shape:usize,variant:usize,phase:usize,bound:bool,native:bool)->Result<Value,Box<dyn std::error::Error>> {
    let d=DOMAINS[domain_ix]; let family=domain_ix*SHAPES.len()+shape; let n=4+variant%3;
    let now=OffsetDateTime::UNIX_EPOCH+Duration::days(20_000);
    let mut goal=Goal::draft(GoalId::new(format!("goal-{family}-{variant}")),format!("Perform a synthetic {d} task and provide independently checked artifacts"),None);
    goal.status=GoalStatus::Active;goal.revision=1;goal.created_at=now;goal.updated_at=now;
    let mut nodes=Vec::new();
    for k in 0..n {
        let p=path(d,family,k);
        let criterion=Criterion{description:format!("Artifact {k} meets its declared requirement"),verification:vec![VerificationStep::Artifact{path:p.clone()}]};
        goal.acceptance_criteria.push(criterion.clone());
        nodes.push(PlanNode{id:TaskId::new(format!("task-{k}")),objective:format!("Construct artifact {k} for {d}"),dependencies:dependencies(shape,k),input_contracts:vec![],output_contracts:vec![],read_scope:vec![],write_scope:vec![PathOrSymbol::new(p)],forbidden_scope:vec![],acceptance_criteria:vec![criterion],invalidation_conditions:vec![],status:PlanNodeStatus::Ready,evidence:vec![],kind:if d=="document"{PlanNodeKind::Docs}else{PlanNodeKind::Coding},wave:None,assignment:None,parent:None,created_at:now,updated_at:now});
    }
    let plan_id=PlanId::new(format!("plan-{family}-{variant}"));if bound { goal.plan_id=Some(plan_id.clone());goal.plan_revision=Some(RevisionId::new(1)); }
    let mut plan=Plan{id:plan_id,revision:RevisionId::new(1),parent_revision:None,goal_statement:goal.statement.clone(),goal_id:Some(goal.id.as_str().to_owned()),nodes,created_at:now,updated_at:now,tenant:None};
    let mut verification=VerificationState::NotRun;let mut judge=None;let mut workers=vec![];let mut limits=WorkDriveLimits::default();limits.max_parallel_workers=1+variant%4;
    let mut usage=BudgetUsageSnapshot{tokens_used:0,started_at:now,iterations_without_progress:0};
    match phase {
        1=>{plan.nodes[0].status=PlanNodeStatus::Completed;plan.nodes[0].evidence.push(receipt(path(d,family,0),now));},
        2|3|4=>{plan.nodes[0].status=PlanNodeStatus::InProgress;let outcome=match phase{2=>None,3=>Some(WorkerOutcome::Failed{reason:"synthetic failure".into()}),_=>Some(WorkerOutcome::Blocked{reason:"independent decision required".into()})};workers.push(make_worker(&plan.nodes[0],0,outcome));},
        5|6|7=>{for(k,node)in plan.nodes.iter_mut().enumerate(){node.status=PlanNodeStatus::Completed;node.evidence.push(receipt(path(d,family,k),now));}verification=if phase==5{VerificationState::Failed{failing:vec!["synthetic independent verifier returned failure".into()]}}else{VerificationState::Passed};if phase==7{goal.acceptance_criteria[n-1].verification.push(VerificationStep::Manual{note:"independent semantic review".into()});plan.nodes[n-1].acceptance_criteria=vec![goal.acceptance_criteria[n-1].clone()];judge=Some(JudgeVerdict{passed:false,comment:"unproven".into(),missing:vec!["review".into()]});}},
        8=>{usage.tokens_used=limits.token_budget;},
        9=>{plan.revision=RevisionId::new(2);},
        10=>{plan.nodes[0].status=PlanNodeStatus::Invalidated;plan.nodes[0].evidence.push(receipt(path(d,family,0),now));goal.invariants.push(Invariant{id:"current-source".into(),statement:"source remains current".into(),verification:vec![VerificationStep::TraceEvent{name:"current-source".into()}]});},
        11|12=>{plan.nodes[0].status=PlanNodeStatus::InProgress;let mut w=make_worker(&plan.nodes[0],0,Some(WorkerOutcome::Partial));if phase==12{w.context_tokens_used=limits.respawn_context_tokens+1;}workers.push(w);},
        13=>{for(k,node)in plan.nodes.iter_mut().enumerate(){node.status=PlanNodeStatus::Completed;node.evidence.push(receipt(path(d,family,k),now));}goal.acceptance_criteria[n-1].verification.push(VerificationStep::Manual{note:"independent semantic review".into()});plan.nodes[n-1].acceptance_criteria=vec![goal.acceptance_criteria[n-1].clone()];verification=VerificationState::Passed;workers.push(make_worker(&plan.nodes[n-1],n-1,Some(WorkerOutcome::Done)));},
        14=>{goal.status=GoalStatus::Achieved;},
        _=>{}
    }
    let report=evaluate_goal_with_evidence(&goal,Some(&plan));
    let limits_json=json!({"max_iterations":limits.max_iterations,"max_parallel_workers":limits.max_parallel_workers,"max_attempts_per_worker":limits.max_attempts_per_worker,"token_budget":limits.token_budget,"stall_iterations":limits.stall_iterations,"respawn_context_tokens":limits.respawn_context_tokens,"wall_budget_secs":limits.wall_budget.whole_seconds()});
    let hints=plan.nodes.iter().enumerate().map(|(k,n)|work_scope(n,k)).collect::<Vec<_>>();
    let input=WorkDriveInput{goal:&goal,report:&report,iteration:variant as u32,workers:&workers,scope_hints:&hints,usage,limits,verification:&verification,judge:judge.as_ref(),worker_role:None,effective_parallel:None,now};
    // Both labels are outputs of the pinned implementation, not separate reimplementations.
    let decision=if bound {WorkDriver::decide_with_plan(&input,&plan)}else{WorkDriver::decide(&input)};
    let waves=harw_plan::graph::topological_waves(&plan).ok();
    let ready_refs=harw_plan::graph::ready_nodes(&plan);
    let ready:Vec<_>=ready_refs.iter().map(|n|n.id.as_str()).collect();
    let disjoint_waves=harw_plan::graph::partition_write_sets(&ready_refs);
    // Independently check key negative examples, not just serialization.
    let proposes=decision.steps.iter().any(|s|matches!(s,WorkDriveStep::ProposeAchieved{..}));
    let delegates=decision.steps.iter().any(|s|matches!(s,WorkDriveStep::Delegate{..}));
    if matches!(phase,5|7|8|9|10) && proposes {return Err(format!("false completion in family {family} phase {phase}").into());}
    if bound && phase==9 && delegates {return Err("revision changed: dispatched work".into());}
    if phase==6 && !proposes {return Err("fully evidenced and verified goal did not propose closure".into());}
    if phase==10 && !report.criteria_open.contains(&0){return Err("invalidated evidence treated as completed".into());}
    if !bound && matches!(phase,11|12|13) {let expected=match phase{11=>"continue",12=>"respawn",_=>"judge"};if !decision.steps.iter().any(|s|match (expected,s){("continue",WorkDriveStep::Continue{..})|("respawn",WorkDriveStep::Respawn{..})|("judge",WorkDriveStep::Judge{..})=>true,_=>false}){return Err(format!("expected {expected}, got {:?}",decision.steps).into());}}
    if phase==14 && !decision.steps.is_empty(){return Err("terminal goal emitted steps".into());}
    let mut row=json!({"schema":"harw.work-state-oracle/v1","family_id":format!("{d}-{}",SHAPES[shape]),"variant":variant,"phase":PHASES[phase],"input":{"plan_bound":bound,"goal":goal,"plan":plan,"scope_hints":hints,"worker_states":workers,"verification":verification,"judge_observation":judge,"usage":{"tokens_used":usage.tokens_used,"iterations_without_progress":usage.iterations_without_progress},"limits":limits_json,"iteration":variant},"target":{"criteria_met":report.criteria_met,"criteria_open":report.criteria_open,"coverage":report.coverage,"invariants_violated":report.invariants_violated,"ready_nodes":ready,"topological_waves":waves,"disjoint_ready_waves":disjoint_waves,"driver_steps":decision.steps,"driver_rationale":decision.rationale}});
    if native {
        use harw_plan_bridge::native_work_state::{project_native_work_state,NativeWorkPlanMode,NativeWorkProjectionError};
        let mode=if bound {NativeWorkPlanMode::Bound}else{NativeWorkPlanMode::UnboundDiagnostic};
        let projection=project_native_work_state(&input,&plan,mode,|_,_|true)?;
        assert_eq!(project_native_work_state(&input,&plan,mode,|_,_|false),Err(NativeWorkProjectionError::Denied));
        let mut checks=0;
        assert_eq!(project_native_work_state(&input,&plan,mode,|_,_|{checks+=1;checks==1}),Err(NativeWorkProjectionError::Denied));
        if domain_ix==0 && shape==0 && variant==0 && phase==0 && bound {
            // Exercise the refusal path using the same real typed oracle state.
            let mut missing=plan.clone();
            missing.nodes[0].acceptance_criteria.clear();
            assert_eq!(project_native_work_state(&input,&missing,mode,|_,_|true),Err(NativeWorkProjectionError::Unsupported));
            let mut wrong=plan.clone();
            wrong.nodes[0].acceptance_criteria[0].description="wrong synthetic criterion".into();
            assert_eq!(project_native_work_state(&input,&wrong,mode,|_,_|true),Err(NativeWorkProjectionError::Inconsistent));
            let mut extra=plan.clone();
            while extra.nodes.len()<=6 {extra.nodes.push(extra.nodes[0].clone());}
            assert_eq!(project_native_work_state(&input,&extra,mode,|_,_|true),Err(NativeWorkProjectionError::Unsupported));
            let bad_limits=WorkDriveInput{limits:WorkDriveLimits{max_iterations:0,..limits},..input};
            assert_eq!(project_native_work_state(&bad_limits,&plan,mode,|_,_|true),Err(NativeWorkProjectionError::Unsupported));
            let duplicate_workers=[make_worker(&plan.nodes[0],0,None),make_worker(&plan.nodes[0],0,None)];
            let bad_workers=WorkDriveInput{workers:&duplicate_workers,..input};
            assert_eq!(project_native_work_state(&bad_workers,&plan,mode,|_,_|true),Err(NativeWorkProjectionError::Inconsistent));
            assert_eq!(project_native_work_state(&input,&plan,NativeWorkPlanMode::UnboundDiagnostic,|_,_|true),Err(NativeWorkProjectionError::Inconsistent));
        }
        row["native_projection"]=serde_json::to_value(projection)?;
    }
    Ok(row)
}
fn main()->Result<(),Box<dyn std::error::Error>> {
    let native=std::env::args().nth(1).as_deref()==Some("--native-projection");
    let mut output=io::BufWriter::new(io::stdout().lock());
    for d in 0..DOMAINS.len(){for s in 0..SHAPES.len(){for v in 0..4{for p in 0..PHASES.len(){for bound in [true,false]{if !bound&&p==9{continue;}serde_json::to_writer(&mut output,&one(d,s,v,p,bound,native)?)?;writeln!(&mut output)?;}}}}}
    output.flush()?;Ok(())
}

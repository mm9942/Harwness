//! Synthetic source fixtures only. The command in the fixture is never run.
use super::*;
use crate::test_support::{TestError, TestResult, ctx};
use harw_job_runtime::{EnforcementState, SandboxReport};
use harw_knowledge::diary::DiaryRecord;
use harw_plan::testing::{base_node, base_plan, fixture_time};
use harw_plan::{
    Assignment, Criterion, EvidenceKind, EvidenceRef, NodePatch, RevisionId, TaskId,
    VerificationStep,
};
use harw_plan_bridge::verify_exec::{CommandExit, CommandTrace, StepFailure};

const COMMAND: &str = "probe-synthetic";

fn step() -> VerificationStep {
    VerificationStep::Command { cmd: COMMAND.to_owned(), expect_exit: 0 }
}

fn report(code: i32) -> StepReport {
    let material = format!(
        "harw-verify-command/v1\ncmd {}\n{COMMAND}\nexit exited {code}\nstdout 0\n\nstderr 0\n",
        COMMAND.len()
    ).into_bytes();
    let evidence = EvidenceRef {
        kind: EvidenceKind::Other,
        locator: "hidden-locator".into(),
        attached_at: fixture_time(),
        actor: "runtime:work-driver".into(),
        digest: Some(ContentDigest::of(&material)),
    };
    StepReport {
        index: 0,
        step: step(),
        outcome: if code == 0 {
            VerifyOutcome::Passed { evidence }
        } else {
            VerifyOutcome::Failed {
                failure: StepFailure::ExitMismatch { expected: 0, actual: code },
                evidence: Some(evidence),
            }
        },
        trace: Some(CommandTrace {
            terminal: None,
            exit: CommandExit::Exited(code),
            stdout_tail: vec![],
            stderr_tail: vec![],
            truncated: false,
            sandbox: SandboxReport::uniform(EnforcementState::Enforced),
            material,
        }),
    }
}

fn fixture(test: impl FnOnce(&Scope<'_>) -> TestResult) -> TestResult {
    let project = OriginProjectId::parse("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .ok_or(TestError::Missing("project"))?;
    test(&Scope {
        tenant: &TenantId::from_str("synthetic-tenant"),
        project: &project,
        session: &SessionId::from_str("synthetic-session"),
        agent: &AgentId::new("synthetic-agent"),
        caller: &VisibilityScope::OperatorOnly,
        release: ContentDigest::of(b"synthetic-view"),
    })
}

fn snapshot(scope: &Scope<'_>, revision: u64, attempt: u32) -> Plan {
    let mut plan = base_plan();
    plan.revision = RevisionId::new(revision);
    plan.tenant = Some(scope.tenant.clone());
    let mut node = base_node("synthetic-task");
    node.status = PlanNodeStatus::InProgress;
    node.assignment = Some(Assignment {
        worker: scope.agent.as_str().to_owned(),
        attempt,
        job: None,
    });
    node.acceptance_criteria.push(Criterion {
        description: "hidden-criterion".into(),
        verification: vec![step()],
    });
    plan.nodes.push(node);
    plan
}

fn pin(scope: &Scope<'_>, plan: &Plan) -> TestResult<TaskPin> {
    TaskPin::capture(
        scope.binding().ok_or(TestError::Missing("binding"))?,
        scope.tenant,
        plan,
        PlanMeta::default(),
        &TaskId::new("synthetic-task"),
    )
    .map_err(ctx("capture synthetic snapshot"))?
    .ok_or(TestError::Missing("task"))
}

fn frame<'a>(plan: &'a Plan, pin: &'a TaskPin) -> Frame<'a> {
    Frame { plan, meta: PlanMeta::default(), pin, event: None, report: None, diary: None }
}

fn event(plan: &Plan, action: PlanAction) -> PlanEvent {
    PlanEvent {
        revision: plan.revision,
        action,
        actor: "hidden-actor".into(),
        applied_at: plan.updated_at,
    }
}

#[test]
fn synthetic_exits_cannot_teach_failure_correction_or_recovery() -> TestResult {
    fixture(|scope| {
        let id = TaskId::new("synthetic-task");
        let a = snapshot(scope, 7, 1);
        let mut b = snapshot(scope, 8, 1);
        let cause = InvalidationCondition::FindingContradicts { question_id: "hidden-q".into() };
        let node = b.nodes.first_mut().ok_or(TestError::Missing("invalidated"))?;
        node.status = PlanNodeStatus::Invalidated;
        node.invalidation_conditions.push(cause.clone());
        let invalidation = event(&b, PlanAction::Invalidate {
            ids: vec![id.clone()], condition: cause,
        });
        let mut c = snapshot(scope, 9, 2);
        c.nodes.first_mut().ok_or(TestError::Missing("retry"))?.status = PlanNodeStatus::Draft;
        let reopen = event(&c, PlanAction::Reopen { id: id.clone(), reason: "hidden".into() });
        let mut d = c.clone();
        d.revision = RevisionId::new(10);
        d.nodes.first_mut().ok_or(TestError::Missing("edit"))?.objective = "hidden-edit".into();
        let edit = event(&d, PlanAction::UpdateNode {
            id, patch: NodePatch { objective: Some("hidden-edit".into()), ..NodePatch::default() },
        });
        let mut e = d.clone();
        e.revision = RevisionId::new(11);
        e.nodes.first_mut().ok_or(TestError::Missing("run"))?.status = PlanNodeStatus::InProgress;
        let (pa, pb, pc, pd, pe) = (
            pin(scope, &a)?, pin(scope, &b)?, pin(scope, &c)?, pin(scope, &d)?, pin(scope, &e)?,
        );
        let started = event(&e, PlanAction::SetStatus {
            id: TaskId::new("synthetic-task"), status: PlanNodeStatus::InProgress, reason: None,
        });
        let (bad, good) = (report(3), report(0));
        assert!(bad.native_command_observation().is_some());
        assert!(good.native_command_observation().is_some());
        assert!(bad.verified_command_terminal().is_none());
        assert!(good.verified_command_terminal().is_none());
        let mut frames = vec![
            Frame { report: Some(Pinned { pin: &pa, value: &bad }), ..frame(&a, &pa) },
            Frame { event: Some(Pinned { pin: &pb, value: &invalidation }), ..frame(&b, &pb) },
            Frame { event: Some(Pinned { pin: &pc, value: &reopen }), ..frame(&c, &pc) },
            Frame { event: Some(Pinned { pin: &pd, value: &edit }), ..frame(&d, &pd) },
        ];
        let prior = project(scope, &frames, |_, _| true).ok_or(TestError::Missing("history"))?;
        assert_eq!(prior.capability_hypothesis, None);
        frames.push(Frame {
            event: Some(Pinned { pin: &pe, value: &started }),
            report: Some(Pinned { pin: &pe, value: &good }),
            ..frame(&e, &pe)
        });
        let out = project(scope, &frames, |_, _| true).ok_or(TestError::Missing("episode"))?;
        let [fail, conflict, retry, change, pass] = out.observations.as_slice() else {
            return Err(TestError::Missing("five snapshots"));
        };
        assert_eq!(fail.check, None);
        assert_eq!(conflict.change, Some(Change::ContradictionRecorded));
        assert_eq!((retry.change, retry.attempt), (Some(Change::Reopened), Some(2)));
        assert_eq!(change.check, None);
        assert_eq!(pass.change, Some(Change::StatusSet));
        assert_eq!((pass.revision, pass.check), (11, None));
        assert_eq!(out.capability_hypothesis, None);
        let json = serde_json::to_string(&out).map_err(ctx("features"))?;
        assert!(!json.contains("hidden") && !json.contains("synthetic"));
        Ok(())
    })
}

#[test]
fn mismatched_pin_drift_replay_and_revocation_drop_the_episode() -> TestResult {
    fixture(|scope| {
        let a = snapshot(scope, 7, 1);
        let b = snapshot(scope, 8, 2);
        let pa = pin(scope, &a)?;
        let pb = pin(scope, &b)?;
        let good = report(0);
        let stale = Frame { report: Some(Pinned { pin: &pa, value: &good }), ..frame(&b, &pb) };
        assert!(project(scope, &[stale], |_, _| true).is_none());
        let mut later = b.clone();
        later.updated_at += std::time::Duration::from_secs(1);
        let pl = pin(scope, &later)?;
        let replay = Frame {
            report: Some(Pinned { pin: &pl, value: &good }),
            ..frame(&later, &pl)
        };
        let out = project(scope, &[replay], |_, _| true).ok_or(TestError::Missing("later"))?;
        assert_eq!(out.observations.first().and_then(|x| x.check), None);
        let mut drift = a.clone();
        drift.goal_statement.push('!');
        assert!(project(scope, &[frame(&drift, &pa)], |_, _| true).is_none());
        assert!(project(scope, &[frame(&a, &pa), frame(&a, &pa)], |_, _| true).is_none());
        let other = Scope { session: &SessionId::from_str("elsewhere"), ..*scope };
        assert!(project(&other, &[frame(&a, &pa)], |_, _| true).is_none());
        let foreign = OriginProjectId::parse("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .ok_or(TestError::Missing("foreign project"))?;
        let elsewhere = Scope { project: &foreign, ..*scope };
        assert!(project(&elsewhere, &[frame(&a, &pa)], |_, _| true).is_none());
        let mut checks = 0;
        assert!(project(scope, &[frame(&a, &pa)], |_, _| {
            checks += 1;
            checks == 1
        }).is_none());
        assert_eq!(checks, 2);
        Ok(())
    })
}

#[test]
fn completed_and_reflected_do_not_substitute_for_evidence() -> TestResult {
    fixture(|scope| {
        let mut plan = snapshot(scope, 2, 1);
        plan.nodes.first_mut().ok_or(TestError::Missing("task"))?.status = PlanNodeStatus::Completed;
        let p = pin(scope, &plan)?;
        let mut day = DiaryDay {
            agent_id: scope.agent.clone(),
            date: "1970-01-01".into(),
            visibility: VisibilityScope::OperatorOnly,
            structured: true,
            entries: vec![DiaryRecord {
                recorded_at: jiff::Timestamp::UNIX_EPOCH,
                trigger: DiaryTrigger::DreamReflection,
                origin: KnowledgeOrigin::Project(scope.project.clone()),
                text: "hidden assertion of success".into(),
            }],
        };
        let mut corrupt = report(0);
        corrupt.trace.as_mut().ok_or(TestError::Missing("trace"))?.material.push(9);
        let read = |day: &DiaryDay| {
            let input = Frame {
                diary: Some(Pinned { pin: &p, value: (day, 0) }),
                report: Some(Pinned { pin: &p, value: &corrupt }),
                ..frame(&plan, &p)
            };
            project(scope, &[input], |_, _| true)
        };
        let out = read(&day).ok_or(TestError::Missing("diary projection"))?;
        let entry = out.observations.first().ok_or(TestError::Missing("observation"))?;
        assert_eq!(entry.reflection_recorded, Some(true));
        assert_eq!((entry.check, out.capability_hypothesis), (None, None));
        day.structured = false;
        assert!(read(&day).is_none());
        day.structured = true;
        day.date = "1970-01-02".into();
        assert!(read(&day).is_none());
        day.date = "1970-01-01".into();
        day.visibility = VisibilityScope::SelfOnly;
        assert!(read(&day).is_none());
        day.visibility = VisibilityScope::OperatorOnly;
        day.entries.first_mut().ok_or(TestError::Missing("record"))?.origin = KnowledgeOrigin::Unknown;
        assert!(read(&day).is_none());
        Ok(())
    })
}

#[test]
fn step_mismatch_is_unknown_and_peer_failure_is_not_self_evaluation() -> TestResult {
    fixture(|scope| {
        let mut plan = snapshot(scope, 1, 1);
        let node = plan.nodes.first_mut().ok_or(TestError::Missing("task"))?;
        node.assignment.as_mut().ok_or(TestError::Missing("owner"))?.worker = "peer".into();
        let bad = report(1);
        let read = |plan: &Plan| -> TestResult<Episode> {
            let p = pin(scope, plan)?;
            let f = Frame { report: Some(Pinned { pin: &p, value: &bad }), ..frame(plan, &p) };
            project(scope, &[f], |_, _| true).ok_or(TestError::Missing("peer result"))
        };
        let peer = read(&plan)?;
        assert_eq!(peer.capability_hypothesis, None);
        assert_eq!(peer.observations.first().and_then(|x| x.check), None);
        let criterion = plan.nodes.first_mut().and_then(|n| n.acceptance_criteria.first_mut())
            .ok_or(TestError::Missing("criterion"))?;
        criterion.verification = vec![VerificationStep::Command {
            cmd: "different-probe".into(),
            expect_exit: 0,
        }];
        assert_eq!(read(&plan)?.observations.first().and_then(|x| x.check), None);
        Ok(())
    })
}

#[test]
fn consolidation_keeps_disagreement_and_omits_raw_identity_and_unknown_only_history() -> TestResult {
    use crate::work_driver::observations::Summary;
    use harw_plan_bridge::native_work_state::HistoricalCheck;
    let mut summary = Summary {
        met: 1, violated: 1, conflicting: 1, unknown: 1, revision: Some(19),
        checks: vec![
            HistoricalCheck::Met, HistoricalCheck::Violated, HistoricalCheck::Conflicting,
            HistoricalCheck::Unknown,
        ],
        original_goal: Some("private-goal".into()), ..Summary::default()
    };
    let text = consolidate(&summary).ok_or(TestError::Missing("projection"))?;
    assert!(text.contains("1 widersprüchlich") && text.contains("1 unbekannt"));
    assert!(!text.contains("private-goal"));
    summary.met = 2;
    assert!(consolidate(&summary).is_none());
    summary = Summary {
        revision: Some(19), unknown: 1, checks: vec![HistoricalCheck::Unknown], ..Summary::default()
    };
    assert!(consolidate(&summary).is_none());
    Ok(())
}

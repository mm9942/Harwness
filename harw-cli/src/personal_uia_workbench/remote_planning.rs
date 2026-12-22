//! Independent project review, real store locks and guarded responses.
use super::*;
use crate::personal_uia_workbench::setup::planning_fixture as visit;
use harw_plan::{
    FileGoalStore, FilePlanStore, Goal, GoalAction, GoalId, GoalStatus, GoalStore, PlanAction,
    PlanApproval, PlanId, PlanStore, testing::base_node,
};
use harw_protocol::uia::{
    AssistantPlanningAction as Action, AssistantPlanningChange as Change,
    AssistantPlanningResult as Reply,
};
use std::cell::Cell;

fn project(root: &Path, owner: &OwnerFixture, tenant: Option<TenantId>) -> TestResult<PathBuf> {
    let workspace = root.join("private-workspace");
    fs::create_dir_all(workspace.join(".harw"))?;
    fs::write(
        workspace.join(".harw/config.toml"),
        "[tools.plan]\nenabled = true\npersist = true\n",
    )?;
    let goals = FileGoalStore::new(workspace.join(".harw/goals/default"))?;
    let now = harw_plan_bridge::offset_from_timestamp(Timestamp::now());
    goals.apply(
        GoalAction::Set {
            goal: Goal {
                id: GoalId::new("hidden-goal-id"),
                revision: 1,
                statement: "Current goal".into(),
                non_goals: vec!["private detail".into()],
                invariants: vec![],
                acceptance_criteria: vec![],
                constraints: vec![],
                open_questions: vec![],
                status: GoalStatus::Draft,
                plan_id: None,
                plan_revision: None,
                evidence: vec![],
                created_at: now,
                updated_at: now,
                tenant: tenant.clone(),
            },
        },
        "human:fixture",
    )?;
    let plans = FilePlanStore::new(workspace.join(".harw/plans/default"))?;
    let id = PlanId::new("hidden-plan-id");
    plans.create_for_tenant(
        id.clone(),
        "Fixture purpose".into(),
        tenant,
        "human:fixture",
    )?;
    for index in 0..9 {
        plans.apply(
            PlanAction::AddNode {
                node: base_node(format!("hidden-task-{index}")),
            },
            "human:fixture",
        )?;
    }
    plans.set_approval(&id, PlanApproval::Proposed, "human:fixture")?;
    harw_home::trust::trust_project(&owner.home, &workspace)?;
    Ok(workspace)
}

fn inspect() -> Action {
    Action::Inspect { offset: 0 }
}

fn apply(change: Change, result: Reply) -> TestResult<Action> {
    let Reply::Review {
        review,
        review_until,
    } = result
    else {
        return Err("missing device confirmation".into());
    };
    Ok(Action::Apply {
        change,
        review,
        review_until,
    })
}

#[test]
fn goal_review_is_one_bound_change_and_cannot_cross_device_or_publish_after_disconnect()
-> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, target, other, _, _) = enroll(root.path())?;
    let workspace = project(
        root.path(),
        &owner,
        Some(owner.record.instance.scope.tenant.clone()),
    )?;
    let path = workspace.to_str().ok_or("workspace")?;
    let grant = [
        "planning",
        "--workspace",
        path,
        "--goal",
        "--plan",
        "--access",
        "edit",
    ];
    let command = |args: &[&str]| confirm(&owner, &target, args);
    assert!(visit(&owner.home, &target, None, inspect(), &|| true).is_err());
    let preview = invoke(&owner, &target, &grant, b"")?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing grant confirmation")?;
    assert!(
        invoke(
            &owner,
            &target,
            &[
                "planning",
                "--workspace",
                path,
                "--goal",
                "--access",
                "edit",
                "--confirm",
                token
            ],
            b""
        )
        .is_err()
    );
    command(&grant)?;
    confirm(&owner, &other, &["enable"])?;
    assert!(visit(&owner.home, &other, None, inspect(), &|| true).is_err());
    let (answer, witness) = visit(&owner.home, &target, None, inspect(), &|| true)?;
    let wire = serde_json::to_string(&answer)?;
    for marker in ["hidden-", "private detail", "private-workspace", "src/"] {
        assert!(!wire.contains(marker));
    }
    let Reply::View {
        goal: Some(goal),
        tasks,
        next_offset: Some(offset),
        ..
    } = answer.result
    else {
        return Err("missing current goal".into());
    };
    assert!(goal.can_edit && !goal.can_block && tasks.len() == 8 && offset == 8);
    let revision = Some(answer.sharing_revision);
    let call = |action| visit(&owner.home, &target, revision, action, &|| true);
    assert!(
        matches!(call(Action::Inspect{offset})?.0.result,Reply::View{tasks,next_offset:None,..} if tasks.len()==1)
    );
    let change = Change::EditGoal {
        id: goal.id,
        expected: goal.revision,
        statement: "New statement".into(),
    };
    let confirmed = apply(
        change.clone(),
        call(Action::Preview {
            change: change.clone(),
        })?
        .0
        .result,
    )?;
    let mut altered = confirmed.clone();
    if let Action::Apply {
        change: Change::EditGoal { statement, .. },
        ..
    } = &mut altered
    {
        *statement = "different statement".into();
    }
    assert!(call(altered).is_err());
    let attached = Cell::new(true);
    assert!(
        visit(&owner.home, &target, revision, confirmed.clone(), &|| {
            attached.replace(false)
        })
        .is_err()
    );
    let goals = || FileGoalStore::open_existing(&workspace.join(".harw/goals/default"));
    assert_eq!(goals()?.current()?.revision, 1);
    witness.while_current(&mut || Ok(()))?;
    assert!(matches!(
        call(confirmed.clone())?.0.result,
        Reply::Applied { revision: 2 }
    ));
    assert!(witness.while_current(&mut || Ok(())).is_err());
    assert!(matches!(call(confirmed)?.0.result, Reply::Conflict));
    let committed = goals()?.current()?;
    assert_eq!(committed.revision, 2);
    assert_eq!(committed.statement, "New statement");
    assert_eq!(committed.non_goals, vec!["private detail"]);
    command(&["planning", "--access", "off"])?;
    assert!(call(inspect()).is_err());
    Ok(())
}

#[test]
fn task_requires_same_trusted_project_approval_and_revision_across_preview_and_commit() -> TestResult
{
    let root = tempfile::tempdir()?;
    let (owner, target, _, _, _) = enroll(root.path())?;
    let workspace = project(
        root.path(),
        &owner,
        Some(owner.record.instance.scope.tenant.clone()),
    )?;
    let path = workspace.to_str().ok_or("workspace")?;
    let grant = |access: &str| {
        confirm(
            &owner,
            &target,
            &[
                "planning",
                "--workspace",
                path,
                "--plan",
                "--access",
                access,
            ],
        )
    };
    grant("read")?;
    let inspect_current = || visit(&owner.home, &target, None, inspect(), &|| true);
    let (reader, read_witness) = inspect_current()?;
    assert!(!reader.writable);
    assert!(
        matches!(reader.result,Reply::View{tasks,goal:None,..} if tasks.iter().all(|row| !row.can_edit && !row.can_block))
    );
    grant("edit")?;
    assert!(read_witness.while_current(&mut || Ok(())).is_err());
    let review = || -> TestResult<_> {
        let (answer, witness) = inspect_current()?;
        let Reply::View {
            plan: Some(plan),
            tasks,
            ..
        } = answer.result
        else {
            return Err("missing plan".into());
        };
        let row = tasks.first().ok_or("missing task")?;
        assert!(row.can_edit && row.can_block);
        let change = Change::EditTask {
            id: row.id.clone(),
            expected: plan.revision,
            objective: "Revised task".into(),
        };
        let revision = Some(answer.sharing_revision);
        let preview = visit(
            &owner.home,
            &target,
            revision,
            Action::Preview {
                change: change.clone(),
            },
            &|| true,
        )?
        .0;
        Ok((revision, apply(change, preview.result)?, witness))
    };
    let (revision, commit, witness) = review()?;
    let store = FilePlanStore::new(workspace.join(".harw/plans/default"))?;
    let persisted = store.current()?;
    store.set_approval(&persisted.id, PlanApproval::Confirmed, "human:fixture")?;
    assert!(witness.while_current(&mut || Ok(())).is_err());
    assert!(matches!(
        visit(&owner.home, &target, revision, commit.clone(), &|| true)?
            .0
            .result,
        Reply::Conflict
    ));
    assert_eq!(store.current()?.revision, persisted.revision);
    store.set_approval(&persisted.id, PlanApproval::Proposed, "human:fixture")?;
    assert!(witness.while_current(&mut || Ok(())).is_err());
    assert!(matches!(
        visit(&owner.home, &target, revision, commit, &|| true)?
            .0
            .result,
        Reply::Conflict
    ));
    assert_eq!(store.current()?.revision, persisted.revision);
    grant("edit")?;
    let (revision, commit, witness) = review()?;
    let attached = Cell::new(true);
    assert!(
        visit(&owner.home, &target, revision, commit.clone(), &|| attached
            .replace(false))
        .is_err()
    );
    assert_eq!(store.current()?.revision, persisted.revision);
    assert!(matches!(
        visit(&owner.home, &target, revision, commit, &|| true)?
            .0
            .result,
        Reply::Applied { .. }
    ));
    let after = store.current()?;
    assert_eq!(after.revision.value(), persisted.revision.value() + 1);
    assert_eq!(
        after.nodes.first().ok_or("missing task")?.objective,
        "Revised task"
    );
    assert!(witness.while_current(&mut || Ok(())).is_err());
    grant("edit")?;
    let (_, fresh) = inspect_current()?;
    harw_home::trust::untrust_project(&owner.home, &workspace)?;
    assert!(fresh.while_current(&mut || Ok(())).is_err());
    assert!(inspect_current().is_err());
    Ok(())
}

#[test]
fn no_cross_tenant_or_legacy_or_symbolic_store_fallback() -> TestResult {
    for tenant in [None, Some(TenantId::try_from_str("sibling")?)] {
        let root = tempfile::tempdir()?;
        let (owner, target, _, _, _) = enroll(root.path())?;
        let workspace = project(root.path(), &owner, tenant)?;
        let path = workspace.to_str().ok_or("workspace")?;
        for kind in ["--goal", "--plan"] {
            assert!(
                invoke(
                    &owner,
                    &target,
                    &["planning", "--workspace", path, kind, "--access", "read"],
                    b""
                )
                .is_err()
            );
        }
    }
    let root = tempfile::tempdir()?;
    let (owner, target, _, _, _) = enroll(root.path())?;
    let workspace = project(
        root.path(),
        &owner,
        Some(owner.record.instance.scope.tenant.clone()),
    )?;
    let path = workspace.to_str().ok_or("workspace")?;
    confirm(
        &owner,
        &target,
        &[
            "planning",
            "--workspace",
            path,
            "--goal",
            "--access",
            "read",
        ],
    )?;
    let (_, witness) = visit(&owner.home, &target, None, inspect(), &|| true)?;
    let old = workspace.join(".harw/goals/default");
    let other = workspace.join(".harw/goals/replaced");
    fs::rename(&old, &other)?;
    std::os::unix::fs::symlink(&other, &old)?;
    assert!(witness.while_current(&mut || Ok(())).is_err());
    assert!(visit(&owner.home, &target, None, inspect(), &|| true).is_err());
    Ok(())
}

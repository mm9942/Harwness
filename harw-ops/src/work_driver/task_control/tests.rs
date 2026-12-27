use super::*;
use harw_plan::testing::{base_node, base_plan};

const A: &str = "0000000000000001";
const B: &str = "0000000000000002";
type ResultOfTest = Result<(), &'static str>;

fn fixture() -> (Plan, TenantId, ContentDigest) {
    let tenant = TenantId::from_str("test-scope");
    let mut plan = base_plan();
    plan.tenant = Some(tenant.clone());
    plan.nodes = vec![base_node(A), base_node(B)];
    (plan, tenant, ContentDigest::of(b"view-one"))
}

fn release(node: &PlanNode) -> Option<AssistantTaskRow> {
    Some(AssistantTaskRow {
        id: node.id.as_str().to_owned(),
        objective: node.objective.clone(),
        status: status(node.status).to_owned(),
        can_edit: true,
        can_block: true,
    })
}

#[test]
fn filters_only_released_text_and_edges() -> ResultOfTest {
    let (mut plan, t, v) = fixture();
    let child = plan.nodes.last_mut().ok_or("child")?;
    child.parent = Some(TaskId::new(A));
    child.dependencies = vec![TaskId::new(A)];
    child.objective = "private phrase".into();
    let view = Selection::new(v, &t, &plan, PlanMeta::default(), |n| {
        if n.id.as_str() != B { return None; }
        let mut row = release(n)?;
        row.objective = "Public Summary".into();
        Some(row)
    }).ok_or("view")?;
    assert!(view.get(A).is_none());
    let hit = view.get(B).ok_or("hit")?;
    assert!(hit.parent.is_none() && hit.dependencies.is_empty());
    let mut q = Query { text: "private".into(), ..Query::default() };
    assert!(view.search(&q, None).ok_or("page")?.hits.is_empty());
    q.text = "SUMMARY".into();
    assert_eq!(view.search(&q, None).ok_or("page")?.hits.len(), 1);
    q.parent = Some(A.into());
    assert!(view.search(&q, None).ok_or("page")?.hits.is_empty());
    Ok(())
}

#[test]
fn cursor_is_bound_to_query_release_and_snapshot() -> ResultOfTest {
    let (mut p, t, v) = fixture();
    p.nodes = (0..=ASSISTANT_PLANNING_PAGE).map(|i| base_node(format!("{i:016x}"))).collect();
    let meta = PlanMeta::default();
    let q = Query::default();
    let cursor = {
        let view = Selection::new(v, &t, &p, meta, release).ok_or("view")?;
        let first = view.search(&q, None).ok_or("page")?;
        assert_eq!(first.hits.len(), ASSISTANT_PLANNING_PAGE);
        let cursor = first.more.ok_or("cursor")?;
        let last = view.search(&q, Some(&cursor)).ok_or("last")?;
        assert_eq!(last.hits.len(), 1);
        assert!(last.more.is_none());
        let other = Query { kind: Some(PlanNodeKind::Coding), ..Query::default() };
        assert!(view.search(&other, Some(&cursor)).is_none());
        cursor
    };
    let other = Selection::new(ContentDigest::of(b"other"), &t, &p, meta, release).ok_or("other")?;
    assert!(other.search(&q, Some(&cursor)).is_none());
    let narrowed = Selection::new(v, &t, &p, meta, |n| {
        (n.id.as_str() != B).then(|| release(n)).flatten()
    }).ok_or("narrowed")?;
    assert!(narrowed.search(&q, Some(&cursor)).is_none());
    p.revision = p.revision.next();
    let changed = Selection::new(v, &t, &p, meta, release).ok_or("changed")?;
    assert!(changed.search(&q, Some(&cursor)).is_none());
    Ok(())
}

#[test]
fn rejects_alias_collision_before_lookup() {
    let (p, t, v) = fixture();
    assert!(Selection::new(v, &t, &p, PlanMeta::default(), |node| {
        let mut row = release(node)?;
        row.id = A.to_owned();
        Some(row)
    }).is_none());
}

#[test]
fn edit_can_only_preview_a_fresh_released_draft() -> ResultOfTest {
    let (mut p, t, v) = fixture();
    let meta = PlanMeta { archived: false, approval: PlanApproval::Proposed };
    let view = Selection::new(v, &t, &p, meta, release).ok_or("view")?;
    let pin = view.pin(A).ok_or("pin")?;
    let edit = |id: &str, expected| Change::EditTask {
        id: id.into(), expected, objective: "Reviewed objective".into(),
    };
    assert!(matches!(view.preview(A, &pin, edit(A, 1)), Some(AssistantPlanningAction::Preview { .. })));
    assert!(view.preview(A, &pin, edit(B, 1)).is_none());
    assert!(view.preview(B, &pin, edit(B, 1)).is_none());
    assert!(view.preview(A, &pin, edit(A, 2)).is_none());
    let confirmed = Selection::new(v, &t, &p, PlanMeta::default(), release).ok_or("confirmed")?;
    assert!(confirmed.preview(A, &confirmed.pin(A).ok_or("pin")?, edit(A, 1)).is_none());
    p.revision = p.revision.next();
    let fresh = Selection::new(v, &t, &p, meta, release).ok_or("fresh")?;
    assert!(fresh.preview(A, &pin, edit(A, 2)).is_none());
    Ok(())
}

#[test]
fn proposal_requires_complete_host_preselection_and_dependencies() -> ResultOfTest {
    let (mut p, t, v) = fixture();
    let child = p.nodes.last_mut().ok_or("child")?;
    child.kind = PlanNodeKind::Analysis;
    child.write_scope.clear();
    child.status = PlanNodeStatus::Ready;
    let ledger = [TeamLedgerView { team_id: "team".into(), grants: vec![], contributions: vec![] }];
    let view = Selection::new(v, &t, &p, PlanMeta::default(), release).ok_or("view")?;
    let pin = view.pin(B).ok_or("pin")?;
    let ready = [p.nodes.last().ok_or("child")?];
    assert!(!view.team_candidate(B, &pin, "project", None, &ready));
    assert!(!view.team_candidate(B, &pin, "project", Some(&ledger), &[]));
    assert!(view.team_candidate(B, &pin, "project", Some(&ledger), &ready));
    p.nodes.last_mut().ok_or("child")?.dependencies.push(TaskId::new(A));
    let blocked = Selection::new(v, &t, &p, PlanMeta::default(), release).ok_or("blocked")?;
    let ready = [p.nodes.last().ok_or("child")?];
    assert!(!blocked.team_candidate(B, &blocked.pin(B).ok_or("pin")?, "project", Some(&ledger), &ready));
    Ok(())
}

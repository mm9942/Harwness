//! Host-owned authority for a single local workspace read. The roster,
//! plan and live controller checks can only restrict a human decision.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use harw_core::ManagedAgentSpawner;
use harw_core::child_approval::{ChildApprovalAnswer, ChildApprovalBroker, ChildApprovalRequest};
use harw_core::child_controller::assigned_read::{
    AssignedReadOwner, Assignment, Powers, ReadOffer, Release, Review, Revocation, Route,
};
use harw_extension_api::{AgentSpawnError, SpawnInput};
use harw_plan::{GoalStatus, GoalStore, PathOrSymbol, PlanApproval, PlanNodeStatus, PlanStore};
use harw_registry_defaults::embedded_agents::{builtin_family_definitions, default_organization};
use harw_tools::{ToolCall, ToolName};
use harw_types::{ApprovalActor, IngressSurface, PermissionTier, PrincipalKind, SessionId};

/// Dialog identifiers only. No corresponding callable tool exists.
pub const APPOINT: &str = "assigned_read.appoint_once";
pub const EXECUTE: &str = "assigned_read.release_once";
const TTL: Duration = Duration::from_secs(60);
const MAX_DECISIONS: usize = 4096;

fn denied() -> AgentSpawnError {
    AgentSpawnError::new("no current human approval for this exact assigned workspace read")
}

fn safe_label(label: &str) -> bool {
    !label.is_empty() && label.len() <= 256 && label.trim() == label
        && !label.contains('*') && !label.chars().any(|c| c.is_control()
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

fn matching_context(input: &SpawnInput, task_id: &str, task: &str) -> bool {
    input.context.is_null() || input.context.as_object().is_some_and(|m| m.is_empty())
        || input.context == serde_json::json!({
            "id":task_id, "role":"assigned-reader", "task":task,
            "question":{"id":task_id,"question":task},
            "wave":{"tool":"delegate_wave","position":1,"size":1}
        })
}

fn same_input(a: &SpawnInput, b: &SpawnInput) -> bool {
    a.parent_session_id == b.parent_session_id && a.handoff_call_id == b.handoff_call_id
        && a.instructions == b.instructions && a.context == b.context && a.ceiling == b.ceiling
}

/// Only one canonical literal. No ambient, symbolic or composite grants.
fn workspace_read(read: &[PathOrSymbol], write: &[PathOrSymbol], forbidden: &[PathOrSymbol]) -> bool {
    matches!(read, [PathOrSymbol::Path(path)] if safe_label(path)
        && harw_plan_bridge::source_collection::validate_source_path(path).is_ok()
        && path.len() <= 256 && !path.contains(['?', '[', ']', '\u{005c}'])
        && harw_authority::FileWriteScope::exact_files([path.clone()]).is_ok())
        && write.is_empty() && forbidden.is_empty()
}

struct Pending {
    release: Release,
    input: SpawnInput,
    definitions: [String; 3],
}

#[derive(Default)]
struct Book {
    closed: bool,
    handoffs: BTreeSet<String>,
    pending: BTreeMap<String, Pending>,
    live: BTreeMap<String, (SessionId, Revocation, Instant)>,
}

impl Book {
    fn reserve(&mut self, handoff: &str) -> Result<u64, AgentSpawnError> {
        if self.closed || !safe_label(handoff) || self.handoffs.len() >= MAX_DECISIONS
            || !self.handoffs.insert(handoff.to_owned())
        {
            return Err(denied());
        }
        // Each appointment gets an independent, non-reusable generation
        // in this root. Denial and dropped futures leave a tombstone too.
        u64::try_from(self.handoffs.len()).map_err(|_| denied())
    }
}

/// Retained by exactly one local TUI. A resumed chat must reauthenticate.
pub struct Attachment(Weak<LocalReader>);

impl std::fmt::Debug for Attachment {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("AssignedReadAttachment")
    }
}

impl Attachment {
    pub(crate) fn belongs_to(&self, owner: &Arc<LocalReader>) -> bool {
        self.0.ptr_eq(&Arc::downgrade(owner))
            && owner.book.lock().is_ok_and(|book| !book.closed)
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if let Some(owner) = self.0.upgrade() {
            owner.revoke();
        }
    }
}

pub(crate) struct LocalReader {
    pub(crate) runtime: OnceLock<Weak<crate::RuntimeAssembly>>,
    spawner: Weak<ManagedAgentSpawner>,
    plans: Arc<dyn PlanStore>,
    goals: Arc<dyn GoalStore>,
    broker: OnceLock<Arc<dyn ChildApprovalBroker>>,
    book: Mutex<Book>,
}

impl LocalReader {
    pub(crate) fn new(
        spawner: &Arc<ManagedAgentSpawner>, plans: Arc<dyn PlanStore>, goals: Arc<dyn GoalStore>,
    ) -> Self {
        Self { runtime: OnceLock::new(), spawner: Arc::downgrade(spawner), plans, goals,
            broker: OnceLock::new(), book: Mutex::new(Book::default()) }
    }

    pub(crate) fn attach(self: &Arc<Self>, broker: Arc<dyn ChildApprovalBroker>) -> Option<Attachment> {
        let book = self.book.lock().ok()?;
        if book.closed || self.broker.set(broker).is_err() {
            return None;
        }
        Some(Attachment(Arc::downgrade(self)))
    }

    pub(crate) fn revoke(&self) {
        let live = {
            let mut book = self.book.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            book.closed = true;
            book.pending.clear();
            std::mem::take(&mut book.live)
        };
        // The atomic fence also covers a worker registering after this call.
        for (_, fence, _) in live.values() {
            fence.invalidate();
        }
        if let Some(spawner) = self.spawner.upgrade() {
            for (id, (root, _, _)) in live {
                let _ = spawner.revoke_grant(&root, &id, None);
            }
        }
    }

    /// Independently resolve current stores and the shipped organization.
    /// No model-provided IDs, grant flags or plan fragments are accepted.
    fn resolve(
        &self, route: &Route, definitions: &[String; 3], input: &SpawnInput, epoch: u64,
    ) -> Option<Assignment> {
        let human = &route.human;
        if human.kind() != PrincipalKind::Human || human.surface() != IngressSurface::Tui
            || human.tier() < PermissionTier::Operator
            || human.approval_actor().as_ref() != Some(&route.actor)
            || !matches!(&route.actor, ApprovalActor::Operator { id } if id == "local-tui")
            || route.supervisor.session != input.parent_session_id
            || route.handoff != input.handoff_call_id
            || input.ceiling.is_some()
            || route.worker != "assigned-reader" || route.supervisor.role != "assigned-read-supervisor"
            || route.issuer.role != "root-orchestrator"
            || ![human.id(), route.worker.as_str(), route.issuer.role.as_str(),
                route.supervisor.role.as_str(), route.root.as_str(), route.issuer.session.as_str(),
                route.supervisor.session.as_str(), route.issuer.handoff.as_str(),
                route.supervisor.handoff.as_str(), route.handoff.as_str(),
                route.workspace.tenant().as_str(), route.workspace.workspace().as_str(),
                route.workspace.canonical_root().to_str()?].iter().all(|s| safe_label(s))
        {
            return None;
        }
        let task = input.instructions.as_deref()?;
        if !safe_label(task) { return None; }
        let plan = self.plans.current().ok()?;
        let goal = self.goals.current().ok()?;
        let meta = self.plans.plan_meta(&plan.id).ok()?;
        if meta.archived || meta.approval != PlanApproval::Confirmed
            || goal.status != GoalStatus::Active || goal.revision == 0
            || goal.plan_id.as_ref() != Some(&plan.id) || goal.plan_revision != Some(plan.revision)
            || plan.goal_id.as_deref() != Some(goal.id.as_str())
            || plan.tenant.as_ref() != Some(route.workspace.tenant()) || goal.tenant != plan.tenant
            || plan.revision.value() == 0 || !goal.constraints.is_empty()
            || !goal.open_questions.is_empty()
        {
            return None;
        }
        let mut candidates = plan.nodes.iter().filter(|n|
            n.status == PlanNodeStatus::InProgress && n.objective == task
            && n.assignment.as_ref().is_some_and(|a| a.worker == route.worker));
        let node = candidates.next()?;
        let assigned = node.assignment.as_ref()?;
        if candidates.next().is_some() || assigned.attempt == 0
            || !matching_context(input, node.id.as_str(), task)
            || plan.nodes.iter().filter(|n| n.id == node.id).count() != 1
            || !workspace_read(&node.read_scope, &node.write_scope, &node.forbidden_scope)
            || !node.invalidation_conditions.is_empty()
            || !node.dependencies.is_empty()
            || ![node.id.as_str(), goal.id.as_str(), plan.id.as_str()].iter().all(|s| safe_label(s))
        {
            return None;
        }
        let [PathOrSymbol::Path(path)] = node.read_scope.as_slice() else { return None };
        let (job, criterion) = if assigned.job.is_some() {
            let scope = harw_job_core::JobScope::new(route.workspace.tenant().clone(),
                route.workspace.workspace().clone(), ApprovalActor::Operator { id: human.id().to_owned() });
            let id = harw_plan_bridge::assigned_read::selected_job(&plan, node, &scope)?;
            let (literal, digest) = harw_plan_bridge::assigned_read::criterion(node)?;
            if literal != path.as_str() || plan.nodes.iter().filter(|candidate|
                candidate.assignment.as_ref().and_then(|a| a.job.as_ref()) == assigned.job.as_ref()
            ).count() != 1 { return None; }
            (Some(id), Some(digest))
        } else {
            (None, None)
        };
        let org = default_organization().ok()?;
        let families = builtin_family_definitions().ok()?;
        if org.root.agent.id.to_string() != definitions[0]
            || org.root.agent.id.name != route.issuer.role || org.root.agent.version.is_some()
        {
            return None;
        }
        let mut member = None;
        for cell in &org.cells {
            let clan = org.clan(&cell.clan)?;
            if clan.leader.id.to_string() != definitions[1]
                || clan.leader.id.name != route.supervisor.role
                || clan.leader.version.is_some()
                || !harw_plan_bridge::CellPlan::from_cell(cell, Some(clan), &plan).ok()?
                    .members.contains(&node.id)
            {
                continue;
            }
            let family = families.get(harw_registry_defaults::embedded_agents::ASSIGNED_READ_FAMILY_NAME)?;
            if member.is_some() || family.id != clan.family.id
                || clan.family.version.as_ref().is_some_and(|v| v != &family.version)
                || !family.orchestrators.iter().any(|r| r.id == clan.leader.id && r.version.is_none())
                || !family.workers.iter().any(|r| r.id.to_string() == definitions[2]
                    && r.id.name == route.worker && r.version.is_none())
                || (!family.universe.capabilities.is_empty()
                    && !family.universe.capabilities.iter().any(|c| c == "fs.read"))
            {
                return None;
            }
            member = Some(Assignment {
                path: path.clone(), job: job.clone(), criterion: criterion.clone(),
                family: family.id.to_string(), clan: clan.id.clone(), cell: cell.id.clone(),
                plan: plan.id.to_string(), revision: plan.revision.value(),
                goal: goal.id.to_string(), goal_revision: goal.revision,
                task: node.id.to_string(), attempt: assigned.attempt.to_string(), authority_epoch: epoch,
            });
        }
        // Refuse a plan/goal transition racing resolution. No snapshots
        // or approval flags are supplied by the handoff itself.
        let current_goal = self.goals.current().ok()?;
        let current_plan = self.plans.current().ok()?;
        if current_goal.id != goal.id || current_goal.revision != goal.revision
            || current_goal.status != goal.status || current_goal.tenant != goal.tenant
            || current_plan.id != plan.id || current_plan.revision != plan.revision
            || current_plan.tenant != plan.tenant || self.plans.plan_meta(&plan.id).ok()? != meta
        {
            return None;
        }
        member
    }

    async fn ask(
        &self, offer: &ReadOffer, assignment: &Assignment, input: &SpawnInput,
        action: &'static str, expires: Instant,
    ) -> Result<(Powers, harw_types::ContentDigest), AgentSpawnError> {
        let route = offer.route();
        let a = assignment;
        let remaining = expires.checked_duration_since(Instant::now()).ok_or_else(denied)?;
        if self.book.lock().map_err(|_| denied())?.closed { return Err(denied()); }
        let label = match action {
            APPOINT => "Appoint this supervisor. Permit the named issuer to delegate one workspace read through it to this worker only. No own execution or further delegation.",
            EXECUTE => "Approve this worker start and one fs.read of the exact file below. No writing, network, process or further delegation.",
            _ => return Err(denied()),
        };
        let request = ChildApprovalRequest {
            child: route.supervisor.session.clone(), role: route.supervisor.role.clone(),
            tree_path: vec![route.issuer.role.clone(), route.supervisor.role.clone()],
            reason: Some(format!("{label} File {:?}, task {} #{} in {} @{}.", a.path, a.task,
                a.attempt, a.plan, a.revision)), timeout: remaining,
            call: ToolCall {
                id: harw_types::ToolCallId::new(), name: ToolName::new(action),
                arguments: serde_json::json!({
                    "path": &a.path, "job": &a.job, "required_digest": &a.criterion,
                    "release": offer.id(), "epoch": a.authority_epoch,
                    "operator": route.human.id(), "actor": "local-tui",
                    "tenant": route.workspace.tenant().as_str(),
                    "workspace": route.workspace.workspace().as_str(),
                    "root_path": route.workspace.canonical_root().to_str().ok_or_else(denied)?,
                    "root": [route.root.as_str(), &route.root_snapshot.to_string()],
                    "issuer": [&route.issuer.role, route.issuer.session.as_str(),
                        route.issuer.handoff.as_str(), &route.issuer.snapshot.to_string()],
                    "supervisor": [&route.supervisor.role, route.supervisor.session.as_str(),
                        route.supervisor.handoff.as_str(), &route.supervisor.snapshot.to_string()],
                    "reader": [&route.worker, &route.worker_snapshot.to_string(), route.handoff.as_str()],
                    "membership": [&a.family, &a.clan, &a.cell],
                    "goal": [&a.goal, a.goal_revision], "plan": [&a.plan, a.revision],
                    "task": [&a.task, &a.attempt, &input.instructions],
                    "context": &input.context, "ceiling": "inherit",
                }),
            },
        };
        // Hash exactly what the local broker receives, including a distinct
        // challenge for each question. No response means no receipt.
        let question = serde_json::to_vec(&("harw.assigned-read.question.v1",
            &request.call, &request.child, &request.role, &request.tree_path, &request.reason,
            &route.human, &route.actor, remaining)).map_err(|_| denied())?;
        let answer = self.broker.get().ok_or_else(denied)?.submit(request).ok_or_else(denied)?;
        if !matches!(tokio::time::timeout(remaining, answer).await,
            Ok(Ok(ChildApprovalAnswer::Approve))) || Instant::now() >= expires
        {
            return Err(denied());
        }
        // Exactly the enumerated decision above. Neither a plan nor a
        // pass-on declaration may enter this constructor.
        let receipt = harw_types::ContentDigest::of(&serde_json::to_vec(&(
            "harw.assigned-read.approved.v1", harw_types::ContentDigest::of(&question),
            action, jiff::Timestamp::now(),
        )).map_err(|_| denied())?);
        Ok((Powers { appoint_supervisor: true, delegate_read_execution: true,
            issue_derived_read: true, distribute_to_reader: true }, receipt))
    }
}

impl AssignedReadOwner for LocalReader {
    fn executor(&self) -> Option<Arc<dyn harw_tools::executor::ToolExecutor>> {
        self.runtime.get()?.upgrade()?;
        Some(Arc::new(harw_tool_fs::FsReadExecutor { max_bytes: 65_536 }))
    }

    fn begin_read(&self, receipt: &harw_core::child_controller::assigned_receipt::AssignedChildReceipt,
        call: &harw_types::ToolCallId) -> Option<harw_tools::executor::FinishAssignedRead> {
        let runtime = self.runtime.get()?.upgrade()?;
        let plans = Arc::clone(&self.plans);
        let receipt = receipt.clone();
        let current = move |runtime: &crate::RuntimeAssembly,
            r: &harw_core::child_controller::assigned_receipt::AssignedChildReceipt| {
            runtime.assigned_child_live(r) && plans.current().is_ok_and(|plan|
                runtime.assigned_child_for_plan(&plan).as_ref() == Some(r))
        };
        if !current(&runtime, &receipt) { return None; }
        let job = if receipt.assignment().job.is_some() {
            Some(crate::task_selection::assigned_child::begin_read(&runtime, &receipt, call)?)
        } else { None };
        Some(Box::new(move |digest, observed| {
            current(&runtime, &receipt) && match job {
                Some(attempt) => attempt.finish(&runtime, &receipt, digest, observed),
                None => receipt.grant_current(),
            }
        }))
    }

    fn preview(&self, _: &SessionId, _: &SessionId) -> Option<Release> {
        // No prospective authority. An offer is tied to a real tool call.
        None
    }

    fn review<'a>(&'a self, offer: ReadOffer, input: &'a SpawnInput) -> Review<'a> {
        Box::pin(async move {
            let expires = Instant::now().checked_add(TTL).ok_or_else(denied)?;
            let route = offer.route();
            let key = route.handoff.as_str().to_owned();
            let epoch = self.book.lock().map_err(|_| denied())?.reserve(&key)?;
            let definitions = offer.definitions().clone();
            let assignment = self.resolve(route, &definitions, input, epoch).ok_or_else(denied)?;
            let (inherited, appointment) = self.ask(&offer, &assignment, input, APPOINT, expires).await?;
            if self.resolve(route, &definitions, input, epoch).as_ref() != Some(&assignment) {
                return Err(denied());
            }
            let (user, execution) = self.ask(&offer, &assignment, input, EXECUTE, expires).await?;
            let release = offer.release(assignment, user, inherited, expires, [appointment, execution]);
            let mut book = self.book.lock().map_err(|_| denied())?;
            if book.closed || !release.covers(&release.route, Instant::now()) {
                return Err(denied());
            }
            book.pending.insert(key, Pending { release, definitions, input: input.clone() });
            Ok(())
        })
    }

    fn finish_review(&self, handoff: &harw_types::ToolCallId) {
        if let Ok(mut book) = self.book.lock() {
            book.pending.remove(handoff.as_str());
        }
    }

    fn consume(&self, route: &Route, input: &SpawnInput) -> Result<Option<Release>, AgentSpawnError> {
        let key = route.handoff.as_str();
        let mut book = self.book.lock().map_err(|_| denied())?;
        let Some(pending) = book.pending.remove(key) else {
            return if book.handoffs.contains(key) { Err(denied()) } else { Ok(None) };
        };
        drop(book);
        let release = pending.release;
        if !same_input(&pending.input, input) || !release.covers(route, Instant::now())
            || self.resolve(route, &pending.definitions, input, release.assignment.authority_epoch)
                .as_ref() != Some(&release.assignment)
        {
            return Err(denied());
        }
        let mut book = self.book.lock().map_err(|_| denied())?;
        let now = Instant::now();
        if book.closed || !release.covers(route, now) { return Err(denied()); }
        book.live.retain(|_, (_, _, end)| *end > now);
        book.live.insert(release.id.to_string(),
            (route.root.clone(), release.fence.clone(), release.expires));
        Ok(Some(release))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Closed;
    impl ChildApprovalBroker for Closed {
        fn submit(&self, _: ChildApprovalRequest)
            -> Option<tokio::sync::oneshot::Receiver<ChildApprovalAnswer>>
        {
            None
        }
    }

    #[test]
    fn local_attachment_is_single_owner_and_drop_fences_consumed_reads() {
        let owner = || Arc::new(LocalReader {
            runtime: OnceLock::new(), spawner: Weak::new(),
            plans: Arc::new(harw_plan::InMemoryPlanStore::new()),
            goals: Arc::new(harw_plan::InMemoryGoalStore::new()),
            book: Mutex::new(Book::default()),
            broker: OnceLock::new(),
        });
        let first = owner();
        let other = owner();
        let attachment = first.attach(Arc::new(Closed));
        assert!(attachment.as_ref().is_some_and(|ui| ui.belongs_to(&first) && !ui.belongs_to(&other)));
        assert!(first.attach(Arc::new(Closed)).is_none());
        let fence = Revocation::default();
        if let Ok(mut book) = first.book.lock() {
            book.live.insert("one".into(), (SessionId::new(), fence.clone(), Instant::now() + TTL));
        }
        assert!(!fence.revoked());
        drop(attachment);
        assert!(fence.revoked());
        assert!(first.book.lock().is_ok_and(|mut book| book.reserve("late").is_err()));
        assert!(other.book.lock().is_ok_and(|mut book| book.reserve("late").is_ok()));
    }

    #[test]
    fn cancelled_reviews_cannot_replay_or_reuse_an_epoch() {
        let mut book = Book::default();
        assert_eq!(book.reserve("read-1").ok(), Some(1));
        assert!(book.reserve("read-1").is_err());
        assert_eq!(book.reserve("read-2").ok(), Some(2));
        book.closed = true;
        assert!(book.reserve("read-3").is_err());
    }

    #[test]
    fn assigned_read_never_widens_a_path_or_ignores_a_forbidden_scope() {
        let all = [PathOrSymbol::Path("**".into())];
        let narrow = [PathOrSymbol::Path("docs/guide.md".into())];
        assert!(!workspace_read(&all, &[], &[]));
        assert!(!workspace_read(&[], &[], &[]));
        assert!(workspace_read(&narrow, &[], &[]));
        assert!(!workspace_read(&narrow, &[], &all));
        for path in [".env", "../other", "foo/*", "a?", "docs/./file", "/etc/passwd"] {
            assert!(!workspace_read(&[PathOrSymbol::Path(path.into())], &[], &[]));
        }
        assert!(!workspace_read(&all, &narrow, &[]));
        assert!(!workspace_read(&all, &[], &narrow));
    }

    #[test]
    fn assigned_wave_binds_one_exact_task_and_rejects_context_injection() {
        let mut input = SpawnInput {
            parent_session_id: SessionId::new(), handoff_call_id: harw_types::ToolCallId::new(),
            instructions: Some("review".into()), ceiling: None, context: serde_json::json!({
                "id":"assigned-read-1", "role":"assigned-reader","task":"review",
                "question":{"id":"assigned-read-1","question":"review"},
                "wave":{"tool":"delegate_wave","position":1,"size":1}
            }),
        };
        assert!(matching_context(&input, "assigned-read-1", "review"));
        assert!(!matching_context(&input, "assigned-read-2", "review"));
        assert!(!matching_context(&input, "assigned-read-1", "replace"));
        input.context["wave"]["size"] = serde_json::json!(2);
        assert!(!matching_context(&input, "assigned-read-1", "review"));
        input.context["wave"]["size"] = serde_json::json!(1);
        input.context["grant"] = serde_json::json!("*");
        assert!(!matching_context(&input, "assigned-read-1", "review"));
    }

    #[test]
    fn release_input_pins_parent_handoff_text_and_even_empty_context_shape() {
        let input = SpawnInput {
            parent_session_id: SessionId::new(), handoff_call_id: harw_types::ToolCallId::new(),
            instructions: Some("review".to_owned()), context: serde_json::Value::Null, ceiling: None,
        };
        assert!(same_input(&input, &input.clone()));
        let mut bad = input.clone();
        bad.context = serde_json::json!({});
        assert!(!same_input(&input, &bad));
        bad = input.clone();
        bad.instructions = None;
        assert!(!same_input(&input, &bad));
        bad = input.clone();
        bad.handoff_call_id = harw_types::ToolCallId::new();
        assert!(!same_input(&input, &bad));
        bad = input.clone();
        bad.parent_session_id = SessionId::new();
        assert!(!same_input(&input, &bad));
    }
}

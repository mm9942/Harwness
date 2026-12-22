//! Discovers WorkDriver proposals and routes each through the root tool
//! policy and the existing one-shot TUI approval channel.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_authority::Permission;
use harw_core::turn_loop::{check_approval, find_executor};
use harw_core::{AgentSession, InteractionMode, SessionState};
use harw_extension_api::ApprovalDecision;
use harw_operations::OpContext;
use harw_ops::work_driver::{
    WorkDriverProposal, frozen_start_is_current, is_work_driver_job, proposed_starts,
    require_prepared_launch,
};
use harw_runtime::ServiceSurface;
use harw_session_store::JobStore;
use harw_tools::{ToolCall, ToolExecutionContext, ToolName, ToolOutput, TracedToolExecutor};
use harw_types::{
    ApprovalActor, IngressSurface, PermissionTier, Principal, PrincipalKind, ToolCallId, TurnId,
    WorkId,
};
use tokio::sync::oneshot;

use super::{ChatApp, Role, approval_dialog_key_is_armed, child_approvals};
use crate::approval::{ApprovalPrompt, TuiApprovalHandler};
use crate::approval_dialog::{ApprovalChoice, ApprovalDialog, ApprovalDialogRequest, DialogAction};
use crate::gateway::ChatGateway;
use crate::{WorkDriverLaunchPhase, WorkDriverLauncher};

const OBSERVE_INTERVAL: Duration = Duration::from_secs(4);
const MAX_RECENT_SESSION_PROPOSALS: usize = 64;
const ENQUEUE: &str = "work_driver.enqueue";

#[derive(Default)]
pub(crate) struct StartState {
    launcher: Option<WorkDriverLauncher>,
    last_read: Option<Instant>,
    read: Option<oneshot::Receiver<Vec<WorkDriverProposal>>>,
    seen: VecDeque<WorkId>,
    reviewed: Option<(Arc<OpContext>, WorkDriverProposal)>,
    pending: Option<Pending>,
    result: Option<Submission>,
}

struct Submission {
    reply: oneshot::Receiver<String>,
    report_here: bool,
}

struct Pending {
    mode: InteractionMode,
    shown: Instant,
    deadline: Instant,
    prompt: ApprovalPrompt,
    handler: Arc<TuiApprovalHandler>,
    context: ToolExecutionContext,
    store: Arc<JobStore>,
    principal: Principal,
    proposal_id: WorkId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartDecision {
    Approve,
    Decline,
    Expire,
}

impl StartState {
    pub(crate) fn new(launcher: Option<WorkDriverLauncher>) -> Self {
        Self {
            launcher,
            ..Self::default()
        }
    }

    /// Only a committed chat switch drops reviews and proposals. Preparation
    /// already approved by the operator may still be running in the old chat.
    pub(crate) fn switched_session(&mut self) {
        let mut next = Self::new(self.launcher.clone());
        if let Some(mut submission) = self.result.take() {
            submission.report_here = false;
            next.result = Some(submission);
        }
        *self = next;
    }

    fn completed_start(&mut self) -> Option<String> {
        let submission = self.result.as_mut()?;
        let message = match submission.reply.try_recv() {
            Ok(text) => submission.report_here.then_some(text),
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => None,
        };
        self.result = None;
        message
    }

    /// The launcher can exist independently of the LIVE activity filter.
    pub(super) fn needs_refresh(&self) -> bool {
        self.result.is_some() || self.read.is_some() || self.last_read.is_some()
    }

    pub(super) fn is_open(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn has_launcher(&self) -> bool {
        self.launcher.is_some()
    }

    pub(super) fn queue_reviewed(&mut self, context: Arc<OpContext>, proposal: WorkDriverProposal) {
        self.reviewed = Some((context, proposal));
    }

    fn can_discover(&self, app: &ChatApp) -> bool {
        // Automatic proposals need a worker that can reopen the approved target.
        self.launcher.is_some()
            && self.pending.is_none()
            && self.result.is_none()
            && approval_unobstructed(app)
            && app.approval.pending_approval_dialog.is_none()
            && app.approval.pending_host_permit_dialog.is_none()
    }

    fn prepare_discovery(&mut self, app: &ChatApp, queued_action: bool) -> bool {
        // Enter clears the editor before the event loop picks up Submit.
        // Leave both the draft and the submitted message ahead of automatic
        // prompts. An explicitly reviewed Plan keeps its separate handoff.
        let chat_idle = app.interaction.input.is_empty()
            && app.turn_ui.deferred_input.is_empty()
            && app.turn_ui.pending_turns.is_empty()
            && !queued_action;
        if self.can_discover(app) && (self.reviewed.is_some() || chat_idle) {
            return true;
        }
        // Re-read durable jobs and declines after the chat or picker returns.
        if self.read.take().is_some() {
            self.last_read = None;
        }
        false
    }

    /// Advances discovery only while the TUI can open a root approval prompt.
    pub(super) async fn poll(
        &mut self,
        app: &mut ChatApp,
        gateway: &mut dyn ChatGateway,
        handler: &TuiApprovalHandler,
        queued_action: bool,
    ) -> bool {
        let mut changed = false;
        if let Some(text) = self.completed_start() {
            app.push_line(Role::System, text);
            changed = true;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| Instant::now() >= pending.deadline)
        {
            self.finish(app, gateway, StartDecision::Expire).await;
            return true;
        }
        if !self.prepare_discovery(app, queued_action) {
            return changed;
        }
        let Some(runtime) = local_runtime(app) else {
            return changed;
        };
        let Some(store) = runtime.job_store().cloned() else {
            return changed;
        };
        let principal = runtime.principal().clone();
        let session = gateway.session_mut();
        let name = ToolName::new(ENQUEUE);
        if let Some((review, _)) = &self.reviewed
            && (session.mode() != InteractionMode::Work
                || review.session_id() != session.id()
                || !session
                    .spawn_context()
                    .is_some_and(|spawn| &spawn.sandbox == review.sandbox()))
        {
            self.reviewed = None;
            app.push_line(
                Role::System,
                "The reviewed WorkDriver session or its permissions changed.",
            );
            return true;
        }
        if matches!(
            session.mode(),
            InteractionMode::Plan | InteractionMode::Explore
        ) {
            return changed;
        }
        let Some(spawn) = session.spawn_context() else {
            return changed;
        };
        if !matches!(session.state(), SessionState::Idle) {
            return changed;
        }
        if !spawn
            .sandbox
            .permissions()
            .contains(Permission::ExecuteProcess)
            || !matches!(
                &spawn.approval_actor,
                Some(actor @ ApprovalActor::Operator { .. })
                    if Some(actor) == principal.approval_actor().as_ref()
            )
            || find_executor(session, &name).is_none()
        {
            if self.reviewed.take().is_some() {
                app.push_line(
                    Role::System,
                    "WorkDriver approval is unavailable for this plan.",
                );
                return true;
            }
            return changed;
        }
        let context =
            ToolExecutionContext::new(session.id().clone(), TurnId::new(), spawn.sandbox.clone());
        let explicit = self.reviewed.is_some();
        let proposal = if let Some((_, proposal)) = self.reviewed.take() {
            self.read = None;
            Some(proposal)
        } else if let Some(read) = self.read.as_mut() {
            let proposals = match read.try_recv() {
                Ok(proposal) => proposal,
                Err(oneshot::error::TryRecvError::Empty) => return changed,
                Err(oneshot::error::TryRecvError::Closed) => Vec::new(),
            };
            self.read = None;
            proposals
                .into_iter()
                .find(|proposal| !self.seen.contains(&proposal.id))
        } else {
            None
        };
        if let Some(proposal) = proposal {
            let justification = if explicit {
                "Start the exact plan snapshot reviewed in the Plan dialog in a detached WorkDriver."
            } else if proposal.arguments.get("plan_target").is_some() {
                "The current independent plan has Ready work for the WorkDriver."
            } else {
                "An active goal has work ready for the WorkDriver."
            };
            let call = ToolCall {
                id: ToolCallId::new(),
                name,
                arguments: proposal.arguments,
            };
            let ApprovalDecision::AskUser(request) = check_approval(session, &call).await else {
                if explicit {
                    app.push_line(
                        Role::System,
                        "WorkDriver approval is unavailable for this plan.",
                    );
                    return true;
                }
                return changed;
            };
            let (local_handler, mut prompt_rx) = TuiApprovalHandler::with_scope_and_timeout(
                handler.scope().clone(),
                handler.timeout(),
            );
            if !local_handler.open_prompt(&request, &call) {
                return changed;
            }
            let Ok(prompt) = prompt_rx.try_recv() else {
                return changed;
            };
            let shown = Instant::now();
            let deadline = shown + handler.timeout();
            child_approvals::yield_to_root(app);
            app.approval.pending_approval_dialog =
                Some(start_dialog(app, call, justification, deadline));
            if self.seen.len() == MAX_RECENT_SESSION_PROPOSALS {
                self.seen.pop_front();
            }
            self.seen.push_back(proposal.id.clone());
            self.pending = Some(Pending {
                mode: session.mode(),
                shown,
                deadline,
                prompt,
                handler: local_handler,
                context,
                store,
                principal,
                proposal_id: proposal.id,
            });
            return true;
        }
        if self
            .last_read
            .is_some_and(|at| at.elapsed() < OBSERVE_INTERVAL)
        {
            return changed;
        }
        let ctx = runtime.op_context(
            ServiceSurface::ModelTool,
            context.session_id().clone(),
            context.turn_id().clone(),
            context.sandbox().clone(),
        );
        let (send, receive) = oneshot::channel();
        self.read = Some(receive);
        self.last_read = Some(Instant::now());
        tokio::task::spawn_blocking(move || {
            let proposals = discover(&ctx, &store, &principal).unwrap_or_else(|error| {
                tracing::debug!(%error, "could not inspect WorkDriver proposals");
                Vec::new()
            });
            let _ = send.send(proposals);
        });
        changed
    }

    pub(super) async fn route_key(
        &mut self,
        app: &mut ChatApp,
        gateway: &mut dyn ChatGateway,
        key: crossterm::event::KeyEvent,
    ) -> bool {
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        if !approval_unobstructed(app) {
            return false;
        }
        let armed = approval_dialog_key_is_armed(key, pending.shown.elapsed());
        if let Some(dialog) = app.approval.pending_approval_dialog.as_mut()
            && let DialogAction::Decided(choice) = dialog.handle_key(key, armed)
        {
            let in_time = Instant::now() < pending.deadline;
            let decision = match (choice, in_time) {
                (ApprovalChoice::Approve, true) => StartDecision::Approve,
                (ApprovalChoice::Reject { .. }, true) => StartDecision::Decline,
                _ => StartDecision::Expire,
            };
            self.finish(app, gateway, decision).await;
        }
        true
    }

    async fn finish(
        &mut self,
        app: &mut ChatApp,
        gateway: &mut dyn ChatGateway,
        decision: StartDecision,
    ) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        app.approval.pending_approval_dialog = None;
        let request = pending.prompt.request().clone();
        let call = pending.prompt.call().clone();
        let delivered = match decision {
            StartDecision::Approve => pending.prompt.approve(),
            StartDecision::Decline => pending.prompt.reject("WorkDriver start declined"),
            StartDecision::Expire => pending.prompt.reject("WorkDriver approval expired"),
        };
        let resolution = pending.handler.await_resolution(&request).await;
        if delivered
            && decision == StartDecision::Decline
            && matches!(resolution, harw_core::ApprovalResolution::Reject { .. })
        {
            app.push_line(
                Role::System,
                format!("WorkDriver start declined ({}).", pending.proposal_id),
            );
            let result = tokio::task::spawn_blocking(move || {
                let workspace = pending.context.sandbox().workspace();
                pending.store.record_work_driver_decline(
                    &pending.principal,
                    workspace.tenant(),
                    workspace.workspace(),
                    &pending.proposal_id,
                )
            })
            .await;
            if !matches!(result, Ok(Ok(()))) {
                tracing::debug!(?result, "could not store WorkDriver decline");
                app.push_line(
                    Role::System,
                    "WorkDriver decline could not be saved for future sessions.".to_owned(),
                );
            }
            return;
        }
        if decision == StartDecision::Expire {
            app.push_line(Role::System, "WorkDriver start approval expired.");
            return;
        }
        if !delivered
            || decision != StartDecision::Approve
            || !matches!(resolution, harw_core::ApprovalResolution::Approve)
        {
            return;
        }
        let session = gateway.session_mut();
        let ctx = pending.context;
        if !matches!(session.state(), SessionState::Idle)
            || session.mode() != pending.mode
            || session.id() != ctx.session_id()
            || !session.spawn_context().is_some_and(|spawn| {
                &spawn.sandbox == ctx.sandbox()
                    && spawn
                        .sandbox
                        .permissions()
                        .contains(Permission::ExecuteProcess)
                    && matches!(&spawn.approval_actor, Some(actor @ ApprovalActor::Operator { .. })
                        if Some(actor) == pending.principal.approval_actor().as_ref())
            })
        {
            return;
        }
        let Some(executor) = find_executor(session, &call.name) else {
            return;
        };
        let Some(launcher) = self.launcher.clone() else {
            return;
        };
        let Some(runtime) = local_runtime(app) else {
            return;
        };
        let review = runtime.op_context(
            ServiceSurface::ModelTool,
            ctx.session_id().clone(),
            ctx.turn_id().clone(),
            ctx.sandbox().clone(),
        );
        let arguments = call.arguments.clone();
        let (send, receive) = oneshot::channel();
        self.result = Some(Submission {
            reply: receive,
            report_here: true,
        });
        tokio::spawn(async move {
            let prepare = Arc::clone(&launcher);
            let id = pending.proposal_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                if !frozen_start_is_current(&review, &id, &arguments) {
                    return Err(
                        "The approved goal or plan changed or is unavailable. Review it again."
                            .into(),
                    );
                }
                prepare(&id, WorkDriverLaunchPhase::Prepare)
            })
            .await;
            if let Err(error) = launch_result(result) {
                let text = format!("WorkDriver preparation failed. {error}");
                let _ = send.send(crate::sanitize::sanitize_inline(&text));
                return;
            }
            let admission = executor.traced_execute_placed(&ctx, &call);
            // Observation is optional, preparation is mandatory. A lost
            // binding can never switch the launch to direct execution.
            let result = require_prepared_launch(pending.proposal_id.clone(), admission).await;
            let (mut text, admitted) = match result.output {
                Ok(ToolOutput::Text { content }) => (content, true),
                Ok(ToolOutput::Json { .. }) => ("WorkDriver job submitted.".to_owned(), true),
                Ok(ToolOutput::Error { message }) => (message, false),
                Err(error) => (error.to_string(), false),
            };
            if admitted {
                let result = tokio::task::spawn_blocking(move || {
                    let workspace = ctx.sandbox().workspace();
                    let record = pending.store.get(&pending.proposal_id)
                        .map_err(|error| error.to_string())?;
                    if !is_work_driver_job(&record)
                        || !harw_ops::work_driver::has_admitted_launch(&record)
                        || !harw_ops::work_driver::admitted_launch_matches(
                            &record,
                            pending.store.work_driver_launch_digest(&pending.proposal_id)
                                .map_err(|error| error.to_string())?,
                        )
                        || record.scope.tenant() != workspace.tenant()
                        || record.scope.workspace() != workspace.workspace()
                        || !matches!(record.scope.submitter(), ApprovalActor::Operator { id } if id == pending.principal.id())
                    {
                        return Err("WorkDriver job does not match the approved target".to_owned());
                    }
                    launcher(&pending.proposal_id, WorkDriverLaunchPhase::Launch)
                })
                .await;
                if let Err(error) = launch_result(result) {
                    text.push_str(&format!(" Worker start failed. {error}"));
                }
            }
            let _ = send.send(crate::sanitize::sanitize_inline(&text));
        });
    }
}

fn discover(
    ctx: &OpContext,
    store: &JobStore,
    principal: &Principal,
) -> Result<Vec<WorkDriverProposal>, String> {
    let workspace = ctx.sandbox().workspace();
    let declines = store
        .read_work_driver_declines(principal, workspace.tenant(), workspace.workspace())
        .map_err(|error| error.to_string())?;
    let mut proposals = proposed_starts(ctx).map_err(|error| error.to_string())?;
    proposals.retain(|proposal| !declines.contains(&proposal.id));
    Ok(proposals)
}

fn start_dialog(
    app: &ChatApp,
    call: ToolCall,
    justification: &str,
    deadline: Instant,
) -> ApprovalDialog {
    ApprovalDialog::new(ApprovalDialogRequest {
        call,
        cwd: Some(app.project_root().to_owned()),
        justification: Some(justification.to_owned()),
        risk: None,
        origin: None,
        remember_rule: None,
        deadline,
        reason_input_enabled: false,
    })
    .once_only()
}

// These views render before the approval dialog. Their navigation keys
// must never confirm a hidden WorkDriver start.
fn approval_unobstructed(app: &ChatApp) -> bool {
    #[cfg(all(unix, feature = "onion-terminal"))]
    if let Some(workspace) = &app.terminal_workspace
        && workspace.borrow().visible()
    {
        return false;
    }
    app.session_ui.overlay.is_none()
        && !app.approval.sudo.is_open()
        && !app.session_ui.plan_ui.is_open()
}

fn launch_result(result: Result<Result<(), String>, tokio::task::JoinError>) -> Result<(), String> {
    result.map_err(|error| error.to_string())?
}

pub(super) fn plan_review_context(app: &ChatApp, session: &AgentSession) -> Option<OpContext> {
    let runtime = local_runtime(app)?;
    let sandbox = session.sandbox_for_mode(InteractionMode::Work)?;
    let spawn = session.spawn_context()?;
    if !sandbox.permissions().contains(Permission::ExecuteProcess)
        || !matches!(
            &spawn.approval_actor,
            Some(actor @ ApprovalActor::Operator { .. })
                if Some(actor) == runtime.principal().approval_actor().as_ref()
        )
    {
        return None;
    }
    Some(runtime.op_context(
        ServiceSurface::ModelTool,
        session.id().clone(),
        TurnId::new(),
        sandbox,
    ))
}

fn local_runtime(app: &ChatApp) -> Option<&harw_runtime::RuntimeAssembly> {
    app.runtime().map(Arc::as_ref).filter(|runtime| {
        let principal = runtime.principal();
        principal.kind() == PrincipalKind::Human
            && principal.surface() == IngressSurface::Tui
            && principal.tier() >= PermissionTier::Operator
            && runtime.operations().find_by_name(ENQUEUE).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_root::tests::runtime_backed_app;
    use crate::test_support::{TestError, TestResult, ctx};

    #[test]
    fn session_picker_keeps_navigation_out_of_one_shot_work_driver_approval() -> TestResult {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut runtime = runtime_backed_app()?;
        let app = &mut runtime.app;
        let mut start = StartState::new(Some(Arc::new(|_, _| Ok(()))));
        let id = WorkId::new();
        start.seen.push_back(id.clone());
        let (send, reply) = oneshot::channel();
        start.result = Some(Submission {
            reply,
            report_here: true,
        });
        app.open_session_picker(Vec::new());
        assert!(!approval_unobstructed(app));
        send.send("same chat".to_owned())
            .map_err(TestError::Unexpected)?;
        assert_eq!(start.completed_start().as_deref(), Some("same chat"));
        assert!(!start.can_discover(app));
        app.session_ui.overlay = None;
        assert!(start.can_discover(app));
        assert!(start.seen.contains(&id));

        let call = ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(ENQUEUE),
            arguments: serde_json::json!({"goal_id": "visible-goal"}),
        };
        let mut dialog = start_dialog(app, call, "fixture", Instant::now() + OBSERVE_INTERVAL);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Down), true),
            DialogAction::Stay
        ));
        assert!(matches!(
            dialog.handle_key(key(KeyCode::Enter), true),
            DialogAction::Decided(ApprovalChoice::Reject { .. })
        ));
        Ok(())
    }

    #[test]
    fn switched_chat_waits_for_inflight_start_without_displaying_its_reply() -> TestResult {
        let runtime = runtime_backed_app()?;
        let mut start = StartState::new(Some(Arc::new(|_, _| Ok(()))));
        let (send, reply) = oneshot::channel();
        start.result = Some(Submission {
            reply,
            report_here: true,
        });
        start.seen.push_back(WorkId::new());
        start.switched_session();
        assert!(start.seen.is_empty());
        assert!(start.needs_refresh());
        assert!(start.completed_start().is_none());
        assert!(!start.can_discover(&runtime.app));
        start.switched_session();
        send.send("old chat".to_owned())
            .map_err(TestError::Unexpected)?;
        assert!(start.completed_start().is_none());
        assert!(start.can_discover(&runtime.app));
        assert!(!start.needs_refresh());
        Ok(())
    }

    #[tokio::test]
    async fn resumed_discovery_skips_declined_goal_and_cancelled_plan() -> TestResult {
        use harw_operations::{OpInput, Operation, ServiceMap};
        use harw_ops::work_driver::{
            WorkDriverCaller, WorkDriverEnqueueOperation, WorkDriverStopOperation,
            latest_owned_activity_matching,
        };
        use harw_plan::{
            Criterion, FileGoalStore, FilePlanStore, Goal, GoalAction, GoalId, GoalStatus,
            GoalStore, PlanAction, PlanId, PlanNodeStatus, PlanStore, PlanToolConfig, TaskId,
            VerificationStep,
        };

        let dir = tempfile::tempdir().map_err(ctx("fixture"))?;
        let root = dir.path().canonicalize().map_err(ctx("workspace"))?;
        let goals = || -> TestResult<Arc<dyn GoalStore>> {
            Ok(Arc::new(
                FileGoalStore::new(root.join("goal")).map_err(ctx("goals"))?,
            ))
        };
        let plans = || -> TestResult<Arc<dyn PlanStore>> {
            Ok(Arc::new(
                FilePlanStore::new(root.join("plan")).map_err(ctx("plans"))?,
            ))
        };
        let goal = Goal {
            id: GoalId::new("active-goal"),
            revision: 0,
            statement: "Produce the fixture".into(),
            non_goals: vec![],
            invariants: vec![],
            acceptance_criteria: vec![Criterion {
                description: "The fixture exists".into(),
                verification: vec![VerificationStep::Artifact {
                    path: "proof".into(),
                }],
            }],
            constraints: vec![],
            open_questions: vec![],
            status: GoalStatus::Active,
            plan_id: None,
            plan_revision: None,
            evidence: vec![],
            created_at: harw_plan::testing::fixture_time(),
            updated_at: harw_plan::testing::fixture_time(),
            tenant: None,
        };
        goals()?
            .apply(GoalAction::Set { goal }, "test")
            .map_err(ctx("goal"))?;
        let seed = plans()?;
        for action in [
            PlanAction::Create {
                plan_id: PlanId::new("active-plan"),
                goal: "Independent fixture".into(),
            },
            PlanAction::AddNode {
                node: harw_plan::testing::base_node("writer"),
            },
            PlanAction::SetStatus {
                id: TaskId::new("writer"),
                status: PlanNodeStatus::Ready,
                reason: None,
            },
        ] {
            seed.apply(action, "test").map_err(ctx("plan"))?;
        }
        drop(seed);
        let principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            "fixture",
            IngressSurface::Tui,
            PermissionTier::Operator,
        );
        let open = || -> TestResult<(Arc<JobStore>, OpContext)> {
            let jobs = Arc::new(JobStore::new(&root));
            let sandbox = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, &root)
                .map_err(ctx("sandbox"))?;
            let mut services = ServiceMap::new();
            services.insert(Arc::clone(&jobs));
            services.insert(principal.clone());
            services.insert(goals()?);
            services.insert(plans()?);
            services.insert(PlanToolConfig::enabled_defaults());
            services.insert(Arc::new(WorkDriverCaller::for_uia(None)));
            let session = harw_types::SessionId::new();
            Ok((
                jobs,
                OpContext::new(session, TurnId::new(), sandbox, services),
            ))
        };
        {
            let (jobs, session) = open()?;
            let both = discover(&session, &jobs, &principal).map_err(TestError::Unexpected)?;
            assert_eq!(both.len(), 2);
            let goal = both
                .iter()
                .find(|start| start.arguments.get("goal_id").is_some())
                .ok_or(TestError::Missing("goal proposal"))?;
            let scope = session.sandbox().workspace();
            jobs.record_work_driver_decline(
                &principal,
                scope.tenant(),
                scope.workspace(),
                &goal.id,
            )
            .map_err(ctx("decline"))?;
            assert!(jobs.get(&goal.id).is_err());
        }

        let (jobs, session) = open()?;
        let remaining = discover(&session, &jobs, &principal).map_err(TestError::Unexpected)?;
        let [plan] = remaining.as_slice() else {
            return Err(TestError::Missing("one independent plan"));
        };
        assert_eq!(plan.arguments["plan_target"]["plan_id"], "active-plan");
        let submit = || OpInput::model_tool(plan.arguments.clone());
        WorkDriverEnqueueOperation
            .run(&session, submit())
            .await
            .map_err(ctx("admission"))?;
        let activity = |jobs: &JobStore, session: &OpContext| {
            latest_owned_activity_matching(jobs, &principal, session.sandbox().workspace(), |id| {
                id == &plan.id
            })
            .map_err(ctx("activity"))?
            .ok_or(TestError::Missing("admitted plan"))
        };
        let active = activity(&jobs, &session)?;
        assert!(active.is_active());
        assert!(!frozen_start_is_current(
            &session,
            &plan.id,
            &plan.arguments
        ));
        assert!(
            WorkDriverEnqueueOperation
                .run(&session, submit())
                .await
                .is_err()
        );
        let stop = OpInput::model_tool(serde_json::json!({
            "job_id": plan.id.as_str(),
            "reason": "operator stop",
        }));
        WorkDriverStopOperation
            .run(&session, stop)
            .await
            .map_err(ctx("stop"))?;
        drop(session);
        drop(jobs);

        let (jobs, resumed) = open()?;
        let ended = activity(&jobs, &resumed)?;
        assert_eq!(ended.work_id, active.work_id);
        assert!(!ended.is_active());
        assert!(super::super::jobs_glue::work_driver_line(&ended).contains("cancelled"));
        assert_eq!(ended.reason.as_deref(), Some("operator stop"));
        let prompts = discover(&resumed, &jobs, &principal).map_err(TestError::Unexpected)?;
        assert!(prompts.is_empty());
        assert!(
            WorkDriverEnqueueOperation
                .run(&resumed, submit())
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn resumed_work_driver_discovery_yields_to_draft_and_submitted_chat() -> TestResult {
        use crate::events::{HarwEvent, harw_event_channel};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = super::super::tests::test_chat_app()?;
        let mut start = StartState::new(Some(Arc::new(|_, _| Ok(()))));
        start.switched_session();
        let (bus, mut events) = harw_event_channel();
        assert!(start.prepare_discovery(&app, !events.is_empty()));
        let (send, read) = oneshot::channel();
        start.read = Some(read);
        start.last_read = Some(Instant::now());
        app.interaction.input.insert_str("continue this chat");
        assert!(!start.prepare_discovery(&app, !events.is_empty()));
        assert!(send.send(Vec::new()).is_err());
        assert!(start.last_read.is_none());

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(super::super::handle_key(&mut app, enter, &bus));
        assert!(app.interaction.input.is_empty());
        assert!(!start.prepare_discovery(&app, !events.is_empty()));
        assert!(matches!(
            events.try_recv(),
            Ok(HarwEvent::Submit(text)) if text == "continue this chat"
        ));
        assert!(start.prepare_discovery(&app, !events.is_empty()));
        Ok(())
    }

    #[test]
    fn deferred_command_enter_never_becomes_an_automatic_start_answer() -> TestResult {
        use crate::tui_event::TuiEvent;
        let mut app = super::super::tests::test_chat_app()?;
        let mut start = StartState::new(Some(Arc::new(|_, _| Ok(()))));
        super::super::defer_busy_command(&mut app, "/compact".to_owned());
        assert!(!start.prepare_discovery(&app, false));
        assert_eq!(
            app.turn_ui.deferred_input.pop_front(),
            Some(TuiEvent::Paste("/compact".to_owned()))
        );
        assert!(!start.prepare_discovery(&app, false));
        assert!(matches!(
            app.turn_ui.deferred_input.pop_front(),
            Some(TuiEvent::Key(key)) if key.code == crossterm::event::KeyCode::Enter
        ));
        assert!(start.prepare_discovery(&app, false));
        Ok(())
    }

    #[test]
    fn automatic_discovery_requires_a_detached_launcher() -> TestResult {
        let runtime = runtime_backed_app()?;
        let launcher: WorkDriverLauncher = Arc::new(|_: &WorkId, _| Ok(()));
        assert!(StartState::new(Some(launcher)).can_discover(&runtime.app));
        assert!(!StartState::new(None).can_discover(&runtime.app));
        Ok(())
    }
}

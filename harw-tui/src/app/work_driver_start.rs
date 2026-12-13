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
pub(super) struct StartState {
    launcher: Option<WorkDriverLauncher>,
    last_read: Option<Instant>,
    read: Option<oneshot::Receiver<Vec<WorkDriverProposal>>>,
    seen: VecDeque<WorkId>,
    reviewed: Option<(Arc<OpContext>, WorkDriverProposal)>,
    pending: Option<Pending>,
    result: Option<oneshot::Receiver<String>>,
}

struct Pending {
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
    pub(super) fn new(launcher: Option<WorkDriverLauncher>) -> Self {
        Self {
            launcher,
            ..Self::default()
        }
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
            && app.pending_approval_dialog.is_none()
            && app.pending_host_permit_dialog.is_none()
            && (self.reviewed.is_some() || app.pending_turns.is_empty())
    }

    /// Advances discovery only while the TUI can open a root approval prompt.
    pub(super) async fn poll(
        &mut self,
        app: &mut ChatApp,
        gateway: &mut dyn ChatGateway,
        handler: &TuiApprovalHandler,
    ) -> bool {
        let mut changed = false;
        if let Some(result) = self.result.as_mut() {
            match result.try_recv() {
                Ok(text) => {
                    app.push_line(Role::System, text);
                    self.result = None;
                    changed = true;
                }
                Err(oneshot::error::TryRecvError::Empty) => return false,
                Err(oneshot::error::TryRecvError::Closed) => self.result = None,
            }
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| Instant::now() >= pending.deadline)
        {
            self.finish(app, gateway, StartDecision::Expire).await;
            return true;
        }
        if !self.can_discover(app) {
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
        if session.mode() == InteractionMode::Plan {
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
                app.push_line(Role::System, "WorkDriver approval is unavailable for this plan.");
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
            app.pending_approval_dialog = Some(ApprovalDialog::new(ApprovalDialogRequest {
                call,
                cwd: Some(app.project_root().to_owned()),
                justification: Some(justification.to_owned()),
                risk: None,
                origin: None,
                remember_rule: None,
                deadline,
                reason_input_enabled: false,
            }));
            if self.seen.len() == MAX_RECENT_SESSION_PROPOSALS {
                self.seen.pop_front();
            }
            self.seen.push_back(proposal.id.clone());
            self.pending = Some(Pending {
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
            let workspace = ctx.sandbox().workspace();
            let discovered = store
                .read_work_driver_declines(
                    &principal,
                    workspace.tenant(),
                    workspace.workspace(),
                )
                .map_err(|error| error.to_string())
                .and_then(|declines| {
                    let mut proposals = proposed_starts(&ctx).map_err(|error| error.to_string())?;
                    proposals.retain(|proposal| !declines.contains(&proposal.id));
                    Ok(proposals)
                });
            let proposals = discovered.unwrap_or_else(|error| {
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
        let Some(pending) = self.pending.as_ref() else { return false };
        let armed = approval_dialog_key_is_armed(key, pending.shown.elapsed());
        if let Some(dialog) = app.pending_approval_dialog.as_mut()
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
        let Some(pending) = self.pending.take() else { return };
        app.pending_approval_dialog = None;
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
        if !delivered
            || decision != StartDecision::Approve
            || !matches!(resolution, harw_core::ApprovalResolution::Approve)
        {
            return;
        }
        let session = gateway.session_mut();
        let ctx = pending.context;
        if !matches!(session.state(), SessionState::Idle)
            || session.id() != ctx.session_id()
            || !session.spawn_context().is_some_and(|spawn| &spawn.sandbox == ctx.sandbox())
        {
            return;
        }
        let Some(executor) = find_executor(session, &call.name) else { return };
        let Some(launcher) = self.launcher.clone() else { return };
        let frozen = if call.arguments.get("frozen_scope").is_some_and(|scope| !scope.is_null()) {
            let Some(runtime) = local_runtime(app) else { return };
            let review = runtime.op_context(
                ServiceSurface::ModelTool,
                ctx.session_id().clone(),
                ctx.turn_id().clone(),
                ctx.sandbox().clone(),
            );
            Some((review, call.arguments.clone()))
        } else {
            None
        };
        let scoped_launch = app.work_driver_activity_filter.is_some();
        let (send, receive) = oneshot::channel();
        self.result = Some(receive);
        tokio::spawn(async move {
            let prepare = Arc::clone(&launcher);
            let id = pending.proposal_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                if let Some((review, arguments)) = frozen
                    && !frozen_start_is_current(&review, &id, &arguments)
                {
                    return Err(
                        "The approved plan is unavailable or changed. Review it again.".into(),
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
            let result = if scoped_launch {
                require_prepared_launch(pending.proposal_id.clone(), admission).await
            } else {
                admission.await
            };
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
    use crate::test_support::TestResult;

    #[test]
    fn automatic_discovery_requires_a_detached_launcher() -> TestResult {
        let runtime = runtime_backed_app()?;
        let launcher: WorkDriverLauncher = Arc::new(|_: &WorkId, _| Ok(()));
        assert!(StartState::new(Some(launcher)).can_discover(&runtime.app));
        assert!(!StartState::new(None).can_discover(&runtime.app));
        Ok(())
    }
}

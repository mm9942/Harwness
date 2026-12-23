//! Local nonblocking projection for an explicitly granted ordinary session.
//! No transcript, title, child output or approval content crosses this API.
//! A pending approval is named by its id and closed kind only.

use std::time::Instant;

use harw_protocol::{
    ApprovalKind, HostedState, SessionFrame, TurnEvent,
    endpoint::{
        ApprovalClass, DiagnosticStage, Observed, PendingApproval, SessionInspect, SessionOwner,
        WorkCounts,
        context::{Compaction, Observation, Round},
    },
    session_wire::JobsListParams,
};
use harw_types::{AuthStrength, IngressSurface, PrincipalKind, SessionId, TrustZone, TurnId};

use super::SessionHost;
use crate::{membership::VerifiedUserMembership, record::CreatorExecutionBinding};

/// A process-local sample. The live position only detects change and may
/// not be exported to viewers or confused with a diagnostic event cursor.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointSessionSample {
    pub state: HostedState,
    pub attached: bool,
    pub live_position: u32,
    pub progress: Option<DiagnosticStage>,
    /// The latest provider milestones with their running number.
    pub milestones: Vec<(u64, DiagnosticStage)>,
    /// How many milestones there were so far. `None` without a trace.
    pub milestone_position: Option<u64>,
    /// Workers and jobs stay unknown here, see
    /// [`SessionHost::endpoint_session_work`].
    pub detail: SessionInspect,
    /// The active turn. Only the keyed alias of a capture may leave this process.
    pub turn: Option<TurnId>,
}

/// Read for this very answer.
fn known<T>(value: T) -> Observed<T> {
    Observed::Known { value, age_ms: 0 }
}

fn partial<T>(value: T) -> Observed<T> {
    Observed::Partial { value, age_ms: 0 }
}

fn approval_class(kind: &ApprovalKind) -> ApprovalClass {
    if kind.question_arguments().is_some() {
        return ApprovalClass::Question;
    }
    match kind {
        ApprovalKind::Exec { .. } => ApprovalClass::Command,
        ApprovalKind::Patch { .. } => ApprovalClass::Patch,
        ApprovalKind::DynamicTool { .. } => ApprovalClass::Tool,
    }
}

/// Count agents or jobs by state name. `false`: a name was not recognized, so
/// that entry is missing from the counts.
fn count_states<'a>(states: impl IntoIterator<Item = &'a str>) -> (WorkCounts, bool) {
    let mut counts = WorkCounts::default();
    let mut complete = true;
    for state in states {
        let count = match state {
            "running" => &mut counts.running,
            "waiting" | "queued" | "blocked" => &mut counts.waiting,
            "done" | "succeeded" => &mut counts.done,
            "failed" | "timed_out" | "cancelled" => &mut counts.failed,
            _ => {
                complete = false;
                continue;
            }
        };
        *count = count.saturating_add(1);
    }
    (counts, complete)
}

impl super::SlotState {
    fn endpoint_stage(&self, now: Instant) -> Observed<DiagnosticStage> {
        known(match &self.record.state {
            HostedState::Running => return self.ring.diagnostic_stage(now),
            HostedState::WaitingForApproval => DiagnosticStage::WaitingForApproval,
            HostedState::WaitingForChild => DiagnosticStage::WaitingForChild,
            // An input which waits behind a turn replaces the state of that turn.
            HostedState::Queued { .. } if self.parked => DiagnosticStage::WaitingForApproval,
            HostedState::Queued { .. }
                if self.ring.active_turn().is_some() && !self.ring.is_finished() =>
            {
                return self.ring.diagnostic_stage(now);
            }
            HostedState::Queued { .. } => DiagnosticStage::Queued,
            HostedState::Idle => DiagnosticStage::Idle,
            HostedState::Interrupted => DiagnosticStage::TurnAborted,
            HostedState::Failed => DiagnosticStage::TurnFailed,
            HostedState::Closed => DiagnosticStage::EndOfStream,
        })
    }

    /// The last turn failed and no other one has begun. Its frames are gone by then.
    fn failed_turn(&self) -> Option<DiagnosticStage> {
        let failed = self.last_terminal.as_ref().is_some_and(|last| {
            matches!(last.frame, SessionFrame::Turn(TurnEvent::TurnFailed { .. }))
        });
        (failed && self.record.state == HostedState::Idle && self.ring.active_turn().is_none())
            .then_some(DiagnosticStage::TurnFailed)
    }

    fn endpoint_approval(&self) -> Observed<Option<PendingApproval>> {
        match &self.driver_approval {
            Some(request) if self.parked => known(Some(PendingApproval {
                id: request.id.clone(),
                kind: approval_class(&request.kind),
            })),
            None if !self.parked && self.record.state != HostedState::WaitingForApproval => {
                // The slot does not track gateway requests of bound agents.
                if self.record.tool_agents.is_empty() {
                    known(None)
                } else {
                    partial(None)
                }
            }
            // The request is still being prepared or was not recorded.
            _ => Observed::Unknown,
        }
    }

    fn endpoint_detail(&self, attached: bool, now: Instant) -> SessionInspect {
        SessionInspect {
            session: self.record.session_id.clone(),
            owner: SessionOwner::Server,
            observed_at: u64::try_from(jiff::Timestamp::now().as_millisecond())
                .unwrap_or_default()
                .max(1),
            attached: known(attached),
            state: known(self.record.state.clone()),
            stage: self.endpoint_stage(now),
            approval: self.endpoint_approval(),
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: self.ring.provider_class(now),
            provider_stage: self.ring.provider_stage(now),
        }
    }
}

impl SessionHost {
    /// Sample only a live fresh human session of this exact creator device.
    /// Callers must also hold a separate diagnostic grant and revalidate the
    /// authenticated membership and route at delivery. This is observation
    /// only. It never loads an inactive session or creates an attachment.
    #[must_use]
    pub fn endpoint_session_sample(
        &self,
        viewer: &VerifiedUserMembership,
        id: &SessionId,
        trace: bool,
    ) -> Option<EndpointSessionSample> {
        self.sample_creator(viewer, id, |state| {
            let attached = state
                .attachments
                .iter()
                .any(|entry| !entry.queue.is_closed());
            let (milestone_position, milestones) = if trace {
                let (position, milestones) = state.ring.milestones();
                (Some(position), milestones)
            } else {
                (None, Vec::new())
            };
            EndpointSessionSample {
                state: state.record.state.clone(),
                attached,
                live_position: if trace { state.ring.next_index() } else { 0 },
                progress: if trace {
                    state
                        .ring
                        .diagnostic_progress()
                        .or_else(|| state.failed_turn())
                } else {
                    None
                },
                milestones,
                milestone_position,
                detail: state.endpoint_detail(attached, Instant::now()),
                turn: state.ring.active_turn().cloned(),
            }
        })
    }

    /// Count the child agents and the durable jobs of the same session, under
    /// the authority of [`Self::endpoint_session_sample`]. This reads the job
    /// store, so call it for a requested inspection only, never in a loop.
    #[must_use]
    pub fn endpoint_session_work(
        &self,
        viewer: &VerifiedUserMembership,
        id: &SessionId,
    ) -> Option<(Observed<WorkCounts>, Observed<WorkCounts>)> {
        self.sample_creator(viewer, id, |_| ())?;
        // No slot lock is held from here on.
        Some((self.endpoint_workers(id), self.endpoint_jobs(viewer, id)))
    }

    fn endpoint_workers(&self, id: &SessionId) -> Observed<WorkCounts> {
        let agents = self.inner.driver.live_agents();
        let mut states = agents
            .iter()
            .filter(|agent| agent.session_id == *id)
            .map(|agent| agent.state.as_str())
            .peekable();
        if states.peek().is_none() {
            // An empty list only means that the driver knows of none.
            return match self.inner.driver.session_limits(id) {
                Ok(Some(_)) => partial(WorkCounts::default()),
                _ => Observed::Unknown,
            };
        }
        let (counts, complete) = count_states(states);
        if complete {
            known(counts)
        } else {
            partial(counts)
        }
    }

    fn endpoint_jobs(
        &self,
        viewer: &VerifiedUserMembership,
        id: &SessionId,
    ) -> Observed<WorkCounts> {
        let tenant = Some(&viewer.tenant);
        let Some(overview) = self
            .inner
            .overview
            .get()
            .filter(|_| self.inner.share_for(tenant).is_some())
        else {
            return Observed::Unknown;
        };
        let Ok(list) = overview.jobs_list(tenant, &JobsListParams::default()) else {
            return Observed::Unknown;
        };
        let (counts, _) = count_states(
            list.jobs
                .iter()
                .filter(|job| job.session_id.as_deref() == Some(id.as_str()))
                .map(|job| job.state.as_str()),
        );
        // The overview is bounded and omits personal and ambiguous launches.
        partial(counts)
    }

    /// Requires an independent, current context-only server grant for this
    /// exact device and live session. Never loads a transcript or attaches.
    #[must_use]
    pub fn endpoint_session_context(
        &self,
        viewer: &VerifiedUserMembership,
        id: &SessionId,
    ) -> Option<Observation> {
        self.sample_creator(viewer, id, |state| {
            let mut observed = Observation::default();
            if state.ring.is_finished() {
                return observed;
            }
            for frame in state.ring.snapshot_context() {
                match frame {
                    SessionFrame::Turn(TurnEvent::ContextUpdated {
                        used_tokens,
                        window_tokens,
                        history_items_dropped,
                        estimated_next_tokens,
                        threshold_tokens,
                        reserve_tokens,
                        diagnostics,
                        ..
                    }) => {
                        observed.round = Some(Round {
                            used_tokens,
                            window_tokens,
                            history_items_dropped,
                            estimated_next_tokens,
                            threshold_tokens,
                            reserve_tokens,
                            diagnostics,
                        });
                    }
                    SessionFrame::Turn(TurnEvent::CompactionApplied {
                        items_before,
                        items_after,
                        tokens_before,
                        tokens_after,
                        summarized,
                        elided_results,
                        ..
                    }) => {
                        observed.compaction = Some(Compaction {
                            items_before,
                            items_after,
                            tokens_before,
                            tokens_after,
                            summarized,
                            elided_results,
                        });
                    }
                    _ => {}
                }
            }
            observed
        })
    }

    fn sample_creator<T>(
        &self,
        viewer: &VerifiedUserMembership,
        id: &SessionId,
        read: impl FnOnce(&super::SlotState) -> T,
    ) -> Option<T> {
        if self.is_draining() || !self.inner.is_ordinary_session(id) {
            return None;
        }
        let slot = self.inner.slots.try_lock().ok()?.get(id)?.clone();
        let state = slot.state.try_lock().ok()?;
        let record = &state.record;
        let binding = CreatorExecutionBinding {
            kind: PrincipalKind::Human,
            surface: IngressSurface::Gateway,
            device: Some(viewer.device.clone()),
            authenticated_node: Some(viewer.node.clone()),
            authenticated_key_fingerprint: Some(viewer.key_fingerprint),
            zone: TrustZone::Remote,
            strength: AuthStrength::MutualTls,
        };
        if state.ephemeral
            || record.session_id != *id
            || !record.fresh_human_origin
            || record.owner_agent.is_some()
            || record.state.is_terminal()
            || record.owner_principal != format!("device:{}", viewer.device.as_str())
            || record.tenant.as_ref() != Some(&viewer.tenant)
            || record.creator_execution.as_ref()?.binding.as_ref() != Some(&binding)
            || record.host_epoch != self.epoch()
        {
            return None;
        }
        Some(read(&state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_are_counted_by_group_and_an_unknown_name_is_reported() {
        let (counts, complete) = count_states([
            "running",
            "queued",
            "waiting",
            "blocked",
            "done",
            "succeeded",
            "failed",
            "timed_out",
            "cancelled",
        ]);
        assert!(complete);
        assert_eq!(
            counts,
            WorkCounts {
                running: 1,
                waiting: 3,
                done: 2,
                failed: 3,
            }
        );
        let (counts, complete) = count_states(["running", "hibernating"]);
        assert!(!complete);
        assert_eq!(
            counts,
            WorkCounts {
                running: 1,
                ..WorkCounts::default()
            }
        );
        let many = usize::from(u16::MAX) + 1;
        let (counts, _) = count_states(std::iter::repeat_n("running", many));
        assert_eq!(counts.running, u16::MAX);
    }

    fn queued() -> super::super::SlotState {
        let created_at = jiff::Timestamp::UNIX_EPOCH;
        let record = crate::record::HostedSessionRecord {
            session_id: SessionId::from_str("session"),
            tenant: None,
            owner_principal: "device:phone".into(),
            fresh_human_origin: true,
            creator_execution: None,
            manual_cloud_work_receipt: None,
            exact_rewrites: Vec::new(),
            workspace: None,
            title: None,
            created_at,
            updated_at: created_at,
            state: HostedState::Queued { depth: 1 },
            host_epoch: 0,
            generation: 1,
            owner_agent: None,
            tool_agents: Vec::new(),
            agent: None,
        };
        let limits = crate::arbiter::ArbiterLimits::default();
        super::super::SlotState::new(record, limits, 0, false)
    }

    #[test]
    fn a_waiting_input_does_not_hide_the_stage_of_the_turn_before_it() {
        let mut state = queued();
        let stage =
            |state: &super::super::SlotState| state.endpoint_stage(Instant::now()).value().copied();
        assert_eq!(stage(&state), Some(DiagnosticStage::Queued));
        let turn_id = harw_types::TurnId::new();
        state.ring.begin_turn(turn_id.clone());
        assert_eq!(stage(&state), Some(DiagnosticStage::TurnStarted));
        state.parked = true;
        assert_eq!(stage(&state), Some(DiagnosticStage::WaitingForApproval));
        state.parked = false;
        state
            .ring
            .push(SessionFrame::Turn(TurnEvent::TurnAborted { turn_id }));
        assert_eq!(stage(&state), Some(DiagnosticStage::Queued));
    }

    #[test]
    fn a_model_request_is_noted_only_during_a_turn() -> Result<(), crate::HostError> {
        use crate::driver::EventSink as _;
        let slot = std::sync::Arc::new(super::super::Slot {
            id: SessionId::from_str("session"),
            state: std::sync::Mutex::new(queued()),
        });
        let sink = super::super::SlotSink {
            host: std::sync::Weak::new(),
            slot: std::sync::Arc::clone(&slot),
            rewrite_receipt: None,
        };
        sink.provider_requested(None);
        assert_eq!(slot.lock()?.ring.milestones().0, 0);
        slot.lock()?.ring.begin_turn(harw_types::TurnId::new());
        let next = slot.lock()?.ring.next_index();
        sink.provider_requested(None);
        let state = slot.lock()?;
        assert_eq!(
            state.ring.provider_stage(Instant::now()).value().copied(),
            Some(DiagnosticStage::ProviderRequestStarted)
        );
        assert_eq!(state.ring.next_index(), next);
        Ok(())
    }

    #[test]
    fn an_approval_is_reduced_to_its_closed_kind() {
        let turn_id = harw_types::TurnId::new();
        let tool = |name: &str| ApprovalKind::DynamicTool {
            turn_id: turn_id.clone(),
            tool_name: name.into(),
            arguments: serde_json::json!({}),
        };
        assert_eq!(approval_class(&tool("ask_user")), ApprovalClass::Question);
        assert_eq!(approval_class(&tool("other")), ApprovalClass::Tool);
        assert_eq!(
            approval_class(&ApprovalKind::Exec {
                turn_id: turn_id.clone(),
                command: vec!["private".into()],
                cwd: "/".into(),
                reasoning: None,
            }),
            ApprovalClass::Command
        );
        assert_eq!(
            approval_class(&ApprovalKind::Patch {
                turn_id: turn_id.clone(),
                changes: std::collections::HashMap::new(),
            }),
            ApprovalClass::Patch
        );
    }
}

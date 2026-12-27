//! Borrowed metadata adapter for the existing harw types. No replay reader.
use super::*;
use harw_job_runtime::{JobKind, JobOutcome, JobScope, JobState, StoredJob, WorkId};
use harw_protocol::{TurnEvent, items::ToolPlacement};
use harw_session_store::JobLifecycleEvent;
use harw_tools::{Effect, ToolSpec};
use harw_authority::{Permission, PermissionSet};
use harw_registry_defaults::{authority::tool_permission, profile::RegistryProfile};
use harw_types::{ToolCallId, TurnId};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Origin {
    OwnedBenchmark, OwnedDecision, Memory, Book, Translation, Voice, Secret, Unknown,
}

// Authenticated, unique, confirmed owner turn. Owner checks source rights,
// active device/session generation, submitter to account mapping, exact visit,
// and source classification before constructing it. No client constructors.
pub(super) struct TurnPin<'a> {
    pub scope: Partition,
    pub subject: Subject,
    pub visit: Ref,
    pub work: &'a WorkId,
    pub job_scope: &'a JobScope,
    pub turn: &'a TurnId,
    pub call: &'a ToolCallId,
    pub origin: Origin,
    pub source: Provenance,
    pub task: Goal,
}

// Independent approval and execution receipt, resolved from the owner registry.
// An executor or model declaration alone cannot mint this receipt.
pub(super) struct Dispatch<'a> {
    pub work: &'a WorkId,
    pub turn: &'a TurnId,
    pub call: &'a ToolCallId,
    pub epoch: u64,
    pub decision: Digest,
    pub registry: Digest,
    pub spec: &'a ToolSpec,
    pub effect: Effect,
    pub profile: RegistryProfile,
    pub granted: &'a PermissionSet,
    pub placement: &'a ToolPlacement,
    // Number of positions actually displayed in the verified projection.
    pub shown: Option<u8>,
}

pub(super) struct Evidence<'a> {
    pub pin: TurnPin<'a>,
    pub dispatch: Dispatch<'a>,
    pub notice: &'a JobLifecycleEvent,
    // Must come from a fresh owner-scoped JobStore::get after completion.
    pub stored: &'a StoredJob,
    pub request: &'a TurnEvent,
    pub result: &'a TurnEvent,
    pub terminal: &'a TurnEvent,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Projection {
    pub source: Provenance, pub label: Label,
}

impl Evidence<'_> {
    pub(super) fn project(&self, scope: Partition, auth: &Access, choice: Choice) -> Result<Projection> {
        let p = &self.pin;
        let d = &self.dispatch;
        let n = self.notice;
        let j = self.stored;
        let s = p.source;
        s.check()?;
        require(p.scope == scope && p.subject == auth.user.subject && p.visit == auth.visit
            && matches!(p.origin, Origin::OwnedBenchmark | Origin::OwnedDecision)
            && p.source.consent_generation == auth.user.generation
            && p.source.policy_revision == auth.rule.revision
            && p.source.consent_revision == auth.user.revision
            && p.work == &n.work_id && p.work == &j.job.id && p.work == d.work
            && p.job_scope == &j.scope && n.revision == s.job_revision && j.revision == n.revision
            && j.lease_epoch == s.lease_epoch && d.epoch == j.lease_epoch
            && matches!(&j.job.kind, JobKind::Custom(kind) if kind == "plan-node")
            && j.job.state == JobState::Completed
            && n.state == JobState::Completed && j.lease.is_none() && j.cancellation.is_none()
            && matches!(j.completion.as_ref().map(|c| &c.outcome), Some(JobOutcome::Succeeded { .. }))
            && d.turn == p.turn && d.call == p.call && d.registry == s.registry
            && d.decision == s.decision && d.effect == Effect::Observe
            && matches!(d.profile, RegistryProfile::ReadOnlyExplore)
            && tool_permission(d.spec.name()) == Some(Permission::ReadWorkspace)
            && d.profile.tool_names_for(d.granted).contains(&d.spec.name()))?;
        // Ignore all arguments, result values, node labels, and timing data.
        let TurnEvent::ToolCallRequested { turn_id, call_id, tool_name, .. } = self.request
            else { return Err(Stop::Denied) };
        require(turn_id == p.turn && call_id == p.call && tool_name.as_str() == d.spec.name())?;
        let TurnEvent::ToolCallCompleted { turn_id, call_id, result, placement: Some(place), .. } =
            self.result else { return Err(Stop::Denied) };
        require(turn_id == p.turn && call_id == p.call && result.is_success()
            && place == d.placement && matches!(place, ToolPlacement::Sandbox | ToolPlacement::Host)
            && matches!(self.terminal, TurnEvent::TurnCompleted { turn_id, .. } if turn_id == p.turn))?;
        let observed = match d.spec.name() {
            "fs.search" => Route::Search,
            "git.status" => Route::Status,
            _ => return Err(Stop::Denied),
        };
        let label = match scope.family {
            Family::Route => {
                let preferred = match choice {
                    Choice::Search {} => Route::Search,
                    Choice::Status {} => Route::Status,
                    Choice::Abstain {} => Route::Abstain,
                    _ => return Err(Stop::Invalid),
                };
                require(preferred != observed)?;
                Label::RouteCorrection { task: p.task, observed, preferred }
            }
            Family::Retrieval => {
                let shown = d.shown.ok_or(Stop::Denied)?;
                require(observed == Route::Search && p.task == Goal::FindEvidence
                    && (1..=16).contains(&shown))?;
                let chosen = match choice {
                    Choice::Rank { position } if (1..=shown).contains(&position) => Some(position),
                    Choice::NoneRelevant {} => None,
                    _ => return Err(Stop::Invalid),
                };
                Label::RetrievalJudgment { shown, chosen }
            }
        };
        Ok(Projection { source: s, label })
    }
}

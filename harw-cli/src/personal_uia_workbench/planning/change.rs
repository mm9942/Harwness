//! Only seven mutations can be represented. Both inspection and Apply use
//! the same row policy. A review names one exact change within one grant.
//! The durable store revision consumes it even across a lost response.
//! The local owner can also add one draft task from a note. With its own right
//! a confirmed proposal of the conversation can also create one plan, which is
//! only proposed there.
//! With another right a device can have one draft goal in a store of its own,
//! and make it the current goal. The current goal is published in one step, and
//! a closing step then marks the draft. If that step is lost, the history of the
//! current goal still names the draft and says that it was used.

use std::{cell::Cell, path::Path, thread, time::Duration};

use super::super::RejectedChange;
use super::super::links::Sight;
use harw_knowledge::workbench::assistant::{NoteRef, link::Target};
use harw_memory::facts::redact;
use harw_plan::{
    Goal, GoalAction, GoalId, GoalPatch, GoalStatus, GoalStore as _, NodePatch, PlanAction,
    PlanApproval, PlanError, PlanId, PlanNode, PlanNodeKind, PlanNodeStatus, PlanResult,
    PlanStore as _, RevisionId, TaskId,
};
use harw_plan_bridge::offset_from_timestamp;
use harw_protocol::uia::{
    ASSISTANT_PLANNING_REVIEW_SECS, AssistantGoalDraftState as State, AssistantGoalRow,
    AssistantInstanceKey, AssistantPlanningAction as Action, AssistantPlanningChange as Change,
    AssistantPlanningRequest as Request, AssistantPlanningResult as Reply,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, DeviceId, TenantId};
use jiff::{SignedDuration, Timestamp};
use subtle::ConstantTimeEq;

use super::{
    Grant, Owner, denied, digest,
    selection::{Found, Own, Records, Seat, Stores, task_text},
    unavailable,
};

enum Mutation {
    Goal(GoalAction),
    Task(PlanId, RevisionId, PlanAction),
    /// A new draft for the store with this name.
    NewGoal(String, Goal),
    /// A change of the own draft.
    Draft(Box<Seat>, GoalAction),
    /// The own draft, and the goal that it replaces as shown.
    Activate(Box<Seat>, Option<Box<AssistantGoalRow>>),
}

/// The directory of the one draft goal of a device. It does not depend on the
/// grant, so the device finds its draft after a new release. The dot keeps a
/// worker from ever taking the directory for the store of a goal ID.
pub(super) fn draft_name(
    instance: &AssistantInstanceKey,
    device: &DeviceId,
) -> Result<String, HostError> {
    let name = digest(&("harw.personal-uia.goal-draft/v1", instance, device))?.to_string();
    Ok(format!(
        "device-draft.{}",
        name.get(..32).ok_or_else(unavailable)?
    ))
}

/// A new random goal ID. It says nothing about the device.
fn goal_id() -> Option<GoalId> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).ok()?;
    let name = ContentDigest::of(&bytes).to_string();
    Some(GoalId::new(format!("device-goal-{}", name.get(..16)?)))
}

/// The task of one exact note revision.
pub(in crate::personal_uia_workbench) struct Added {
    pub(in crate::personal_uia_workbench) target: Target,
    /// Plan revision with this task. Before the commit it is the next one.
    pub(in crate::personal_uia_workbench) revision: u64,
    pub(in crate::personal_uia_workbench) pin: ContentDigest,
    /// The task was there before this call, which then changed nothing.
    pub(in crate::personal_uia_workbench) existing: bool,
    /// Names the grant, the reviewed plan and the exact new task.
    pub(in crate::personal_uia_workbench) review: ContentDigest,
}

/// How often a closing step after a change is tried while another writer
/// holds the lock, and the time between two of them.
const STEP_ATTEMPTS: usize = 4;
const STEP_PAUSE: Duration = Duration::from_millis(25);

/// One reviewed plan that does not exist yet.
struct NewPlan {
    stores: Stores,
    id: PlanId,
    /// The active plan, which stays the active one.
    former: PlanId,
    seen: ContentDigest,
}

/// The project side of one local owner call.
struct Place<'a> {
    home: &'a Path,
    profile: &'a str,
    tenant: &'a TenantId,
    scope: ContentDigest,
    live: &'a dyn Fn() -> bool,
}

fn renew() -> HostError {
    denied(
        "Die Planung hat sich seit der Freigabe geändert. Planning-Freigabe erneuern und den Befehl wiederholen.",
    )
}

/// Whether a closing step after a change took effect. Only a lock that another
/// writer holds is tried again, because then nothing was written.
fn settled<T>(step: impl Fn() -> PlanResult<T>) -> bool {
    for attempt in 1..=STEP_ATTEMPTS {
        match step() {
            Ok(_) => return true,
            Err(PlanError::StoreContended) if attempt < STEP_ATTEMPTS => thread::sleep(STEP_PAUSE),
            Err(_) => return false,
        }
    }
    false
}

/// A plain draft. It names no scope, dependency, worker or criterion.
fn draft(id: TaskId, objective: &str) -> PlanNode {
    let now = offset_from_timestamp(Timestamp::now());
    PlanNode {
        id,
        objective: objective.to_owned(),
        dependencies: Vec::new(),
        input_contracts: Vec::new(),
        output_contracts: Vec::new(),
        read_scope: Vec::new(),
        write_scope: Vec::new(),
        forbidden_scope: Vec::new(),
        acceptance_criteria: Vec::new(),
        invalidation_conditions: Vec::new(),
        status: PlanNodeStatus::Draft,
        evidence: Vec::new(),
        kind: PlanNodeKind::default(),
        wave: None,
        assignment: None,
        parent: None,
        created_at: now,
        updated_at: now,
    }
}

impl Grant {
    /// Preview or add one draft task to the released plan. The note revision
    /// names the task, so a repeated call finds it and adds no second one.
    pub(in crate::personal_uia_workbench) fn add_task(
        &self,
        owner: &Owner<'_>,
        note: &NoteRef,
        objective: &str,
        confirm: bool,
    ) -> Result<Added, HostError> {
        if self.config_revision != owner.record.config_revision || self.epoch != owner.epoch {
            return Err(renew());
        }
        let live = || owner.require_live(owner.grant.expires_at).is_ok();
        let place = Place {
            home: owner.home,
            profile: owner.target.profile_name(),
            tenant: &owner.record.instance.scope.tenant,
            scope: owner.scope,
            live: &live,
        };
        self.place_task(&place, note, objective, confirm)
    }

    /// Whether this release still belongs to the configuration, the running
    /// coordinator and the device that ask now.
    fn seen_by(&self, sight: &Sight<'_>) -> bool {
        self.config_revision == sight.record.config_revision
            && self.epoch == sight.epoch
            && &self.binding == sight.binding
    }

    /// The entry behind a handle of the released view, as a link target.
    pub(in crate::personal_uia_workbench) fn named(
        &self,
        sight: &Sight<'_>,
        scope: ContentDigest,
        goal: bool,
        handle: &str,
    ) -> Result<Target, HostError> {
        if !self.seen_by(sight) {
            return Err(HostError::Revoked);
        }
        let project = self.selection.project(scope)?;
        let stores = self.selection.stores(sight.home, sight.profile)?;
        self.selection
            .observe(&stores, &sight.record.instance.scope.tenant, |records| {
                if goal {
                    let goal = records.goal?;
                    return (self.alias("goal", goal.id.as_str()) == handle).then(|| {
                        Target::Goal {
                            project,
                            id: goal.id.as_str().to_owned(),
                        }
                    });
                }
                let (plan, _) = records.plan?;
                let task = plan
                    .nodes
                    .iter()
                    .find(|task| self.alias("task", task.id.as_str()) == handle)?;
                Some(Target::Task {
                    project,
                    plan: plan.id.as_str().to_owned(),
                    id: task.id.as_str().to_owned(),
                })
            })?
            .ok_or(HostError::Revoked)
    }

    /// As `add_task`, for the released device itself. `live` is asked before
    /// each write.
    pub(in crate::personal_uia_workbench) fn add_task_for(
        &self,
        sight: &Sight<'_>,
        scope: ContentDigest,
        note: &NoteRef,
        objective: &str,
        confirm: bool,
        live: &dyn Fn() -> bool,
    ) -> Result<Added, HostError> {
        if !self.seen_by(sight) {
            return Err(renew());
        }
        let place = Place {
            home: sight.home,
            profile: sight.profile,
            tenant: &sight.record.instance.scope.tenant,
            scope,
            live,
        };
        self.place_task(&place, note, objective, confirm)
    }

    fn place_task(
        &self,
        place: &Place<'_>,
        note: &NoteRef,
        objective: &str,
        confirm: bool,
    ) -> Result<Added, HostError> {
        if !self.writable {
            return Err(denied(
                "Neue Aufgaben benötigen eine Planning-Freigabe mit --plan und --access edit.",
            ));
        }
        if !Change::valid_text(objective) || redact(objective) != objective {
            return Err(denied(
                "Dieser Text ist als Aufgabe nicht geeignet. Eine kurze Aufgabe mit --objective angeben.",
            ));
        }
        let project = self.selection.project(place.scope)?;
        let name = digest(&("harw.personal-uia.note-task/v1", place.scope, note))?.to_string();
        let id = TaskId::new(format!("note-{}", name.get(..16).ok_or_else(unavailable)?));
        let target = |plan: &PlanId| Target::Task {
            project,
            plan: plan.as_str().to_owned(),
            id: id.as_str().to_owned(),
        };
        let stores = self
            .selection
            .stores(place.home, place.profile)
            .map_err(|_| renew())?;
        let found = self
            .selection
            .observe(&stores, place.tenant, |records| {
                let (plan, _) = records.plan?;
                let task = plan.nodes.iter().find(|task| task.id == id)?;
                Some(task_text(task).map(|pin| Added {
                    target: target(&plan.id),
                    revision: plan.revision.value(),
                    pin,
                    existing: true,
                    review: pin,
                }))
            })
            .map_err(|_| renew())?;
        if let Some(found) = found {
            return found;
        }
        let (plan, revision, approval) = self
            .selection
            .inspect(&stores, place.tenant, |records| {
                let (plan, meta) = records.plan?;
                Some((plan.id.clone(), plan.revision, meta.approval))
            })
            .map_err(|_| renew())?
            .ok_or_else(|| denied("Die Planning-Freigabe umfasst keinen Plan."))?;
        if approval != PlanApproval::Proposed {
            return Err(denied(
                "Nur ein vorgeschlagener, noch nicht bestätigter Plan nimmt neue Aufgaben auf.",
            ));
        }
        let node = draft(id.clone(), objective);
        let added = Added {
            target: target(&plan),
            revision: revision.value().checked_add(1).ok_or_else(unavailable)?,
            pin: task_text(&node)?,
            existing: false,
            review: digest(&(
                "harw.personal-uia.note-task.review/v1",
                &self.binding,
                self.revision,
                &self.selection,
                plan.as_str(),
                revision.value(),
                id.as_str(),
                objective,
            ))?,
        };
        if !confirm {
            return Ok(added);
        }
        let attached = || {
            self.selection.context_current(place.home, place.profile)
                && self.selection.catalog_current(&stores)
                && (place.live)()
        };
        let action = Mutation::Task(plan, revision, PlanAction::AddNode { node });
        match self.publish(&stores, place.tenant, action, revision.value(), &attached)? {
            Reply::Applied { revision } => Ok(Added { revision, ..added }),
            Reply::Protected => Err(denied("Der Plan nimmt diese Aufgabe nicht an.")),
            _ => Err(renew()),
        }
    }

    /// Reviews one new plan, and creates it with the reviewed digest. None
    /// means that nothing was written. Any error of a confirmed call means
    /// that something may have been, so nobody may repeat it.
    ///
    /// The store writes the plan as a proposal in one step, and the active
    /// plan stays the active one.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::personal_uia_workbench) fn create_plan(
        &self,
        home: &Path,
        profile: &str,
        tenant: &TenantId,
        id: &str,
        objective: &str,
        confirmed: Option<ContentDigest>,
        live: &dyn Fn() -> bool,
    ) -> Result<Option<(ContentDigest, u64)>, HostError> {
        let reviewed = self.review_plan(home, profile, tenant, id, objective);
        let Some(expected) = confirmed else {
            return Ok(reviewed?.map(|new| (new.seen, 0)));
        };
        let Ok(Some(new)) = reviewed else {
            return Ok(None);
        };
        let Some(plans) = &new.stores.plans else {
            return Ok(None);
        };
        if new.seen != expected || !self.selection.context_current(home, profile) || !live() {
            return Ok(None);
        }
        let actor = self.actor();
        // This event names the plan that was active. Events of earlier versions,
        // whose creation could stop between its steps, have the same form.
        let creator = format!("{actor};former-plan={}", new.former.as_str());
        let created = plans.create_proposed_for_tenant(
            new.id.clone(),
            objective.to_owned(),
            Some(tenant.clone()),
            &creator,
        );
        let event = match created {
            Ok(event) => event,
            // The store refuses these before it writes.
            Err(
                PlanError::PlanExists { .. }
                | PlanError::StoreContended
                | PlanError::Config(_)
                | PlanError::InvalidId { .. },
            ) => return Ok(None),
            Err(_) => return Err(unavailable()),
        };
        Ok(Some((new.seen, event.revision.value())))
    }

    /// Reads only. None if a plan with this ID is already there.
    fn review_plan(
        &self,
        home: &Path,
        profile: &str,
        tenant: &TenantId,
        id: &str,
        objective: &str,
    ) -> Result<Option<NewPlan>, HostError> {
        if !self.writable
            || !self.new_plans
            || !Change::valid_text(objective)
            || redact(objective) != objective
        {
            return Err(denied("Dieser Plan kann hier nicht angelegt werden."));
        }
        let id = PlanId::parse(id).map_err(|_| unavailable())?;
        let stores = self.selection.stores(home, profile).map_err(|_| renew())?;
        // An earlier new plan already changed the catalogue, and that alone
        // must not prevent the next one.
        let former = self
            .selection
            .observe(&stores, tenant, |records| {
                records.plan.map(|(plan, _)| plan.id.clone())
            })
            .map_err(|_| renew())?
            .ok_or_else(renew)?;
        let known = stores
            .plans
            .as_ref()
            .ok_or_else(renew)?
            .list_plans()
            .map_err(|_| renew())?;
        if known.iter().any(|plan| plan.id == id) {
            return Ok(None);
        }
        let seen = digest(&(
            "harw.personal-uia.new-plan.review/v1",
            &self.binding,
            self.revision,
            &self.selection,
            former.as_str(),
            id.as_str(),
            objective,
        ))?;
        Ok(Some(NewPlan {
            stores,
            id,
            former,
            seen,
        }))
    }

    /// Names the device in the history of a store without its real ID.
    fn actor(&self) -> String {
        format!(
            "owner-device:{}",
            self.alias("owner", &self.binding.digest.to_string())
        )
    }

    /// The one action of a change that names this goal. The current goal and
    /// an own draft follow the same rules.
    fn goal_action(
        &self,
        goal: &Goal,
        expected: u64,
        change: &Change,
    ) -> Result<GoalAction, RejectedChange> {
        if goal.revision != expected {
            return Err(RejectedChange::Conflict);
        }
        let row = self.goal_row(goal);
        match change {
            Change::EditGoal { statement, .. }
                if row.can_edit
                    && statement != &goal.statement
                    && redact(statement) == *statement =>
            {
                Ok(GoalAction::Refine {
                    patch: GoalPatch {
                        statement: Some(statement.clone()),
                        ..GoalPatch::default()
                    },
                })
            }
            Change::EditGoalDetails { .. } => self
                .goal_patch(goal, change)
                .map(|patch| GoalAction::Refine { patch })
                .ok_or(RejectedChange::Protected),
            Change::BlockGoal { .. } if row.can_block => Ok(GoalAction::SetStatus {
                status: GoalStatus::Blocked,
                reason: Some("Owner review".to_owned()),
            }),
            _ => Err(RejectedChange::Protected),
        }
    }

    /// `name` is the store of the own draft.
    fn prepare(
        &self,
        stores: &Stores,
        tenant: &TenantId,
        name: &str,
        records: Records<'_>,
        change: &Change,
    ) -> Result<Mutation, RejectedChange> {
        if !self.writable {
            return Err(RejectedChange::Protected);
        }
        match change {
            Change::EditGoal { id, expected, .. }
            | Change::EditGoalDetails { id, expected, .. }
            | Change::BlockGoal { id, expected } => {
                let named = |goal: &Goal| self.alias("goal", goal.id.as_str()) == *id;
                if let Some(goal) = records.goal
                    && named(goal)
                {
                    return self
                        .goal_action(goal, *expected, change)
                        .map(Mutation::Goal);
                }
                if self.new_goals
                    && !matches!(change, Change::BlockGoal { .. })
                    && let Ok(Own::Open(seat)) = stores.own(name, tenant, records.goal)
                    && named(&seat.goal)
                {
                    let action = self.goal_action(&seat.goal, *expected, change)?;
                    return Ok(Mutation::Draft(seat, action));
                }
                Err(RejectedChange::Conflict)
            }
            Change::CreateGoal { expected, .. } => {
                if !self.new_goals {
                    return Err(RejectedChange::Protected);
                }
                match stores.own(name, tenant, records.goal) {
                    Ok(Own::Free { revision, .. }) if revision == *expected => {
                        let id = goal_id().ok_or(RejectedChange::Conflict)?;
                        self.new_goal(id, tenant, change)
                            .map(|goal| Mutation::NewGoal(name.to_owned(), goal))
                            .ok_or(RejectedChange::Protected)
                    }
                    Ok(Own::Unclear) => Err(RejectedChange::Protected),
                    Ok(Own::Free { .. } | Own::Open(_)) | Err(_) => Err(RejectedChange::Conflict),
                }
            }
            Change::ActivateGoal {
                id,
                revision,
                replaces,
                expected,
            } => {
                if !self.new_goals {
                    return Err(RejectedChange::Protected);
                }
                let seat = match stores.own(name, tenant, records.goal) {
                    Ok(Own::Open(seat)) => seat,
                    Ok(Own::Unclear) => return Err(RejectedChange::Protected),
                    Ok(Own::Free { .. }) | Err(_) => return Err(RejectedChange::Conflict),
                };
                let draft = self.goal_row(&seat.goal);
                if draft.id != *id || draft.revision != *revision {
                    return Err(RejectedChange::Conflict);
                }
                if !draft.can_edit {
                    return Err(RejectedChange::Protected);
                }
                let former = match records.goal {
                    Some(goal) => {
                        let row = self.full_row(goal);
                        if replaces.as_ref() != Some(&row.id) || *expected != row.revision {
                            return Err(RejectedChange::Conflict);
                        }
                        Some(Box::new(row))
                    }
                    None if replaces.is_some() || *expected != 0 => {
                        return Err(RejectedChange::Conflict);
                    }
                    None => match stores.seat(crate::DEFAULT_GOAL_SPACE) {
                        Ok(Found::Empty) => None,
                        // The owner has to release this goal first.
                        Ok(Found::Held(_) | Found::Unclear) => {
                            return Err(RejectedChange::Protected);
                        }
                        Err(_) => return Err(RejectedChange::Conflict),
                    },
                };
                Ok(Mutation::Activate(seat, former))
            }
            Change::EditTask { id, expected, .. } | Change::BlockTask { id, expected } => {
                let (plan, meta) = records.plan.ok_or(RejectedChange::Conflict)?;
                if plan.revision.value() != *expected {
                    return Err(RejectedChange::Conflict);
                }
                let mut matching = plan
                    .nodes
                    .iter()
                    .filter(|row| self.alias("task", row.id.as_str()) == *id);
                let node = matching.next().ok_or(RejectedChange::Conflict)?;
                if matching.next().is_some() {
                    return Err(RejectedChange::Conflict);
                }
                let row = self.task_row(plan, meta, node);
                let action = match change {
                    Change::EditTask { objective, .. }
                        if row.can_edit
                            && objective != &node.objective
                            && redact(objective) == *objective =>
                    {
                        PlanAction::UpdateNode {
                            id: node.id.clone(),
                            patch: NodePatch {
                                objective: Some(objective.clone()),
                                ..NodePatch::default()
                            },
                        }
                    }
                    Change::BlockTask { .. } if row.can_block => PlanAction::SetStatus {
                        id: node.id.clone(),
                        status: PlanNodeStatus::Blocked,
                        reason: Some("Owner review".to_owned()),
                    },
                    _ => return Err(RejectedChange::Protected),
                };
                Ok(Mutation::Task(plan.id.clone(), plan.revision, action))
            }
        }
    }

    fn review(
        &self,
        request: &Request,
        change: &Change,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let approved = serde_json::to_vec(&(
            "harw.personal-uia.planning.review/v1",
            &self.binding,
            &self.selection,
            self.revision,
            &request.instance,
            &request.definition,
            request.config_revision,
            request.grant_revision,
            change,
            until,
        ))
        .map_err(|_| unavailable())?;
        Ok(blake3::keyed_hash(&self.key, &approved)
            .to_hex()
            .to_string())
    }

    /// The answer to `inspect_draft`.
    fn inspect_draft(&self, stores: &Stores, tenant: &TenantId, name: &str) -> Reply {
        let bare = |state| Reply::Draft {
            state,
            draft: None,
            current: None,
            create_expected: None,
            can_activate: false,
        };
        if !(self.writable && self.new_goals) {
            return bare(State::NotReleased);
        }
        let shown = self.selection.inspect(stores, tenant, |records| {
            let current = records.goal.map(|goal| Box::new(self.full_row(goal)));
            match stores.own(name, tenant, records.goal) {
                Ok(Own::Free {
                    revision,
                    activated,
                }) => Reply::Draft {
                    state: if activated {
                        State::Activated
                    } else {
                        State::Empty
                    },
                    draft: None,
                    current: current.filter(|_| !activated),
                    create_expected: Some(revision),
                    can_activate: false,
                },
                Ok(Own::Open(seat)) => {
                    let draft = self.full_row(&seat.goal);
                    // Whether another goal is in the way may be known here,
                    // but not which one.
                    let none = || {
                        let other = stores.seat(crate::DEFAULT_GOAL_SPACE);
                        matches!(other, Ok(Found::Empty))
                    };
                    let can_activate = draft.can_edit && (current.is_some() || none());
                    Reply::Draft {
                        state: State::Open,
                        draft: Some(Box::new(draft)),
                        current,
                        create_expected: None,
                        can_activate,
                    }
                }
                Ok(Own::Unclear) => bare(State::Unclear),
                Err(_) => Reply::Conflict,
            }
        });
        // An activation changes the released goal and with it ends the
        // release. The device may still learn that its own step was done.
        shown.unwrap_or_else(|_| {
            let activated = self.selection.observe(stores, tenant, |records| {
                matches!(
                    stores.own(name, tenant, records.goal),
                    Ok(Own::Free {
                        activated: true,
                        ..
                    })
                )
            });
            if activated.unwrap_or(false) {
                bare(State::Activated)
            } else {
                Reply::Conflict
            }
        })
    }

    pub(in crate::personal_uia_workbench) fn visit(
        &self,
        home: &Path,
        profile: &str,
        request: &Request,
        checked_at: Timestamp,
        expires_at: Timestamp,
        current: &dyn Fn() -> bool,
    ) -> Result<Reply, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if self.epoch != request.instance.coordinator.epoch
            || self.config_revision != request.config_revision
            || self.binding.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.revision)
            || checked_at >= expires_at
            || !current()
        {
            return Err(HostError::Revoked);
        }
        let tenant = &request.instance.key.scope.tenant;
        let stores = self
            .selection
            .stores(home, profile)
            .map_err(|_| HostError::Revoked)?;
        let name = draft_name(&request.instance.key, &self.binding.device)?;
        let change = match &request.action {
            Action::Inspect { offset } | Action::InspectAll { offset } => {
                let all = matches!(request.action, Action::InspectAll { .. });
                return Ok(self
                    .selection
                    .inspect(&stores, tenant, |records| self.view(records, *offset, all))
                    .unwrap_or(Reply::Conflict));
            }
            Action::InspectDraft {} => return Ok(self.inspect_draft(&stores, tenant, &name)),
            Action::Preview { change } | Action::Apply { change, .. } => change,
        };
        let mutation = match self.selection.inspect(&stores, tenant, |records| {
            self.prepare(&stores, tenant, &name, records, change)
        }) {
            Ok(Ok(mutation)) => mutation,
            Ok(Err(RejectedChange::Protected)) => return Ok(Reply::Protected),
            Ok(Err(RejectedChange::Conflict)) => return Ok(Reply::Conflict),
            Err(_) => return Ok(Reply::Conflict),
        };
        let deadline = checked_at
            .checked_add(SignedDuration::from_secs(ASSISTANT_PLANNING_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(expires_at);
        let Action::Apply {
            review,
            review_until,
            ..
        } = &request.action
        else {
            let review = self.review(request, change, deadline)?;
            return Ok(match mutation {
                Mutation::Activate(seat, former) => Reply::ReviewActivation {
                    review,
                    review_until: deadline,
                    goal: Box::new(self.full_row(&seat.goal)),
                    replaces: former,
                },
                _ => Reply::Review {
                    review,
                    review_until: deadline,
                },
            });
        };
        if *review_until <= checked_at
            || *review_until > deadline
            || !bool::from(
                review
                    .as_bytes()
                    .ct_eq(self.review(request, change, *review_until)?.as_bytes()),
            )
        {
            return Err(HostError::Revoked);
        }
        let attached = || {
            self.selection.context_current(home, profile)
                && self.selection.catalog_current(&stores)
                && current()
                && Timestamp::now() < *review_until
        };
        self.publish(&stores, tenant, mutation, change.expected(), &attached)
    }

    fn publish(
        &self,
        stores: &Stores,
        tenant: &TenantId,
        mutation: Mutation,
        expected: u64,
        current: &dyn Fn() -> bool,
    ) -> Result<Reply, HostError> {
        let denied = Cell::new(false);
        let before = || {
            if current() {
                return Ok(());
            }
            denied.set(true);
            Err(PlanError::StoreContended)
        };
        let check = |records: Records<'_>, next: u64| -> PlanResult<()> {
            if Some(next) != expected.checked_add(1)
                || !self.selection.matches(stores, records, tenant)
            {
                return Err(PlanError::StoreContended);
            }
            Ok(())
        };
        let actor = self.actor();
        // Hold the other released store's exact snapshot too. File locks
        // reject contention instead of waiting for a competing writer.
        let result = match mutation {
            Mutation::Goal(action) => {
                let goals = stores.goals.as_ref().ok_or(HostError::Revoked)?;
                stores.with_plan(|plan| {
                    goals
                        .apply_current_checked(
                            action,
                            &actor,
                            &|goal, next| check(Records { goal, plan }, next),
                            &before,
                        )
                        .map(|event| event.revision)
                })?
            }
            Mutation::Task(plan_id, revision, action) => {
                let plans = stores.plans.as_ref().ok_or(HostError::Revoked)?;
                stores.with_goal(|goal| {
                    plans
                        .apply_current_checked(
                            &plan_id,
                            vec![action],
                            &actor,
                            revision,
                            &|plan, meta, next| {
                                check(
                                    Records {
                                        goal,
                                        plan: Some((plan, meta)),
                                    },
                                    next.value(),
                                )
                            },
                            &before,
                        )
                        .map(|batch| batch.revision.value())
                })?
            }
            Mutation::NewGoal(name, goal) => {
                // Not even an empty directory for a caller who is gone.
                if !current() {
                    return Err(HostError::Revoked);
                }
                let (_root, store) = stores.provide(&name).map_err(|_| unavailable())?;
                stores.read(|records| {
                    store
                        .apply_current_checked(
                            GoalAction::Set { goal },
                            &actor,
                            &|_, next| check(records, next),
                            &before,
                        )
                        .map(|event| event.revision)
                })?
            }
            Mutation::Draft(seat, action) => stores.read(|records| {
                seat.store
                    .apply_current_checked(action, &actor, &|_, next| check(records, next), &before)
                    .map(|event| event.revision)
            })?,
            Mutation::Activate(seat, former) => {
                let reviewed = seat.goal.revision;
                let mut goal = seat.goal.clone();
                goal.status = GoalStatus::Active;
                // Names the former goal by its snapshot in the same store. The
                // store logs the actor, so its ID does not belong here.
                let setter = match &former {
                    Some(row) => format!("{actor};former-goal=rev-{}", row.revision),
                    None => actor.clone(),
                };
                let provided;
                let goals = match &stores.goals {
                    Some(goals) => goals,
                    None => {
                        if !current() {
                            return Err(HostError::Revoked);
                        }
                        provided = stores
                            .provide(crate::DEFAULT_GOAL_SPACE)
                            .map_err(|_| unavailable())?;
                        &provided.1
                    }
                };
                let released = stores.goals.is_some();
                let set = stores.with_plan(|plan| -> PlanResult<u64> {
                    seat.store.with_current_snapshot(|draft| {
                        if draft.revision != reviewed {
                            return Err(PlanError::StoreContended);
                        }
                        goals
                            .apply_current_checked(
                                GoalAction::Set { goal },
                                &setter,
                                &|goal, next| {
                                    // A goal that is not released is never replaced.
                                    if !released && goal.is_some() {
                                        return Err(PlanError::StoreContended);
                                    }
                                    check(Records { goal, plan }, next)
                                },
                                &before,
                            )
                            .map(|event| event.revision)
                    })?
                })?;
                if set.is_ok() {
                    // The change is done, also if this closing step is lost.
                    settled(|| {
                        seat.store.apply_at_revision(
                            Some(reviewed),
                            GoalAction::SetStatus {
                                status: GoalStatus::Active,
                                reason: Some("Became the current goal".to_owned()),
                            },
                            &actor,
                        )
                    });
                }
                set
            }
        };
        if denied.get() {
            return Err(HostError::Revoked);
        }
        match result {
            Ok(revision) => Ok(Reply::Applied { revision }),
            Err(
                PlanError::RevisionConflict { .. }
                | PlanError::StoreContended
                | PlanError::PlanUnknown { .. }
                | PlanError::GoalNotFound
                | PlanError::PlanNotFound,
            ) => Ok(Reply::Conflict),
            Err(PlanError::BatchActionRejected { .. }) => Ok(Reply::Protected),
            // An indeterminate commit must never cause an automatic retry.
            Err(_) => Err(unavailable()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, fs, num::NonZeroU64, path::PathBuf};

    use harw_knowledge::workbench::assistant::link::Standing;
    use harw_ops::workbench::agenda::Binding;
    use harw_plan::{FileGoalStore, FilePlanStore};
    use harw_protocol::uia::AssistantPlanningReply;
    use harw_types::WorkId;
    use serde_json::{Value, json};

    use super::{super::Selection, *};

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    struct Fixture {
        root: tempfile::TempDir,
        tenant: TenantId,
        profile: String,
        note: NoteRef,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            let tenant = TenantId::try_from_str("fixture")?;
            let home = root.path().join("home");
            fs::create_dir_all(&home)?;
            let row = Self {
                profile: harw_home::active_profile_name(&home),
                root,
                tenant,
                note: NoteRef {
                    id: WorkId::from_str("trip"),
                    revision: 1,
                    receipt: ContentDigest::of(b"note"),
                },
            };
            let workspace = row.workspace();
            fs::create_dir_all(workspace.join(".harw"))?;
            fs::write(
                workspace.join(".harw/config.toml"),
                "[tools.plan]\nenabled = true\npersist = true\n",
            )?;
            let plans = row.plans()?;
            let id = PlanId::new("plan");
            plans.create_for_tenant(
                id.clone(),
                "Fixture purpose".into(),
                Some(row.tenant.clone()),
                "human:fixture",
            )?;
            let node = harw_plan::testing::base_node("first");
            plans.apply(PlanAction::AddNode { node }, "human:fixture")?;
            plans.set_approval(&id, PlanApproval::Proposed, "human:fixture")?;
            harw_home::trust::trust_project(&home, &workspace)?;
            Ok(row)
        }

        fn home(&self) -> PathBuf {
            self.root.path().join("home")
        }

        fn workspace(&self) -> PathBuf {
            self.root.path().join("workspace")
        }

        fn plans(&self) -> TestResult<FilePlanStore> {
            Ok(FilePlanStore::new(
                self.workspace().join(".harw/plans/default"),
            )?)
        }

        fn grant(&self, writable: bool) -> TestResult<Grant> {
            self.release(writable, false)
        }

        /// A release of the plan, and of the current goal if asked.
        fn release(&self, writable: bool, goal: bool) -> TestResult<Grant> {
            Ok(Grant {
                binding: Binding {
                    device: DeviceId::from_str("owner"),
                    enrollment: 1,
                    grant_revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"grant"),
                },
                revision: NonZeroU64::MIN,
                writable,
                new_plans: writable,
                new_goals: writable,
                config_revision: NonZeroU64::MIN,
                epoch: NonZeroU64::MIN,
                selection: Selection::fixture(
                    &self.home(),
                    &self.profile,
                    &self.workspace(),
                    &self.tenant,
                    goal,
                )?,
                key: [7; 32],
            })
        }

        fn add(&self, grant: &Grant, objective: &str, confirm: bool) -> Result<Added, HostError> {
            let home = self.home();
            let place = Place {
                home: &home,
                profile: &self.profile,
                tenant: &self.tenant,
                scope: ContentDigest::of(b"scope"),
                live: &|| true,
            };
            grant.place_task(&place, &self.note, objective, confirm)
        }

        /// Reviews one new plan or creates it.
        fn create(
            &self,
            grant: &Grant,
            objective: &str,
            confirmed: Option<ContentDigest>,
            live: bool,
        ) -> Result<Option<(ContentDigest, u64)>, HostError> {
            grant.create_plan(
                &self.home(),
                &self.profile,
                &self.tenant,
                NEW,
                objective,
                confirmed,
                &|| live,
            )
        }

        fn known(&self) -> TestResult<usize> {
            Ok(self.plans()?.list_plans()?.len())
        }

        fn goals(&self, name: &str) -> TestResult<FileGoalStore> {
            Ok(FileGoalStore::new(self.goal_path(name))?)
        }

        fn goal_path(&self, name: &str) -> PathBuf {
            self.workspace().join(".harw/goals").join(name)
        }

        /// Gives the project an active current goal of its own.
        fn hold(&self) -> TestResult {
            let mut goal = Goal::draft(
                GoalId::new("g-current"),
                "Current purpose".to_owned(),
                Some(self.tenant.clone()),
            );
            goal.status = GoalStatus::Active;
            self.goals("default")?
                .apply(GoalAction::Set { goal }, "human:fixture")?;
            Ok(())
        }

        fn request(&self, action: Value) -> TestResult<Request> {
            Ok(serde_json::from_value(json!({
                "instance": {
                    "key": {
                        "scope": {
                            "issuer": "issuer", "issuer_key_fingerprint": vec![1u8; 32],
                            "tenant": self.tenant, "user_id": "account"
                        },
                        "instance_id": "one"
                    },
                    "coordinator": {
                        "node": "host", "key_fingerprint": vec![2u8; 32], "epoch": 1
                    }
                },
                "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
                "config_revision": 1, "grant_revision": 1, "sharing_revision": 1,
                "action": action
            }))?)
        }

        /// The name of the store of the own draft.
        fn seat(&self, grant: &Grant) -> TestResult<String> {
            let request = self.request(json!({"kind": "inspect_draft"}))?;
            Ok(draft_name(&request.instance.key, &grant.binding.device)?)
        }

        /// One request of the device. Each answer must be a valid one.
        fn ask(
            &self,
            grant: &Grant,
            action: Value,
            live: &dyn Fn() -> bool,
        ) -> TestResult<Result<Reply, HostError>> {
            let request = self.request(action)?;
            let checked_at = Timestamp::now();
            let expires_at = checked_at.checked_add(SignedDuration::from_secs(600))?;
            let answer = grant.visit(
                &self.home(),
                &self.profile,
                &request,
                checked_at,
                expires_at,
                live,
            );
            if let Ok(result) = &answer {
                AssistantPlanningReply {
                    instance: request.instance.clone(),
                    definition: request.definition.clone(),
                    config_revision: request.config_revision,
                    grant_revision: request.grant_revision,
                    sharing_revision: grant.revision,
                    checked_at,
                    expires_at,
                    writable: grant.writable,
                    result: result.clone(),
                }
                .validate_for(&request)?;
            }
            Ok(answer)
        }

        fn look(&self, grant: &Grant) -> TestResult<Reply> {
            Ok(self.ask(grant, json!({"kind": "inspect_draft"}), &|| true)??)
        }

        fn review(&self, grant: &Grant, change: &Value) -> TestResult<Reply> {
            let action = json!({"kind": "preview", "change": change});
            Ok(self.ask(grant, action, &|| true)??)
        }

        /// The confirmation of a change that the device has reviewed.
        fn confirmed(&self, grant: &Grant, change: &Value) -> TestResult<Value> {
            let (Reply::Review {
                review,
                review_until,
            }
            | Reply::ReviewActivation {
                review,
                review_until,
                ..
            }) = self.review(grant, change)?
            else {
                return Err("no review".into());
            };
            Ok(json!({
                "kind": "apply", "change": change, "review": review, "review_until": review_until
            }))
        }

        /// Reviews and confirms one change.
        fn make(&self, grant: &Grant, change: &Value) -> TestResult<Reply> {
            let action = self.confirmed(grant, change)?;
            Ok(self.ask(grant, action, &|| true)??)
        }

        /// Creates a plain draft and gives the change that activates it.
        fn drafted(&self, grant: &Grant) -> TestResult<Value> {
            assert!(matches!(
                self.make(grant, &create(0))?,
                Reply::Applied { revision: 1 }
            ));
            let Reply::Draft {
                draft: Some(draft),
                current,
                ..
            } = self.look(grant)?
            else {
                return Err("no draft".into());
            };
            let mut change = json!({
                "kind": "activate_goal", "id": draft.id, "revision": draft.revision, "expected": 0
            });
            if let Some(current) = current {
                change["replaces"] = json!(current.id);
                change["expected"] = json!(current.revision);
            }
            Ok(change)
        }
    }

    fn create(expected: u64) -> Value {
        json!({"kind": "create_goal", "expected": expected, "statement": "Plant a garden"})
    }

    /// Whether this is the bare answer of a state without an open draft.
    fn is(reply: &Reply, state: State, create: Option<u64>) -> bool {
        matches!(
            reply,
            Reply::Draft {
                state: found,
                draft: None,
                create_expected,
                can_activate: false,
                ..
            } if *found == state && *create_expected == create
        )
    }

    const NEW: &str = "chat-0123456789abcdef";

    #[test]
    fn a_confirmed_plan_is_created_once_and_only_proposed() -> TestResult {
        let f = Fixture::new()?;
        let grant = f.grant(true)?;
        let objective = "Plant the garden";
        let (seen, revision) = f
            .create(&grant, objective, None, true)?
            .ok_or("no review")?;
        assert_eq!((revision, f.known()?), (0, 1));
        let before = f.plans()?.current()?.revision;
        // The review does not depend on the time.
        assert_eq!(f.create(&grant, objective, None, true)?, Some((seen, 0)));
        let made = f.create(&grant, objective, Some(seen), true)?;
        assert!(made.is_some_and(|(same, revision)| same == seen && revision > 0));

        let plans = f.plans()?;
        let (id, former) = (PlanId::new(NEW), PlanId::new("plan"));
        assert_eq!(plans.current()?.id, former);
        assert_eq!(plans.plan_meta(&former)?.approval, PlanApproval::Proposed);
        let plan = plans.plan_by_id(&id)?;
        assert_eq!(plan.goal_statement, objective);
        assert!(plan.nodes.is_empty() && plan.tenant.as_ref() == Some(&f.tenant));
        let meta = plans.plan_meta(&id)?;
        assert!(meta.approval == PlanApproval::Proposed && !meta.archived);

        // A repeat finds the plan and writes nothing.
        assert!(f.create(&grant, objective, Some(seen), true)?.is_none());
        assert!(f.create(&grant, objective, None, true)?.is_none());
        assert_eq!(f.known()?, 2);

        // The former plan is unchanged and the only active one.
        assert_eq!(plans.current()?.revision, before);
        assert!(
            plans
                .list_plans()?
                .iter()
                .all(|plan| plan.active == (plan.id == former))
        );

        // Only the first event of the new plan names the former one.
        plans.switch_plan(&id, "human:fixture")?;
        let events = plans.history(None)?;
        let first = events.first().ok_or("no event")?;
        assert!(first.actor.starts_with("owner-device:"));
        assert!(first.actor.ends_with(";former-plan=plan"));
        Ok(())
    }

    #[test]
    fn a_plan_that_an_earlier_version_left_unfinished_stays_as_it_is() -> TestResult {
        let f = Fixture::new()?;
        let grant = f.grant(true)?;
        let objective = "Plant the garden";
        let (seen, _) = f
            .create(&grant, objective, None, true)?
            .ok_or("no review")?;
        // An earlier version created the plan as the active one and stopped.
        let id = PlanId::new(NEW);
        f.plans()?.create_for_tenant(
            id.clone(),
            objective.into(),
            Some(f.tenant.clone()),
            "owner-device:x;former-plan=plan",
        )?;
        assert!(f.create(&grant, objective, Some(seen), true)?.is_none());
        assert_eq!(f.known()?, 2);
        let plans = f.plans()?;
        assert_eq!(plans.current()?.id, id);
        assert_eq!(plans.plan_meta(&id)?.approval, PlanApproval::Confirmed);
        assert_eq!(plans.history(None)?.len(), 1);
        Ok(())
    }

    #[test]
    fn a_plan_that_is_not_the_reviewed_one_is_not_created() -> TestResult {
        let f = Fixture::new()?;
        let grant = f.grant(true)?;
        let objective = "Plant the garden";
        let (seen, _) = f
            .create(&grant, objective, None, true)?
            .ok_or("no review")?;
        let mut closed = f.grant(true)?;
        closed.new_plans = false;
        assert!(f.create(&closed, objective, None, true).is_err());
        // A confirmed call that wrote nothing is never an error.
        assert!(f.create(&closed, objective, Some(seen), true)?.is_none());
        for (text, live) in [
            ("Plant the garden twice", true),
            ("Plant the garden\nand water it", true),
            (objective, false),
        ] {
            assert!(f.create(&grant, text, Some(seen), live)?.is_none());
        }
        assert_eq!(f.known()?, 1);

        // Another active plan is another review.
        f.plans()?.create_for_tenant(
            PlanId::new("other"),
            "Another purpose".into(),
            Some(f.tenant.clone()),
            "human:fixture",
        )?;
        assert!(f.create(&grant, objective, Some(seen), true)?.is_none());
        assert_eq!(f.known()?, 2);
        assert_eq!(f.plans()?.current()?.id, PlanId::new("other"));
        Ok(())
    }

    #[test]
    fn a_release_without_new_plans_keeps_its_stored_form() -> TestResult {
        let f = Fixture::new()?;
        let stored = serde_json::to_string(&f.grant(false)?)?;
        assert!(!stored.contains("new_plans"));
        let loaded: Grant = serde_json::from_str(&stored)?;
        assert!(!loaded.new_plans);
        Ok(())
    }

    #[test]
    fn one_note_revision_adds_one_draft_task() -> TestResult {
        let mut f = Fixture::new()?;
        assert!(f.add(&f.grant(false)?, "Buy the ticket", true).is_err());
        let grant = f.grant(true)?;
        assert!(f.add(&grant, " ", false).is_err());
        let before = f.plans()?.current()?.revision.value();
        let preview = f.add(&grant, "Buy the ticket", false)?;
        assert!(!preview.existing && preview.revision == before + 1);
        assert_eq!(f.plans()?.current()?.nodes.len(), 1);
        let added = f.add(&grant, "Buy the ticket", true)?;
        assert_eq!(
            (&added.target, added.revision, added.pin),
            (&preview.target, preview.revision, preview.pin)
        );
        // The release covers the plan before the task. The task is found.
        let again = f.add(&grant, "Buy the ticket", true)?;
        assert!(again.existing && again.target == added.target && again.pin == added.pin);
        let plan = f.plans()?.current()?;
        assert_eq!(plan.nodes.len(), 2);
        assert_eq!(plan.nodes[1].status, PlanNodeStatus::Draft);
        assert!(plan.nodes[1].assignment.is_none());
        f.note.revision = 2;
        assert!(f.add(&grant, "Buy the ticket", true).is_err());
        Ok(())
    }

    #[test]
    fn only_the_text_of_the_linked_task_counts_as_its_change() -> TestResult {
        let mut f = Fixture::new()?;
        let first = f.add(&f.grant(true)?, "Buy the ticket", true)?;
        f.note.revision = 2;
        let second = f.add(&f.grant(true)?, "Pack the bag", true)?;
        assert_ne!(first.target, second.target);
        let grant = f.grant(true)?;
        let look = |target: &Target| -> TestResult<_> {
            Ok(grant
                .selection
                .look(&f.home(), &f.profile, &f.tenant, &[target])?
                .remove(0))
        };
        assert_eq!(look(&first.target)?, Ok((second.revision, first.pin)));
        let Target::Task { project, plan, id } = first.target.clone() else {
            return Err("task".into());
        };
        let missing = Target::Task {
            project,
            plan: plan.clone(),
            id: "missing".into(),
        };
        assert_eq!(look(&missing)?, Err(Standing::Gone));
        let elsewhere = Target::Task {
            project,
            plan: "other".into(),
            id: id.clone(),
        };
        assert_eq!(look(&elsewhere)?, Err(Standing::Unknown));
        f.plans()?.apply(
            PlanAction::UpdateNode {
                id: TaskId::new(id),
                patch: NodePatch {
                    objective: Some("Buy two tickets".into()),
                    ..NodePatch::default()
                },
            },
            "human:fixture",
        )?;
        let (revision, pin) = look(&first.target)?.map_err(|_| "changed task")?;
        assert!(revision > second.revision && pin != first.pin);
        Ok(())
    }

    #[test]
    fn a_device_creates_one_draft_beside_the_current_goal() -> TestResult {
        let f = Fixture::new()?;
        f.hold()?;
        let grant = f.release(true, true)?;
        let seat = f.goal_path(&f.seat(&grant)?);
        let empty = f.look(&grant)?;
        assert!(is(&empty, State::Empty, Some(0)));
        assert!(matches!(empty, Reply::Draft { current: Some(row), .. }
            if row.status == "active" && row.revision == 1 && row.details.is_some()));

        let mut change = create(0);
        change["priority"] = json!("high");
        change["due_at"] = json!("2030-01-01T00:00:00Z");
        change["criteria"] = json!(["Two beds", "One tree"]);
        change["depends_on"] = json!(["g-other"]);
        let apply = f.confirmed(&grant, &change)?;
        assert!(!seat.exists());

        // Another text than the reviewed one, and a caller who is gone.
        let mut altered = apply.clone();
        altered["change"]["statement"] = json!("Sell the garden");
        assert!(f.ask(&grant, altered, &|| true)?.is_err());
        let attached = Cell::new(true);
        let gone = f.ask(&grant, apply.clone(), &|| attached.replace(false))?;
        assert!(gone.is_err() && !seat.exists());

        let made = f.ask(&grant, apply.clone(), &|| true)??;
        assert!(matches!(made, Reply::Applied { revision: 1 }));
        // Neither a repeat nor another first draft creates a second one.
        assert!(matches!(f.ask(&grant, apply, &|| true)??, Reply::Conflict));
        for expected in [0, 1] {
            let again = f.review(&grant, &create(expected))?;
            assert!(matches!(again, Reply::Conflict));
        }

        let store = f.goals(&f.seat(&grant)?)?;
        let goal = store.current()?;
        assert_eq!((goal.status, goal.revision), (GoalStatus::Draft, 1));
        assert!(goal.id.as_str().starts_with("device-goal-"));
        assert_eq!(goal.tenant.as_ref(), Some(&f.tenant));
        assert_eq!(goal.acceptance_criteria.len(), 2);
        assert!(goal.priority().is_some() && goal.due_at().is_some());
        assert!(goal.plan_id.is_none() && goal.evidence.is_empty());
        let events = store.history(None)?;
        assert!(events.len() == 1 && events[0].actor.starts_with("owner-device:"));

        // The release still covers the untouched current goal and the plan.
        let current = f.goals("default")?.current()?;
        assert_eq!((current.id.as_str(), current.revision), ("g-current", 1));
        for kind in ["inspect", "inspect_all"] {
            let view = f.ask(&grant, json!({"kind": kind, "offset": 0}), &|| true)??;
            assert!(matches!(&view, Reply::View { goal: Some(_), .. }));
            assert!(!serde_json::to_string(&view)?.contains("garden"));
        }
        let open = f.look(&grant)?;
        let wire = serde_json::to_string(&open)?;
        for hidden in ["g-current", "device-goal-", "device-draft."] {
            assert!(!wire.contains(hidden), "{hidden}");
        }
        assert!(matches!(open, Reply::Draft {
            state: State::Open, draft: Some(row), can_activate: true, ..
        } if row.can_edit && row.revision == 1));
        Ok(())
    }

    #[test]
    fn the_own_draft_follows_the_edit_rules_and_an_active_goal_stays_read_only() -> TestResult {
        let f = Fixture::new()?;
        f.hold()?;
        let grant = f.release(true, true)?;
        let id = f.drafted(&grant)?["id"].clone();
        let details = json!({
            "kind": "edit_goal_details", "id": id, "expected": 1,
            "statement": "Plant two gardens", "criteria": ["Two beds"]
        });
        assert!(matches!(
            f.make(&grant, &details)?,
            Reply::Applied { revision: 2 }
        ));
        assert!(matches!(f.review(&grant, &details)?, Reply::Conflict));
        let text = json!({
            "kind": "edit_goal", "id": id, "expected": 2, "statement": "Plant three gardens"
        });
        assert!(matches!(
            f.make(&grant, &text)?,
            Reply::Applied { revision: 3 }
        ));
        // A draft is not being worked on, so nothing can block it.
        let block = json!({"kind": "block_goal", "id": id, "expected": 3});
        assert!(matches!(f.review(&grant, &block)?, Reply::Conflict));
        let goal = f.goals(&f.seat(&grant)?)?.current()?;
        assert_eq!(goal.statement, "Plant three gardens");
        assert_eq!(goal.acceptance_criteria.len(), 1);

        let active = grant.alias("goal", "g-current");
        let edit = json!({
            "kind": "edit_goal", "id": active, "expected": 1, "statement": "Another purpose"
        });
        assert!(matches!(f.review(&grant, &edit)?, Reply::Protected));
        let block = json!({"kind": "block_goal", "id": active, "expected": 1});
        assert!(matches!(f.review(&grant, &block)?, Reply::Review { .. }));
        assert_eq!(f.goals("default")?.current()?.revision, 1);
        Ok(())
    }

    #[test]
    fn a_second_confirmed_step_replaces_the_shown_goal_and_starts_nothing() -> TestResult {
        let f = Fixture::new()?;
        f.hold()?;
        let grant = f.release(true, true)?;
        let first = f.confirmed(&grant, &create(0))?;
        let change = f.drafted(&grant)?;
        let plan = f.plans()?.current()?;

        // Another revision, another goal and no goal at all are not this one.
        for (field, value) in [
            ("expected", json!(2)),
            ("revision", json!(2)),
            ("replaces", json!("0123456789abcdef")),
        ] {
            let mut stale = change.clone();
            stale[field] = value;
            assert!(matches!(f.review(&grant, &stale)?, Reply::Conflict));
        }
        let mut blind = change.clone();
        blind["expected"] = json!(0);
        blind.as_object_mut().ok_or("change")?.remove("replaces");
        assert!(matches!(f.review(&grant, &blind)?, Reply::Conflict));

        assert!(matches!(
            f.review(&grant, &change)?,
            Reply::ReviewActivation { goal, replaces: Some(former), .. }
                if goal.statement == "Plant a garden" && former.statement == "Current purpose"
        ));
        let apply = f.confirmed(&grant, &change)?;
        let attached = Cell::new(true);
        let gone = f.ask(&grant, apply.clone(), &|| attached.replace(false))?;
        assert!(gone.is_err());
        assert_eq!(f.goals("default")?.current()?.revision, 1);

        let made = f.ask(&grant, apply.clone(), &|| true)??;
        assert!(matches!(made, Reply::Applied { revision: 2 }));
        let current = f.goals("default")?.current()?;
        assert_eq!((current.status, current.revision), (GoalStatus::Active, 2));
        assert_eq!(current.statement, "Plant a garden");
        assert!(current.plan_id.is_none() && current.plan_revision.is_none());
        let events = f.goals("default")?.history(Some(2))?;
        assert!(events.len() == 1 && events[0].actor.starts_with("owner-device:"));
        // The event leads to the former goal, but does not say its ID.
        assert!(events[0].actor.ends_with(";former-goal=rev-1"));
        assert!(!events[0].actor.contains("g-current"));
        let former = fs::read(f.goal_path("default").join("rev-1.json"))?;
        let former: Goal = serde_json::from_slice(&former)?;
        assert_eq!(former.id.as_str(), "g-current");
        let seat = f.goals(&f.seat(&grant)?)?.current()?;
        assert_eq!((seat.status, seat.revision), (GoalStatus::Active, 2));
        assert_eq!(seat.id, current.id);
        let after = f.plans()?.current()?;
        assert!(after.id == plan.id && after.revision == plan.revision);
        assert_eq!(f.known()?, 1);

        // The release named the former goal and ends here. The device still
        // learns that its own step was done.
        for repeated in [apply, first.clone()] {
            assert!(matches!(
                f.ask(&grant, repeated, &|| true)??,
                Reply::Conflict
            ));
        }
        assert!(is(&f.look(&grant)?, State::Activated, None));

        // A new release starts the next draft where the last one ended.
        let next = f.release(true, true)?;
        assert!(is(&f.look(&next)?, State::Activated, Some(2)));
        assert!(matches!(f.ask(&next, first, &|| true)??, Reply::Conflict));
        assert!(matches!(
            f.make(&next, &create(2))?,
            Reply::Applied { revision: 3 }
        ));
        assert_eq!(f.goals("default")?.current()?.revision, 2);
        Ok(())
    }

    #[test]
    fn without_a_released_goal_only_an_empty_place_is_filled() -> TestResult {
        let f = Fixture::new()?;
        let grant = f.release(true, false)?;
        assert!(is(&f.look(&grant)?, State::Empty, Some(0)));
        let change = f.drafted(&grant)?;
        assert!(change.get("replaces").is_none());
        let apply = f.confirmed(&grant, &change)?;
        let made = f.ask(&grant, apply.clone(), &|| true)??;
        assert!(matches!(made, Reply::Applied { revision: 1 }));
        let goals = f.goals("default")?;
        assert_eq!(goals.current()?.status, GoalStatus::Active);
        assert!(!goals.history(None)?[0].actor.contains("former-goal"));
        assert!(matches!(f.ask(&grant, apply, &|| true)??, Reply::Conflict));
        assert!(is(&f.look(&grant)?, State::Activated, Some(2)));

        // A goal that was not released is neither shown nor replaced.
        let f = Fixture::new()?;
        f.hold()?;
        let grant = f.release(true, false)?;
        let change = f.drafted(&grant)?;
        let open = f.look(&grant)?;
        assert!(!serde_json::to_string(&open)?.contains("Current purpose"));
        assert!(matches!(
            open,
            Reply::Draft {
                state: State::Open,
                current: None,
                can_activate: false,
                ..
            }
        ));
        assert!(matches!(f.review(&grant, &change)?, Reply::Protected));
        assert_eq!(f.goals("default")?.current()?.id.as_str(), "g-current");
        Ok(())
    }

    #[test]
    fn each_device_has_its_own_draft() -> TestResult {
        let f = Fixture::new()?;
        let grant = f.release(true, false)?;
        let change = f.drafted(&grant)?;
        let mut other = f.release(true, false)?;
        other.binding.device = DeviceId::from_str("other");
        assert_ne!(f.seat(&grant)?, f.seat(&other)?);
        assert!(is(&f.look(&other)?, State::Empty, Some(0)));
        assert!(matches!(f.review(&other, &change)?, Reply::Conflict));
        // A worker takes only such a name for the store of a goal ID.
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        assert!(!f.seat(&grant)?.bytes().all(plain));
        Ok(())
    }

    #[test]
    fn an_older_release_with_new_plans_does_not_include_goals() -> TestResult {
        let f = Fixture::new()?;
        f.hold()?;
        assert!(!serde_json::to_string(&f.release(false, true)?)?.contains("new_goals"));
        let mut stored = serde_json::to_value(f.release(true, true)?)?;
        assert_eq!(stored["new_goals"], json!(true));
        stored.as_object_mut().ok_or("release")?.remove("new_goals");
        let older: Grant = serde_json::from_value(stored.clone())?;
        assert!(older.new_plans && !older.new_goals);
        assert_eq!(serde_json::to_value(&older)?, stored);
        assert!(is(&f.look(&older)?, State::NotReleased, None));
        assert!(matches!(f.review(&older, &create(0))?, Reply::Protected));
        let activate = json!({
            "kind": "activate_goal", "id": "ab".repeat(8), "revision": 1, "expected": 0
        });
        assert!(matches!(f.review(&older, &activate)?, Reply::Protected));
        assert!(f.create(&older, "Plant the garden", None, true)?.is_some());

        let reader = f.release(false, true)?;
        assert!(is(&f.look(&reader)?, State::NotReleased, None));
        assert!(matches!(f.review(&reader, &create(0))?, Reply::Protected));

        // Goals never come without the right to edit and the new plans.
        let mut grant = f.release(true, true)?;
        grant.revision = NonZeroU64::new(2).ok_or("revision")?;
        let enrolled = [grant.binding.clone()];
        let mut grants = [grant];
        assert!(super::super::valid(&grants, &enrolled, 2));
        grants[0].new_plans = false;
        assert!(!super::super::valid(&grants, &enrolled, 2));
        grants[0].new_plans = true;
        grants[0].writable = false;
        assert!(!super::super::valid(&grants, &enrolled, 2));
        Ok(())
    }

    #[test]
    fn an_interrupted_step_is_recognized_and_never_repeated() -> TestResult {
        let f = Fixture::new()?;
        let grant = f.release(true, false)?;
        let change = f.drafted(&grant)?;
        let name = f.seat(&grant)?;
        // The publication was done, the closing step was lost.
        let mut goal = f.goals(&name)?.current()?;
        goal.status = GoalStatus::Active;
        f.goals("default")?
            .apply(GoalAction::Set { goal }, "human:fixture")?;
        for grant in [grant, f.release(true, true)?] {
            assert!(is(&f.look(&grant)?, State::Activated, Some(1)));
            let id = grant.alias("goal", f.goals(&name)?.current()?.id.as_str());
            let mut again = change.clone();
            again["id"] = json!(id);
            assert!(matches!(f.review(&grant, &again)?, Reply::Conflict));
        }
        // Another current goal does not open the used draft again.
        f.hold()?;
        let grant = f.release(true, true)?;
        assert!(is(&f.look(&grant)?, State::Activated, Some(1)));
        assert!(matches!(
            f.make(&grant, &create(1))?,
            Reply::Applied { revision: 2 }
        ));
        assert!(matches!(
            f.look(&grant)?,
            Reply::Draft {
                state: State::Open,
                can_activate: true,
                ..
            }
        ));

        // The publication left an event without its snapshot.
        let f = Fixture::new()?;
        f.hold()?;
        let grant = f.release(true, true)?;
        f.drafted(&grant)?;
        let set = fs::read_to_string(f.goal_path(&f.seat(&grant)?).join("history.jsonl"))?;
        let mut set: Value = serde_json::from_str(set.trim())?;
        set["revision"] = json!(2);
        let history = f.goal_path("default").join("history.jsonl");
        let before = fs::read_to_string(&history)?;
        fs::write(&history, format!("{before}{set}\n"))?;
        assert!(is(&f.look(&grant)?, State::Unclear, None));
        assert!(matches!(f.review(&grant, &create(1))?, Reply::Protected));

        let f = Fixture::new()?;
        let grant = f.release(true, false)?;
        f.drafted(&grant)?;
        let path = f.goal_path(&f.seat(&grant)?);
        let unclear = || -> TestResult<bool> {
            Ok(is(&f.look(&grant)?, State::Unclear, None)
                && matches!(f.review(&grant, &create(1))?, Reply::Protected))
        };
        // An event without its snapshot, first after one and then alone.
        let history = path.join("history.jsonl");
        let first = fs::read_to_string(&history)?;
        let mut event: Value = serde_json::from_str(first.trim())?;
        event["revision"] = json!(2);
        fs::write(&history, format!("{first}{event}\n"))?;
        assert!(unclear()?);
        fs::write(&history, first)?;
        assert!(!unclear()?);
        fs::remove_file(path.join("rev-1.json"))?;
        assert!(unclear()?);
        Ok(())
    }
}

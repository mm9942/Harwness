//! Only five mutations can be represented. Both inspection and Apply use
//! the same row policy. A review names one exact change within one grant.
//! The durable store revision consumes it even across a lost response.
//! The local owner can also add one draft task from a note. With its own right
//! a confirmed proposal of the conversation can also create one plan, which is
//! only proposed there.

use std::{cell::Cell, path::Path, thread, time::Duration};

use super::super::RejectedChange;
use harw_knowledge::workbench::assistant::{NoteRef, link::Target};
use harw_memory::facts::redact;
use harw_plan::{
    GoalAction, GoalPatch, GoalStatus, NodePatch, PlanAction, PlanApproval, PlanError, PlanId,
    PlanNode, PlanNodeKind, PlanNodeStatus, PlanResult, PlanStore as _, RevisionId, TaskId,
};
use harw_plan_bridge::offset_from_timestamp;
use harw_protocol::uia::{
    ASSISTANT_PLANNING_REVIEW_SECS, AssistantPlanningAction as Action,
    AssistantPlanningChange as Change, AssistantPlanningRequest as Request,
    AssistantPlanningResult as Reply,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, TenantId};
use jiff::{SignedDuration, Timestamp};
use subtle::ConstantTimeEq;

use super::{
    Grant, Owner, denied, digest,
    selection::{Records, Stores, task_text},
    unavailable,
};

enum Mutation {
    Goal(GoalAction),
    Task(PlanId, RevisionId, PlanAction),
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

/// How often a step after the creation of a plan is tried while another
/// writer holds the lock, and the time between two of them.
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

/// Whether one step after a creation took effect. Only a lock that another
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
    /// The store has no single step for a proposed plan. It creates the plan
    /// as the active one, so the two steps after that make it a proposal and
    /// return to the former plan.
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
        // Only this event names the former plan. If a later step is lost, the
        // owner can see there which plan was active.
        let creator = format!("{actor};former-plan={}", new.former.as_str());
        let created = plans.create_for_tenant(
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
        // Both run in any case, so that one failure leaves as little as possible.
        let proposed = settled(|| plans.set_approval(&new.id, PlanApproval::Proposed, &actor));
        let returned = settled(|| plans.switch_plan(&new.former, &actor));
        if !(proposed && returned) {
            return Err(unavailable());
        }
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

    fn prepare(&self, records: Records<'_>, change: &Change) -> Result<Mutation, RejectedChange> {
        if !self.writable {
            return Err(RejectedChange::Protected);
        }
        match change {
            Change::EditGoal { id, expected, .. } | Change::BlockGoal { id, expected } => {
                let goal = records.goal.ok_or(RejectedChange::Conflict)?;
                let row = self.goal_row(goal);
                if row.id != *id || row.revision != *expected {
                    return Err(RejectedChange::Conflict);
                }
                match change {
                    Change::EditGoal { statement, .. }
                        if row.can_edit
                            && statement != &goal.statement
                            && redact(statement) == *statement =>
                    {
                        Ok(Mutation::Goal(GoalAction::Refine {
                            patch: GoalPatch {
                                statement: Some(statement.clone()),
                                ..GoalPatch::default()
                            },
                        }))
                    }
                    Change::BlockGoal { .. } if row.can_block => {
                        Ok(Mutation::Goal(GoalAction::SetStatus {
                            status: GoalStatus::Blocked,
                            reason: Some("Owner review".to_owned()),
                        }))
                    }
                    _ => Err(RejectedChange::Protected),
                }
            }
            Change::EditGoalDetails { id, expected, .. } => {
                let goal = records.goal.ok_or(RejectedChange::Conflict)?;
                if self.alias("goal", goal.id.as_str()) != *id || goal.revision != *expected {
                    return Err(RejectedChange::Conflict);
                }
                let patch = self
                    .goal_patch(goal, change)
                    .ok_or(RejectedChange::Protected)?;
                Ok(Mutation::Goal(GoalAction::Refine { patch }))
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
        let change = match &request.action {
            Action::Inspect { offset } | Action::InspectAll { offset } => {
                let all = matches!(request.action, Action::InspectAll { .. });
                return Ok(self
                    .selection
                    .inspect(&stores, tenant, |records| self.view(records, *offset, all))
                    .unwrap_or(Reply::Conflict));
            }
            Action::Preview { change } | Action::Apply { change, .. } => change,
        };
        let mutation = match self
            .selection
            .inspect(&stores, tenant, |records| self.prepare(records, change))
        {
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
            return Ok(Reply::Review {
                review: self.review(request, change, deadline)?,
                review_until: deadline,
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
    use harw_plan::FilePlanStore;
    use harw_types::{DeviceId, WorkId};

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
                config_revision: NonZeroU64::MIN,
                epoch: NonZeroU64::MIN,
                selection: Selection::fixture(
                    &self.home(),
                    &self.profile,
                    &self.workspace(),
                    &self.tenant,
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

        // Only the first event of the new plan names the former one.
        plans.switch_plan(&id, "human:fixture")?;
        let events = plans.history(None)?;
        let first = events.first().ok_or("no event")?;
        assert!(first.actor.starts_with("owner-device:"));
        assert!(first.actor.ends_with(";former-plan=plan"));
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
}

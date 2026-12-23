//! Resolve the project locally. A client cannot supply a path or store id.
//! We retain file descriptors while the stores are in use. The workspace,
//! store directories, project trust and effective policy are checked again
//! at delivery and before the durable mutation.
//! A goal that is not released has its own store beside the released one. It
//! is opened below the same anchor and is part of no pin.

use std::{
    fs::File,
    io::ErrorKind,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, entry_type_at, mkdir_at, open_beneath, open_dir_nofollow,
};
use harw_knowledge::workbench::assistant::link::{Standing, Target};
use harw_plan::{
    FileGoalStore, FilePlanStore, Goal, GoalAction, GoalStatus, GoalStore as _, Plan, PlanError,
    PlanMeta, PlanNode, PlanNodeStatus, PlanToolConfig,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, TenantId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Owner, denied, digest, view};
use crate::personal_uia_capabilities::workspace_fingerprint;

fn invalid() -> HostError {
    denied("Keine passende aktuelle Ziel- oder Planrevision im freigegebenen Projekt.")
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::personal_uia_workbench) struct Selection {
    workspace: PathBuf,
    context: ContentDigest,
    goal: Option<ContentDigest>,
    plan: Option<ContentDigest>,
    #[serde(default)]
    catalog: Option<ContentDigest>,
}

pub(super) struct Root {
    directory: File,
    path: PathBuf,
}

impl Root {
    fn open(anchor: &File, workspace: &Path, path: PathBuf) -> Result<Self, HostError> {
        let subpath = path.strip_prefix(workspace).map_err(|_| invalid())?;
        let directory =
            open_beneath(anchor.as_fd(), subpath, OpenMode::read_only()).map_err(|_| invalid())?;
        ensure_owned_directory(&directory).map_err(|_| invalid())?;
        #[cfg(target_os = "linux")]
        let path = {
            use std::os::fd::AsRawFd as _;
            PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
        };
        let mut budget = 16_384;
        physical_tree(&path, 2, &mut budget)?;
        Ok(Self { directory, path })
    }

    fn identity(&self) -> Result<(u64, u64), HostError> {
        let meta = self.directory.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
}

// Neither the lock nor a WAL or a staged snapshot may be redirected out
// of the approved directory through hard links, symlinks or special files.
fn physical_tree(path: &Path, depth: u8, budget: &mut usize) -> Result<(), HostError> {
    for entry in path.read_dir().map_err(|_| invalid())? {
        *budget = budget.checked_sub(1).ok_or_else(invalid)?;
        let entry = entry.map_err(|_| invalid())?;
        let metadata = entry.metadata().map_err(|_| invalid())?;
        if metadata.is_dir() && depth > 0 {
            let child = File::from(open_dir_nofollow(&entry.path()).map_err(|_| invalid())?);
            ensure_owned_directory(&child).map_err(|_| invalid())?;
            physical_tree(&entry.path(), depth - 1, budget)?;
        } else if !metadata.is_file() || metadata.nlink() != 1 || metadata.mode() & 0o022 != 0 {
            return Err(invalid());
        }
    }
    Ok(())
}

struct Roots {
    context: ContentDigest,
    config: PlanToolConfig,
    goal: Option<Root>,
    plan: Option<Root>,
    /// The opened workspace, for the goals beside the released one. No grant
    /// pins these three.
    anchor: File,
    workspace: PathBuf,
    goals: PathBuf,
}

impl Roots {
    fn open(
        home: &Path,
        profile: &str,
        workspace: &Path,
        goal: bool,
        plan: bool,
    ) -> Result<Self, HostError> {
        let project =
            harw_home::project::discover_project(workspace, &[]).map_err(|_| invalid())?;
        if project.root != workspace
            || (!goal && !plan)
            || harw_home::active_profile_name(home) != profile
        {
            return Err(invalid());
        }
        crate::runtime_entry::refuse_isolated(home, workspace, "Ziele und Pläne")
            .map_err(|_| invalid())?;
        let fingerprint = workspace_fingerprint(home, workspace).map_err(|_| invalid())?;
        let anchor = File::from(open_dir_nofollow(workspace).map_err(|_| invalid())?);
        let layers = harw_home::paths::config_layers_report_at_profile(home, profile, workspace)
            .map_err(|_| invalid())?;
        if layers.untrusted_repo.is_some() {
            return Err(invalid());
        }
        let configured = harw_config::discover_config(&layers.layers).map_err(|_| invalid())?;
        let config = crate::plan_tool_config_from_section(&configured.harness.tools.plan)
            .map_err(|_| invalid())?;
        if !config.enabled || !config.persist {
            return Err(invalid());
        }
        let project_home = harw_home::project::ProjectHome::at(&project);
        let goal = goal
            .then(|| {
                Root::open(
                    &anchor,
                    workspace,
                    project_home.goals_dir().join(crate::DEFAULT_GOAL_SPACE),
                )
            })
            .transpose()?;
        let plan = plan
            .then(|| {
                Root::open(
                    &anchor,
                    workspace,
                    project_home.plans_dir().join(crate::DEFAULT_PLAN_SPACE),
                )
            })
            .transpose()?;
        let context = digest(&(
            "harw.personal-uia.project-sources/v1",
            profile,
            fingerprint,
            &config,
            goal.as_ref().map(Root::identity).transpose()?,
            plan.as_ref().map(Root::identity).transpose()?,
        ))?;
        Ok(Self {
            context,
            config,
            goal,
            plan,
            anchor,
            workspace: workspace.to_owned(),
            goals: project_home.goals_dir(),
        })
    }

    /// The directory of all goals of the project. None if there is none yet.
    fn goals_directory(&self) -> Result<Option<File>, HostError> {
        let subpath = self
            .goals
            .strip_prefix(&self.workspace)
            .map_err(|_| invalid())?;
        match open_beneath(self.anchor.as_fd(), subpath, OpenMode::read_only()) {
            Ok(directory) => {
                ensure_owned_directory(&directory).map_err(|_| invalid())?;
                Ok(Some(directory))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(invalid()),
        }
    }

    fn stores(self) -> Result<Stores, HostError> {
        let goals = self
            .goal
            .as_ref()
            .map(|root| FileGoalStore::open_existing(&root.path))
            .transpose()
            .map_err(|_| invalid())?;
        let plans = self
            .plan
            .as_ref()
            .map(|root| FilePlanStore::open_existing(&root.path, self.config.clone()))
            .transpose()
            .map_err(|_| invalid())?;
        Ok(Stores {
            goals,
            plans,
            roots: self,
        })
    }
}

pub(super) struct Stores {
    pub(super) goals: Option<FileGoalStore>,
    pub(super) plans: Option<FilePlanStore>,
    roots: Roots,
}

/// One goal store of the project, opened beside the released ones.
pub(super) struct Seat {
    pub(super) store: FileGoalStore,
    pub(super) goal: Goal,
    /// False after an interrupted write that left a gap in the revisions.
    pub(super) whole: bool,
    // The path of the store leads through this descriptor.
    _root: Root,
}

pub(super) enum Found {
    Empty,
    Held(Box<Seat>),
    /// Something is there that nobody may guess about.
    Unclear,
}

/// The own draft of a device.
pub(super) enum Own {
    /// None is open. `revision` is the one that the next draft builds on.
    Free {
        revision: u64,
        /// The last draft became the current goal.
        activated: bool,
    },
    Open(Box<Seat>),
    Unclear,
}

#[derive(Clone, Copy)]
pub(super) struct Records<'a> {
    pub(super) goal: Option<&'a Goal>,
    pub(super) plan: Option<(&'a Plan, PlanMeta)>,
}

impl Stores {
    // Approval and activation changes replace the catalog without advancing
    // the plan revision. A switch back to the old values must not resurrect
    // a proposal prepared under the earlier catalog.
    fn catalog_generation(&self) -> Result<Option<ContentDigest>, HostError> {
        let Some(plan) = &self.roots.plan else {
            return Ok(None);
        };
        let file = open_beneath(
            plan.directory.as_fd(),
            Path::new(harw_plan::catalog::PLAN_INDEX_FILE),
            OpenMode::read_only(),
        )?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        digest(&(
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.len(),
        ))
        .map(Some)
    }

    pub(super) fn with_goal<T>(&self, f: impl FnOnce(Option<&Goal>) -> T) -> Result<T, HostError> {
        match &self.goals {
            Some(store) => store
                .with_current_snapshot(|goal| f(Some(goal)))
                .map_err(|_| invalid()),
            None => Ok(f(None)),
        }
    }

    pub(super) fn with_plan<T>(
        &self,
        f: impl FnOnce(Option<(&Plan, PlanMeta)>) -> T,
    ) -> Result<T, HostError> {
        match &self.plans {
            Some(store) => store
                .with_current_snapshot(|plan, meta| f(Some((plan, meta))))
                .map_err(|_| invalid()),
            None => Ok(f(None)),
        }
    }

    pub(super) fn read<T>(&self, f: impl FnOnce(Records<'_>) -> T) -> Result<T, HostError> {
        self.with_goal(|goal| self.with_plan(|plan| f(Records { goal, plan })))?
    }

    /// Reads one goal store of the project by its directory name. An error
    /// means only that nobody can say it now.
    pub(super) fn seat(&self, name: &str) -> Result<Found, HostError> {
        let Some(directory) = self.roots.goals_directory()? else {
            return Ok(Found::Empty);
        };
        if entry_type_at(directory.as_fd(), Path::new(name))
            .map_err(|_| invalid())?
            .is_none()
        {
            return Ok(Found::Empty);
        }
        let path = self.roots.goals.join(name);
        let Ok(root) = Root::open(&self.roots.anchor, &self.roots.workspace, path) else {
            return Ok(Found::Unclear);
        };
        let store = match FileGoalStore::open_existing(&root.path) {
            Ok(store) => store,
            Err(PlanError::GoalNotFound) => return Ok(Found::Empty),
            Err(PlanError::StoreContended) => return Err(invalid()),
            Err(_) => return Ok(Found::Unclear),
        };
        let goal = match store.current() {
            Ok(goal) => goal,
            Err(PlanError::GoalNotFound) => return Ok(Found::Empty),
            Err(_) => return Ok(Found::Unclear),
        };
        let whole =
            match FileGoalStore::with_selected_snapshot(&root.path, goal.id.as_str(), |_| ()) {
                Ok(()) => true,
                Err(PlanError::StoreContended) => return Err(invalid()),
                Err(_) => false,
            };
        Ok(Found::Held(Box::new(Seat {
            store,
            goal,
            whole,
            _root: root,
        })))
    }

    /// Opens one goal store for a confirmed write and creates its directory if
    /// it is missing. The caller keeps the `Root` as long as the store.
    pub(super) fn provide(&self, name: &str) -> Result<(Root, FileGoalStore), HostError> {
        let roots = &self.roots;
        let goals = match roots.goals_directory()? {
            Some(goals) => goals,
            None => {
                let subpath = roots
                    .goals
                    .strip_prefix(&roots.workspace)
                    .map_err(|_| invalid())?;
                let (Some(parent), Some(entry)) = (subpath.parent(), subpath.file_name()) else {
                    return Err(invalid());
                };
                let parent = open_beneath(roots.anchor.as_fd(), parent, OpenMode::read_only())
                    .map_err(|_| invalid())?;
                if mkdir_at(parent.as_fd(), Path::new(entry), 0o700).map_err(|_| invalid())? {
                    parent.sync_all()?;
                }
                roots.goals_directory()?.ok_or_else(invalid)?
            }
        };
        if mkdir_at(goals.as_fd(), Path::new(name), 0o700).map_err(|_| invalid())? {
            goals.sync_all()?;
        }
        let root = Root::open(&roots.anchor, &roots.workspace, roots.goals.join(name))?;
        let store = FileGoalStore::new(&root.path).map_err(|_| invalid())?;
        Ok((root, store))
    }

    /// Where the own draft in the store `name` stands. `current` is the
    /// released current goal. Without one this reads only whether the draft is
    /// or was the current goal of the project.
    pub(super) fn own(
        &self,
        name: &str,
        tenant: &TenantId,
        current: Option<&Goal>,
    ) -> Result<Own, HostError> {
        let seat = match self.seat(name)? {
            Found::Empty => {
                return Ok(Own::Free {
                    revision: 0,
                    activated: false,
                });
            }
            Found::Unclear => return Ok(Own::Unclear),
            Found::Held(seat) => seat,
        };
        if !seat.whole || seat.goal.tenant.as_ref() != Some(tenant) {
            return Ok(Own::Unclear);
        }
        // After a crash between the publication and the closing step the draft
        // still says that it is one, but the current goal has its ID.
        let mut activated = seat.goal.status != GoalStatus::Draft
            || current.is_some_and(|goal| goal.id == seat.goal.id);
        if !activated && let Found::Held(other) = self.seat(crate::DEFAULT_GOAL_SPACE)? {
            // Once another goal follows, only the history names the draft.
            let events = other.store.history(None).map_err(|_| invalid())?;
            let published = events
                .iter()
                .filter(|event| {
                    matches!(&event.action, GoalAction::Set { goal } if goal.id == seat.goal.id)
                })
                .map(|event| event.revision)
                .max();
            activated = other.goal.id == seat.goal.id
                || published.is_some_and(|revision| revision <= other.goal.revision);
            // This publication stopped before its snapshot.
            if !activated && published.is_some() {
                return Ok(Own::Unclear);
            }
        }
        Ok(if activated {
            Own::Free {
                revision: seat.goal.revision,
                activated,
            }
        } else {
            Own::Open(seat)
        })
    }
}

fn goal_pin(goal: Option<&Goal>, tenant: &TenantId) -> Result<Option<ContentDigest>, HostError> {
    goal.map(|row| {
        if row.tenant.as_ref() != Some(tenant) || row.revision == 0 {
            return Err(invalid());
        }
        digest(row)
    })
    .transpose()
}

fn plan_pin(
    plan: Option<(&Plan, PlanMeta)>,
    tenant: &TenantId,
) -> Result<Option<ContentDigest>, HostError> {
    plan.map(|(row, meta)| {
        if row.tenant.as_ref() != Some(tenant)
            || meta.archived
            || row.revision.value() == 0
            || row.nodes.len() > usize::from(u16::MAX)
        {
            return Err(invalid());
        }
        digest(&(row, meta))
    })
    .transpose()
}

/// Digest of what a linked goal says. Work on the goal raises its revision
/// without changing this.
fn goal_text(goal: &Goal) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.link.goal/v1",
        &goal.statement,
        &goal.non_goals,
        &goal.acceptance_criteria,
        matches!(goal.status, GoalStatus::Abandoned | GoalStatus::Superseded),
    ))
}

/// The same for a task. Every other task of the plan stays out of it.
pub(super) fn task_text(task: &PlanNode) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.link.task/v1",
        &task.objective,
        &task.acceptance_criteria,
        matches!(
            task.status,
            PlanNodeStatus::Superseded | PlanNodeStatus::Invalidated
        ),
    ))
}

/// Revision and text digest of a linked goal or task. Only a task missing
/// from its own plan is gone. Another active goal or plan says nothing.
fn seen(records: Records<'_>, target: &Target) -> Result<(u64, ContentDigest), Standing> {
    match target {
        Target::Goal { id, .. } => {
            let goal = records
                .goal
                .filter(|goal| goal.id.as_str() == id)
                .ok_or(Standing::Unknown)?;
            let text = goal_text(goal).map_err(|_| Standing::Unknown)?;
            Ok((goal.revision, text))
        }
        Target::Task { plan, id, .. } => {
            let (plan, _) = records
                .plan
                .filter(|(row, _)| row.id.as_str() == plan)
                .ok_or(Standing::Unknown)?;
            let task = plan
                .nodes
                .iter()
                .find(|task| task.id.as_str() == id)
                .ok_or(Standing::Gone)?;
            let text = task_text(task).map_err(|_| Standing::Unknown)?;
            Ok((plan.revision.value(), text))
        }
        _ => Err(Standing::Unknown),
    }
}

impl Selection {
    /// Names the project of a link without its path.
    pub(in crate::personal_uia_workbench) fn project(
        &self,
        scope: ContentDigest,
    ) -> Result<ContentDigest, HostError> {
        digest(&("harw.personal-uia.link.project/v1", scope, &self.workspace))
    }

    /// For the preview on the owner device only.
    pub(in crate::personal_uia_workbench) fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Read the active goal and plan at their present revision. This serves
    /// the state of links and the search for an existing task, never a change.
    pub(super) fn observe<T>(
        &self,
        stores: &Stores,
        tenant: &TenantId,
        inspect: impl FnOnce(Records<'_>) -> T,
    ) -> Result<T, HostError> {
        stores.read(|records| {
            goal_pin(records.goal, tenant)?;
            plan_pin(records.plan, tenant)?;
            Ok(inspect(records))
        })?
    }

    /// Look up linked goals and tasks of this project, in the given order.
    pub(in crate::personal_uia_workbench) fn look(
        &self,
        home: &Path,
        profile: &str,
        tenant: &TenantId,
        targets: &[&Target],
    ) -> Result<Vec<Result<(u64, ContentDigest), Standing>>, HostError> {
        let stores = self.stores(home, profile)?;
        self.observe(&stores, tenant, |records| {
            targets.iter().map(|target| seen(records, target)).collect()
        })
    }

    /// The active goal, or the named task of the active plan, as a link
    /// target.
    pub(in crate::personal_uia_workbench) fn target(
        &self,
        home: &Path,
        profile: &str,
        tenant: &TenantId,
        scope: ContentDigest,
        task: Option<&str>,
    ) -> Result<Target, HostError> {
        let project = self.project(scope)?;
        let stores = self.stores(home, profile)?;
        self.observe(&stores, tenant, |records| match task {
            None => records.goal.map(|goal| Target::Goal {
                project,
                id: goal.id.as_str().to_owned(),
            }),
            Some(id) => records.plan.map(|(plan, _)| Target::Task {
                project,
                plan: plan.id.as_str().to_owned(),
                id: id.to_owned(),
            }),
        })?
        .ok_or_else(invalid)
    }

    pub(super) fn capture(
        owner: &Owner<'_>,
        cwd: &Path,
        goal: bool,
        plan: bool,
    ) -> Result<Self, HostError> {
        let workspace = harw_home::project::discover_project(cwd, &[])
            .map_err(|_| invalid())?
            .root;
        let roots = Roots::open(
            owner.home,
            owner.target.profile_name(),
            &workspace,
            goal,
            plan,
        )?;
        let tenant = &owner.record.instance.scope.tenant;
        let context = roots.context;
        let stores = roots.stores()?;
        stores.read(|records| {
            Ok(Self {
                workspace,
                context,
                goal: goal_pin(records.goal, tenant)?,
                plan: plan_pin(records.plan, tenant)?,
                catalog: stores.catalog_generation()?,
            })
        })?
    }

    /// The present plan of a project, and its goal if asked, as an approved
    /// review captures it.
    #[cfg(test)]
    pub(super) fn fixture(
        home: &Path,
        profile: &str,
        workspace: &Path,
        tenant: &TenantId,
        goal: bool,
    ) -> Result<Self, HostError> {
        let roots = Roots::open(home, profile, workspace, goal, true)?;
        let context = roots.context;
        let stores = roots.stores()?;
        stores.read(|records| {
            Ok(Self {
                workspace: workspace.to_owned(),
                context,
                goal: goal_pin(records.goal, tenant)?,
                plan: plan_pin(records.plan, tenant)?,
                catalog: stores.catalog_generation()?,
            })
        })?
    }

    pub(super) fn valid(&self) -> bool {
        self.workspace.is_absolute() && (self.goal.is_some() || self.plan.is_some())
    }

    pub(super) fn context_current(&self, home: &Path, profile: &str) -> bool {
        Roots::open(
            home,
            profile,
            &self.workspace,
            self.goal.is_some(),
            self.plan.is_some(),
        )
        .is_ok_and(|roots| roots.context == self.context)
    }

    pub(super) fn stores(&self, home: &Path, profile: &str) -> Result<Stores, HostError> {
        let roots = Roots::open(
            home,
            profile,
            &self.workspace,
            self.goal.is_some(),
            self.plan.is_some(),
        )?;
        if roots.context != self.context {
            return Err(invalid());
        }
        roots.stores()
    }

    pub(super) fn catalog_current(&self, stores: &Stores) -> bool {
        stores
            .catalog_generation()
            .is_ok_and(|value| value == self.catalog)
    }

    pub(super) fn matches(&self, stores: &Stores, records: Records<'_>, tenant: &TenantId) -> bool {
        self.catalog_current(stores)
            && goal_pin(records.goal, tenant).is_ok_and(|pin| pin == self.goal)
            && plan_pin(records.plan, tenant).is_ok_and(|pin| pin == self.plan)
    }

    pub(super) fn inspect<T>(
        &self,
        stores: &Stores,
        tenant: &TenantId,
        inspect: impl FnOnce(Records<'_>) -> T,
    ) -> Result<T, HostError> {
        stores.read(|records| {
            if !self.matches(stores, records, tenant) {
                return Err(invalid());
            }
            Ok(inspect(records))
        })?
    }

    pub(in crate::personal_uia_workbench) fn while_current<T>(
        &self,
        home: &Path,
        profile: &str,
        tenant: &TenantId,
        operation: impl FnOnce() -> T,
    ) -> Result<T, HostError> {
        let stores = self.stores(home, profile)?;
        self.inspect(&stores, tenant, |_| {
            if !self.context_current(home, profile) {
                return Err(invalid());
            }
            Ok(operation())
        })?
    }

    pub(super) fn live(&self, home: &Path, profile: &str, tenant: &TenantId) -> bool {
        self.while_current(home, profile, tenant, || ()).is_ok()
    }

    pub(super) fn preview(&self, owner: &Owner<'_>) -> Result<Value, HostError> {
        let stores = self.stores(owner.home, owner.target.profile_name())?;
        self.inspect(&stores,&owner.record.instance.scope.tenant,|records| {
            json!({
                "workspace":self.workspace,
                "goal":records.goal.map(|goal|json!({
                    "revision":goal.revision,"status":goal.status,"statement":view::display(&goal.statement).0,
                    "priority":goal.priority(),
                    "due_at":goal.due_at().map(|at| jiff::Timestamp::from_nanosecond(at.unix_timestamp_nanos()).unwrap_or(jiff::Timestamp::MAX)),
                    "criteria":goal.acceptance_criteria.iter().map(|row| view::display(&row.description).0).collect::<Vec<_>>(),
                    "depends_on":goal.depends_on().map(|id| view::display(id.as_str()).0).collect::<Vec<_>>(),
                })),
                "plan":records.plan.map(|(plan,meta)|json!({
                    "revision":plan.revision.value(),"approval":meta.approval,"statement":view::display(&plan.goal_statement).0,
                    "tasks":plan.nodes.iter().map(|task|json!({
                        "objective":view::display(&task.objective).0,"status":task.status,
                        "assigned":task.assignment.is_some(),
                    })).collect::<Vec<_>>(),
                })),
            })
        })
    }

    /// The own draft goal of a device, for the preview on this machine only.
    pub(super) fn own_draft(&self, owner: &Owner<'_>, name: &str) -> Result<Value, HostError> {
        let stores = self.stores(owner.home, owner.target.profile_name())?;
        let tenant = &owner.record.instance.scope.tenant;
        self.inspect(&stores, tenant, |records| {
            Ok(match stores.own(name, tenant, records.goal)? {
                Own::Free { activated, .. } => json!({
                    "state":if activated { "activated" } else { "empty" },"folder":name,
                }),
                Own::Unclear => json!({"state":"unclear","folder":name}),
                Own::Open(seat) => json!({
                    "state":"open","folder":name,"revision":seat.goal.revision,
                    "statement":view::display(&seat.goal.statement).0,
                }),
            })
        })?
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harw_plan::{PlanAction, PlanApproval, PlanId, PlanStore as _};

    use super::*;
    use crate::runtime_entry::memory_fixture::World;

    #[test]
    fn a_project_with_its_own_memory_is_never_selected() -> Result<(), Box<dyn std::error::Error>> {
        let world = World::new()?;
        let tenant = TenantId::try_from_str("fixture")?;
        let open = world.folder("open")?;
        let closed = world.isolated("canary-closed")?;
        for folder in [&open, &closed] {
            fs::create_dir_all(folder.join(".harw"))?;
            fs::write(
                folder.join(".harw/config.toml"),
                "[tools.plan]\nenabled = true\npersist = true\n",
            )?;
            let plans =
                FilePlanStore::new(folder.join(".harw/plans").join(crate::DEFAULT_PLAN_SPACE))?;
            let id = PlanId::new("plan");
            plans.create_for_tenant(
                id.clone(),
                "Fixture purpose".into(),
                Some(tenant.clone()),
                "human:fixture",
            )?;
            let node = harw_plan::testing::base_node("first");
            plans.apply(PlanAction::AddNode { node }, "human:fixture")?;
            plans.set_approval(&id, PlanApproval::Proposed, "human:fixture")?;
            harw_home::trust::trust_project(&world.home, folder)?;
        }
        let select =
            |folder: &Path| Selection::fixture(&world.home, "default", folder, &tenant, false);
        for damaged in [false, true] {
            if damaged {
                world.damage_registry()?;
            }
            assert!(select(&open)?.context_current(&world.home, "default"));
            let Err(error) = select(&closed) else {
                return Err("the project was not refused".into());
            };
            assert!(!error.to_string().contains("canary"));
        }
        // A stored choice does not outlive the change either.
        let stored = Selection {
            workspace: closed,
            ..select(&open)?
        };
        assert!(stored.stores(&world.home, "default").is_err());
        Ok(())
    }
}

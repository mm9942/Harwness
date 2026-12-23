//! Resolve only the requested project stores. Paths are derived locally and
//! anchored to descriptors. The board belongs to the explicitly selected
//! profile and can only be released to the local operator.

use harw_fsutil::{OpenMode, ensure_owned_directory, open_beneath, open_dir_nofollow};
use harw_plan::{
    FileGoalStore, FilePlanStore, Goal, GoalStatus, Plan, PlanId, PlanMeta, PlanNodeStatus,
    PlanToolConfig,
};
use harw_protocol::{
    PortError,
    plan_status::{GoalPhaseV1, GoalStatusV1, PlanStatusV1},
};
use harw_types::TenantId;
use std::{
    fs::{File, Metadata},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

use super::{Rows, Selection, alias, digest};

type Result<T> = std::result::Result<T, PortError>;
fn denied<E>(_: E) -> PortError {
    PortError::Revoked
}

pub(super) struct Directory(pub File);

pub(super) type Stamp = (u64, u64, i64, i64, u64);

pub(super) fn stamp(meta: &Metadata) -> Stamp {
    (
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.len(),
    )
}

impl Directory {
    fn open(root: &File, path: &Path) -> Result<Self> {
        let directory = open_beneath(root.as_fd(), path, OpenMode::read_only()).map_err(denied)?;
        ensure_owned_directory(&directory).map_err(denied)?;
        Ok(Self(directory))
    }

    pub(super) fn path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }

    pub(super) fn regular(&self, name: &Path) -> Result<File> {
        let file = open_beneath(self.0.as_fd(), name, OpenMode::read_only()).map_err(denied)?;
        let meta = file.metadata().map_err(denied)?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.mode() & 0o022 != 0
            || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(PortError::Revoked);
        }
        Ok(file)
    }

    pub(super) fn generation(&self) -> Result<Stamp> {
        Ok(stamp(&self.0.metadata().map_err(denied)?))
    }

    // Only the goal directory or one exact plan directory. Never enumerate
    // sibling plans. Bound metadata and the amount consumed by store readers.
    fn snapshots(&self) -> Result<String> {
        let mut files = Vec::new();
        let mut remaining = 64_u64 * 1024 * 1024;
        for entry in self.path().read_dir().map_err(denied)? {
            if files.len() >= 16_384 {
                return Err(PortError::Revoked);
            }
            let name = entry
                .map_err(denied)?
                .file_name()
                .into_string()
                .map_err(denied)?;
            let meta = self.regular(Path::new(&name))?.metadata().map_err(denied)?;
            remaining = remaining
                .checked_sub(meta.len())
                .ok_or(PortError::Revoked)?;
            files.push((name, stamp(&meta)));
        }
        files.sort_unstable();
        digest(&(self.generation()?, files))
    }

    fn plan_generation(&self, id: &PlanId) -> Result<String> {
        let index = self
            .regular(Path::new(harw_plan::catalog::PLAN_INDEX_FILE))?
            .metadata()
            .map_err(denied)?;
        if index.len() > 1024 * 1024 {
            return Err(PortError::Revoked);
        }
        let lock = self
            .regular(Path::new(".plan-store.lock"))?
            .metadata()
            .map_err(denied)?;
        let selected = Self::open(&self.0, &Path::new("plans").join(id.as_str()))?;
        digest(&(
            self.generation()?,
            stamp(&index),
            stamp(&lock),
            selected.snapshots()?,
        ))
    }
}

pub(super) struct Roots {
    pub context: String,
    config: PlanToolConfig,
    goal: Option<Directory>,
    plan: Option<(Directory, PlanId)>,
    pub board: Option<Directory>,
}

impl Roots {
    pub fn pin(
        home: &Path,
        profile: &str,
        workspace: &Path,
        selection: &Selection,
    ) -> Result<Self> {
        let anchor = File::from(open_dir_nofollow(workspace).map_err(denied)?);
        let workspace_id = anchor.metadata().map_err(denied)?;
        let project = harw_home::project::discover_project(workspace, &[]).map_err(denied)?;
        if project.root != workspace
            || workspace.canonicalize().map_err(denied)? != workspace
            || harw_home::active_profile_name(home) != profile
            || harw_home::trust::project_trust_status(home, workspace).map_err(denied)?
                != harw_home::trust::TrustStatus::Trusted
        {
            return Err(PortError::Revoked);
        }
        let trust = harw_home::trust::project_digest(workspace).map_err(denied)?;
        let layers = harw_home::paths::config_layers_report_at_profile(home, profile, workspace)
            .map_err(denied)?;
        if layers.untrusted_repo.is_some() {
            return Err(PortError::Revoked);
        }
        let configured = harw_config::discover_config(&layers.layers).map_err(denied)?;
        let config =
            crate::plan_tool_config_from_section(&configured.harness.tools.plan).map_err(denied)?;
        if (selection.goal.is_some() || selection.plan.is_some())
            && (!config.enabled || !config.persist)
        {
            return Err(PortError::Revoked);
        }
        // The plans of an isolated project are not in its folder, and its board
        // is not the one of the profile.
        let resolved = harw_home::ResolvedHomeContext::new(home, profile.to_owned(), project)
            .map_err(denied)?;
        if resolved.memory.state() != harw_home::ProjectMemoryState::Ordinary
            || resolved.memory.write_root().is_none()
        {
            return Err(PortError::Revoked);
        }
        let project_home = resolved.project_home;
        let open =
            |path: PathBuf| Directory::open(&anchor, path.strip_prefix(workspace).map_err(denied)?);
        let goal = selection
            .goal
            .as_ref()
            .map(|_| open(project_home.goals_dir().join(crate::DEFAULT_GOAL_SPACE)))
            .transpose()?;
        let plan = selection
            .plan
            .as_ref()
            .map(|id| -> Result<_> {
                let id = PlanId::parse(id).map_err(denied)?;
                Ok((
                    open(project_home.plans_dir().join(crate::DEFAULT_PLAN_SPACE))?,
                    id,
                ))
            })
            .transpose()?;
        let home_dir = File::from(open_dir_nofollow(home).map_err(denied)?);
        ensure_owned_directory(&home_dir).map_err(denied)?;
        let profile_path = harw_home::profile_dir(home, profile).map_err(denied)?;
        let profile_dir =
            Directory::open(&home_dir, profile_path.strip_prefix(home).map_err(denied)?)?;
        let profile_id = profile_dir.0.metadata().map_err(denied)?;
        let board = selection
            .board
            .as_deref()
            .map(|id| {
                let path = harw_home::knowledge_dir(&profile_path)
                    .join("kanban/boards")
                    .join(id);
                Directory::open(
                    &profile_dir.0,
                    path.strip_prefix(&profile_path).map_err(denied)?,
                )
            })
            .transpose()?;
        let context = digest(&(
            profile,
            profile_id.dev(),
            profile_id.ino(),
            workspace,
            workspace_id.dev(),
            workspace_id.ino(),
            trust,
            &config,
            goal.as_ref().map(Directory::snapshots).transpose()?,
            plan.as_ref()
                .map(|(root, id)| root.plan_generation(id))
                .transpose()?,
            board.as_ref().map(Directory::generation).transpose()?,
        ))?;
        Ok(Self {
            context,
            config,
            goal,
            plan,
            board,
        })
    }

    fn with_goal<T>(
        &self,
        id: Option<&str>,
        read: impl FnOnce(Option<&Goal>) -> Result<T>,
    ) -> Result<T> {
        match (&self.goal, id) {
            (Some(root), Some(id)) => {
                FileGoalStore::with_selected_snapshot(&root.path(), id, |goal| read(Some(goal)))
                    .map_err(denied)?
            }
            (None, None) => read(None),
            _ => Err(PortError::Revoked),
        }
    }

    fn with_plan<T>(&self, read: impl FnOnce(Option<(&Plan, PlanMeta)>) -> Result<T>) -> Result<T> {
        match &self.plan {
            Some((root, id)) => FilePlanStore::with_selected_snapshot(
                &root.path(),
                &self.config,
                id,
                |plan, meta| read(Some((plan, meta))),
            )
            .map_err(denied)?,
            None => read(None),
        }
    }

    pub fn with_rows<T>(
        &self,
        selection: &Selection,
        tenant: Option<&TenantId>,
        key: &[u8; 32],
        read: impl FnOnce(Rows) -> Result<T>,
    ) -> Result<T> {
        self.with_goal(selection.goal.as_deref(), |goal| {
            self.with_plan(|plan| {
                if goal.is_some_and(|g| g.tenant.as_ref() != tenant || g.revision == 0)
                    || plan.is_some_and(|(p, m)| {
                        p.tenant.as_ref() != tenant
                            || m.archived
                            || p.revision.value() == 0
                            || p.nodes.len() > usize::from(u16::MAX)
                    })
                {
                    return Err(PortError::Revoked);
                }
                if let (Some(goal), Some((plan, _))) = (goal, plan)
                    && (plan
                        .goal_id
                        .as_deref()
                        .is_some_and(|id| id != goal.id.as_str())
                        || goal.plan_id.as_ref().is_some_and(|id| id != &plan.id)
                        || goal.plan_revision.is_some_and(|rev| rev != plan.revision))
                {
                    return Err(PortError::Revoked);
                }
                let digest = digest(&(goal, plan))?;
                let goal = goal
                    .map(|row| -> Result<_> {
                        Ok(GoalStatusV1 {
                            id: alias(key, "goal", row.id.as_str())?,
                            revision: row.revision,
                            status: match row.status {
                                GoalStatus::Draft => GoalPhaseV1::Draft,
                                GoalStatus::Active => GoalPhaseV1::Active,
                                GoalStatus::Blocked => GoalPhaseV1::Blocked,
                                GoalStatus::Achieved => GoalPhaseV1::Achieved,
                                GoalStatus::Abandoned => GoalPhaseV1::Abandoned,
                                GoalStatus::Superseded => GoalPhaseV1::Superseded,
                            },
                        })
                    })
                    .transpose()?;
                let plan = plan
                    .map(|(row, _)| -> Result<_> {
                        let count = |status| {
                            u32::try_from(row.nodes.iter().filter(|n| n.status == status).count())
                                .map_err(denied)
                        };
                        Ok(PlanStatusV1 {
                            id: alias(key, "plan", row.id.as_str())?,
                            revision: row.revision.value(),
                            total: u32::try_from(row.nodes.len()).map_err(denied)?,
                            completed: count(PlanNodeStatus::Completed)?,
                            blocked: count(PlanNodeStatus::Blocked)?,
                        })
                    })
                    .transpose()?;
                read(Rows {
                    digest,
                    goal,
                    plan,
                    kanban: None,
                })
            })
        })
    }
}

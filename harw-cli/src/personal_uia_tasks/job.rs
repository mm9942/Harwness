//! The private goal, launch approval and job of one work request.

use std::{fs::File, path::PathBuf, sync::Arc};

use harw_authority::{Permission, SandboxSpec};
use harw_fsutil::{ensure_owned_directory, open_dir_nofollow};
use harw_job_runtime::StoredJob;
use harw_job_store::RecordStore;
use harw_operations::{OpContext, OpInput, Operation as _, ServiceMap};
use harw_ops::work_driver::{
    WorkDriverCaller, WorkDriverEnqueueOperation, WorkDriverLaunchFilter, WorkDriverLaunchScope,
    proposed_starts, require_prepared_launch,
};
use harw_plan::{
    Criterion, FileGoalStore, Goal, GoalAction, GoalId, GoalStatus, GoalStore, PlanError,
    PlanToolConfig, VerificationStep,
};
use harw_plan_bridge::offset_from_timestamp;
use harw_runtime::EntryKind;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_session_store::JobStore;
use harw_tui::WorkDriverLaunchPhase;
use harw_types::{ContentDigest, IngressSurface, SessionId, TurnId, WorkId};
use jiff::Timestamp;

use super::{RequestContent, TaskSpec, unavailable_workspace};
use crate::{
    chat_work_driver::{
        MESSAGE_GOALS, bind_personal_route, message_goal_root, personal_activity_route,
        personal_launcher,
    },
    personal_uia_capabilities::{DetachedOrigin, workspace_fingerprint},
    personal_uia_grant::Target,
    personal_uia_provision::private_child,
    runtime_entry::{local_principal, refuse_isolated, runtime_spec},
};

const GOAL_ACTOR: &str = "human:personal-uia-message";
/// The judge decides against the statement, since nothing here can be checked
/// by a command or an artifact.
const CRITERION: &str = "The requested result is complete and matches the goal statement.";
const REVIEW: &str = "Review the reported result against the goal statement.";

/// Checks, configuration and origin which must be read before any target lock.
pub(super) struct Prepared {
    path: PathBuf,
    workspace: ContentDigest,
    goal: String,
    session: SessionId,
    origin: DetachedOrigin,
    plan: PlanToolConfig,
    sandbox: SandboxSpec,
    runtime: tokio::runtime::Runtime,
}

/// The exact job which the current private goal allows.
pub(super) struct Proposal {
    pub(super) work: WorkId,
    ctx: OpContext,
    arguments: serde_json::Value,
}

impl Prepared {
    pub(super) fn new(
        target: &Target,
        content: &RequestContent,
        spec: &TaskSpec,
        request_id: &str,
    ) -> Result<Self, HostError> {
        let home = target.home();
        let path = spec.workspace.as_path();
        if path.canonicalize().ok().as_deref() != Some(path) {
            return Err(unavailable_workspace());
        }
        refuse_isolated(home, path, "Arbeit aus dem Assistenten-Chat")
            .map_err(|_| unavailable_workspace())?;
        let workspace = workspace_fingerprint(home, path).map_err(|_| unavailable_workspace())?;
        let launch = runtime_spec(
            EntryKind::Tui,
            home,
            path,
            local_principal(IngressSurface::Tui),
        );
        let (config, _) = harw_runtime::load_config(&launch).map_err(|_| unavailable_work())?;
        let plan = crate::plan_tool_config_from_section(&config.harness.tools.plan)
            .map_err(|_| unavailable_work())?;
        // The worker refuses a folder inside a project, so no job is written.
        let markers = config
            .harness
            .project_root_markers
            .as_deref()
            .unwrap_or(&[]);
        if !harw_home::project::discover_project(path, markers)
            .is_ok_and(|project| project.root == path)
        {
            return Err(unavailable_workspace());
        }
        let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, path)
            .map_err(|_| unavailable_workspace())?;
        if !plan.enabled
            || !plan.persist
            || !sandbox.permissions().contains(Permission::ExecuteProcess)
        {
            return Err(unavailable_work());
        }
        // Goal, session and job follow from the request alone, so a retry
        // finds what an interrupted attempt already wrote.
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.message-work/v1",
            content,
            workspace,
            request_id,
        ))
        .map_err(|_| unavailable_work())?;
        let key = ContentDigest::of(&bytes);
        let session = SessionId::try_from_str(format!("message-work-{key}"))
            .map_err(|_| unavailable_work())?;
        let origin = DetachedOrigin::for_message(home, path, target, session.clone())
            .map_err(|_| unavailable_work())?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            path: path.to_path_buf(),
            workspace,
            goal: format!("message-{key}"),
            session,
            origin,
            plan,
            sandbox,
            runtime,
        })
    }

    /// Identity and trust of the checked workspace.
    pub(super) fn workspace(&self) -> ContentDigest {
        self.workspace
    }

    /// Write the private goal once and derive its job. No job exists yet.
    pub(super) fn propose(
        &self,
        jobs: &Arc<JobStore>,
        objective: &str,
    ) -> Result<Proposal, HostError> {
        let goals: Arc<dyn GoalStore> = Arc::new(private_goal(jobs, &self.goal, objective)?);
        let route = serde_json::to_vec(&self.origin).map_err(|_| unavailable_work())?;
        let path = self.path.clone();
        // This runs under the locks of the target. The exact route bytes were
        // checked before, and the worker checks the link again.
        let filter: WorkDriverLaunchFilter = Arc::new(move |jobs, id| {
            personal_activity_route(jobs, &path, id).as_deref() == Some(route.as_slice())
        });
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(jobs));
        services.insert(goals);
        services.insert(local_principal(IngressSurface::Tui));
        services.insert(self.plan.clone());
        services.insert(Arc::new(WorkDriverCaller::for_uia(None)));
        services.insert(Arc::new(WorkDriverLaunchScope::new(
            self.sandbox.workspace().clone(),
            filter,
        )));
        let ctx = OpContext::new(
            self.session.clone(),
            TurnId::new(),
            self.sandbox.clone(),
            services,
        );
        let mut proposals = proposed_starts(&ctx).map_err(|_| refused_work())?;
        let Some(proposal) = proposals.pop().filter(|_| proposals.is_empty()) else {
            return Err(refused_work());
        };
        Ok(Proposal {
            work: proposal.id,
            ctx,
            arguments: proposal.arguments,
        })
    }

    /// Link the job to the assistant and approve exactly this launch. Every
    /// step accepts its own earlier result and nothing else.
    pub(super) fn approve(
        &self,
        target: &Target,
        directory: &File,
        record: &PersonalUiaRecord,
        work: &WorkId,
    ) -> Result<(), HostError> {
        let home = target.home();
        self.origin.record_message(directory, record, work)?;
        bind_personal_route(home, target.profile_name(), work, &self.origin)
            .map_err(|_| refused_work())?;
        personal_launcher(home, target.profile_name().to_owned(), &self.path)(
            work,
            WorkDriverLaunchPhase::Prepare,
        )
        .map_err(|_| refused_work())
    }

    /// Write the job. After an error the caller must read whether it exists.
    pub(super) fn enqueue(&self, proposal: Proposal) -> Result<(), HostError> {
        let Proposal {
            work,
            ctx,
            arguments,
        } = proposal;
        self.runtime
            .block_on(require_prepared_launch(
                work,
                WorkDriverEnqueueOperation.run(&ctx, OpInput::model_tool(arguments)),
            ))
            .map(drop)
            .map_err(|_| refused_work())
    }
}

/// Open the private goal store of one request and set its goal if it has none.
/// Setting it again would raise the revision and thereby name a second job.
fn private_goal(
    jobs: &JobStore,
    goal_id: &str,
    objective: &str,
) -> Result<FileGoalStore, HostError> {
    let root = message_goal_root(jobs, goal_id).ok_or_else(unreadable_goal)?;
    RecordStore::<StoredJob>::create_ambient(jobs.root()).map_err(|_| unreadable_goal())?;
    let parent = File::from(open_dir_nofollow(jobs.root())?);
    ensure_owned_directory(&parent)?;
    private_child(&private_child(&parent, MESSAGE_GOALS)?, goal_id)?;
    let store = FileGoalStore::new(&root).map_err(|_| unreadable_goal())?;
    match store.current() {
        Ok(goal)
            if goal.id.as_str() == goal_id
                && goal.statement == objective
                && goal.status == GoalStatus::Active
                && goal.plan_id.is_none() => {}
        Ok(_) => {
            return Err(HostError::Denied(
                "The goal of this work request changed.".into(),
            ));
        }
        Err(PlanError::GoalNotFound) => {
            let now = offset_from_timestamp(Timestamp::now());
            store
                .apply(
                    GoalAction::Set {
                        goal: Goal {
                            id: GoalId::new(goal_id),
                            revision: 1,
                            statement: objective.to_owned(),
                            non_goals: Vec::new(),
                            invariants: Vec::new(),
                            acceptance_criteria: vec![Criterion {
                                description: CRITERION.to_owned(),
                                verification: vec![VerificationStep::Manual {
                                    note: REVIEW.to_owned(),
                                }],
                            }],
                            constraints: Vec::new(),
                            open_questions: Vec::new(),
                            status: GoalStatus::Active,
                            plan_id: None,
                            plan_revision: None,
                            evidence: Vec::new(),
                            created_at: now,
                            updated_at: now,
                            tenant: None,
                        },
                    },
                    GOAL_ACTOR,
                )
                .map_err(|_| unreadable_goal())?;
        }
        Err(_) => return Err(unreadable_goal()),
    }
    Ok(store)
}

fn unavailable_work() -> HostError {
    HostError::Denied("This assistant has no approved model or setup for work here.".into())
}

fn refused_work() -> HostError {
    HostError::Driver("the work could not be admitted".into())
}

fn unreadable_goal() -> HostError {
    HostError::Storage("the private goal store is unavailable".into())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn a_retry_keeps_the_private_goal_and_its_revision() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(&temp.path().canonicalize()?);
        let goal = |seed: &[u8]| format!("message-{}", ContentDigest::of(seed));
        let id = goal(b"one");
        let first = private_goal(&jobs, &id, "Compare the offers")?.current()?;
        let again = private_goal(&jobs, &id, "Compare the offers")?.current()?;
        assert_eq!((first.revision, again.revision), (1, 1));
        assert_eq!(again.statement, "Compare the offers");
        assert!(private_goal(&jobs, &id, "Something else").is_err());

        let other = private_goal(&jobs, &goal(b"two"), "Something else")?.current()?;
        assert_eq!(other.revision, 1);
        assert!(private_goal(&jobs, "default", "Compare the offers").is_err());
        let root = message_goal_root(&jobs, &id).ok_or("goal root")?;
        for path in [root.as_path(), root.parent().ok_or("goal parent")?] {
            let mode = std::fs::metadata(path)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        Ok(())
    }

    #[test]
    fn a_linked_goal_directory_is_refused() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(&temp.path().canonicalize()?);
        let foreign = temp.path().join("foreign");
        std::fs::create_dir(&foreign)?;
        std::fs::create_dir(jobs.root())?;
        std::os::unix::fs::symlink(&foreign, jobs.root().join(MESSAGE_GOALS))?;
        let id = format!("message-{}", ContentDigest::of(b"one"));
        assert!(private_goal(&jobs, &id, "Compare the offers").is_err());
        assert_eq!(std::fs::read_dir(&foreign)?.count(), 0);
        Ok(())
    }
}

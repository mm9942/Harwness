//! Fence the coordinator's asynchronous handoff at the actual process start.
//! Every failure consumes the one-shot handoff. Recovery is observational.

use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_job_runtime::{
    Executor as JobExecutor, JobSpec, LinuxExecutor, RuntimeError,
    coordinator::{AttemptContext, AttemptRun, Probe, StartedAttempt},
};
use harw_ops::dod_assignment::{CurrentDodReadGrant, DodReadDuty};
use harw_session_host::HostError;
use time::OffsetDateTime;

use super::{
    Artifact, Evidence, Input, Result, Session, State, Status, input_for, now,
    require_delegate_owner,
};
use crate::personal_uia_defense::{
    Action, DodAssistantArgs, DodEvidenceAction, Frame, Target, custody, exact_incident,
    state::Pinned, with_locked,
};

pub(super) struct Executor {
    pub(super) linux: LinuxExecutor,
    pub(super) gate: Arc<OnceLock<Release>>,
    pub(super) platform: super::environment::PlatformFiles,
}

pub(super) struct Release {
    used: AtomicBool,
    target: Arc<Target>,
    home: PathBuf,
    args: DodAssistantArgs,
    expected: State,
    frame: Frame,
    artifact: Weak<Artifact>,
    input: Input,
    command: JobSpec,
}

impl Release {
    pub(super) fn new(
        session: &Session<'_>,
        expected: &State,
        frame: Frame,
        artifact: &Arc<Artifact>,
        input: &Input,
        command: JobSpec,
    ) -> Self {
        Self {
            used: AtomicBool::new(false),
            target: Arc::clone(&session.target),
            home: session.home.clone(),
            args: session.args.clone(),
            expected: expected.clone(),
            frame,
            artifact: Arc::downgrade(artifact),
            input: input.clone(),
            command,
        }
    }

    fn with_current<T>(
        &self,
        spec: &JobSpec,
        ctx: &AttemptContext,
        platform: &super::environment::PlatformFiles,
        start: impl FnOnce() -> T,
    ) -> Result<T> {
        if self.used.swap(true, Ordering::AcqRel)
            || spec != &self.command
            || ctx.output_files.is_some()
            || ctx.stdio_handoff.is_some()
            || !self.target.record().is_active()
            || self.target.profile_name() != harw_home::active_profile_name(&self.home)
            || !crate::personal_uia_lifecycle::hosted_here(&self.home, self.target.record())
        {
            return Err(HostError::Revoked);
        }
        let action = &self.args.action;
        let (Action::Analyze { occurrence, .. }
        | Action::Evidence {
            action: DodEvidenceAction::Examine { occurrence, .. },
        }) = action
        else {
            return Err(HostError::Revoked);
        };
        let artifact = self.artifact.upgrade().ok_or(HostError::Revoked)?;
        if ctx.workspace_root != artifact.directory.join("input") {
            return Err(HostError::Revoked);
        }
        with_locked(&self.target, &self.args.rule, |locked| {
            if locked.current != self.expected {
                return Err(HostError::Revoked);
            }
            // Catalog/custody locks are shared with assignment writers.
            // Keep the assignment's own shared lock through Linux start.
            let pin = Pinned::hold(locked.remote, locked.principal.slot()?, locked.current)?;
            let assignment = pin.state.current(&locked.principal)?;
            let grant = custody::entitled(assignment, &locked.principal, action, now())?;
            let execution = assignment.execution.as_ref().ok_or(HostError::Revoked)?;
            if execution.grant != grant.revision
                || !matches!(&execution.status, Status::Submitted { job, attempt }
                    if job == &ctx.job_id && attempt == &ctx.attempt_id)
                || !assignment.covers_rule(&self.args.rule)
            {
                return Err(HostError::Revoked);
            }

            // Re-read the exact occurrence from the original directory pin.
            // A rotation, gap or replacement must not silently switch inputs.
            let policy = assignment.policy_for(DodReadDuty::Orient, &self.args.rule)?;
            let observation = policy
                .read_incident(
                    exact_incident(occurrence)?,
                    self.frame.source.verified_export(),
                    OffsetDateTime::now_utc,
                    |scope| {
                        self.frame.revalidate(&assignment.source).ok()?;
                        Some(CurrentDodReadGrant {
                            scope: scope.clone(),
                            export_identity: assignment.source.identity,
                            expires_at: OffsetDateTime::from_unix_timestamp(grant.expires_unix)
                                .ok()?,
                        })
                    },
                )
                .map_err(|_| HostError::Revoked)?;
            let evidence = Evidence::project(&self.frame, observation)?;
            let input = input_for(action, locked.remote, &locked.principal, &evidence)?;
            if input != self.input || evidence.record != execution.record {
                return Err(HostError::Revoked);
            }
            require_delegate_owner(self.target.remote_dir(), self.target.member())?;
            artifact.verify(&self.input)?;
            platform.verify()?;
            self.frame.revalidate(&assignment.source)?;
            pin.confirm(locked.remote)?;
            custody::entitled(assignment, &locked.principal, action, now())?;
            let started = start();
            drop(pin);
            Ok(started)
        })
    }
}

fn closed() -> RuntimeError {
    RuntimeError::Sandbox {
        detail: "the confirmed analysis source, job or authorization is no longer current".into(),
    }
}

impl JobExecutor for Executor {
    type Identity = <LinuxExecutor as JobExecutor>::Identity;

    fn start(
        &self,
        spec: &JobSpec,
        ctx: &AttemptContext,
    ) -> std::result::Result<StartedAttempt<Self::Identity>, RuntimeError> {
        self.gate
            .get()
            .ok_or_else(closed)?
            .with_current(spec, ctx, &self.platform, || self.linux.start(spec, ctx))
            .map_err(|_| closed())?
    }

    fn probe(&self, identity: &Self::Identity) -> std::result::Result<Probe, RuntimeError> {
        self.linux.probe(identity)
    }

    fn reattach(
        &self,
        _identity: &Self::Identity,
        _ctx: &AttemptContext,
    ) -> std::result::Result<AttemptRun, RuntimeError> {
        Err(closed())
    }

    fn finished(&self, ctx: &AttemptContext) {
        self.linux.finished(ctx);
    }
}

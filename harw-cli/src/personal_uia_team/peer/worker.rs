//! The detached process that performs one admitted analysis or review. It has
//! no tools, and its single model call is never repeated. As in
//! `contribution.rs`, no lock is held while it waits for the owner budget or
//! for the model.
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_config::ResolvedConfig;
use harw_core::{
    ModelProvider, ModelRequest,
    cancel::{CancelReason, CancelToken},
};
use harw_job_runtime::JobState;
use harw_job_store::StoreError;
use harw_plan_bridge::team_contribution::{ContributionResult, TeamError, TeamResult};
use harw_protocol::{internal_probe::peer_work::Ticket, uia::AssistantInstanceId};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp};

use super::super::{EvidenceDirectory, Target, contribution, with_retry};
use super::{
    Side,
    authority::{Owner, with_owner},
    grant::Grant,
    jobs,
    journal::Journal,
    work::{self, Claimed},
};
use crate::{personal_uia_budget, personal_uia_cycle::execution::approved_config};

const CHECK: Duration = Duration::from_secs(10);
/// Bounds how long one admission check waits for a short local lock.
const ADMISSION_ATTEMPTS: u32 = 20;
const ADMISSION_PAUSE: Duration = Duration::from_millis(100);
const COMMIT_ATTEMPTS: u32 = 40;

/// Names only the assistant and the work ID, never any content. `action` is a
/// hidden subcommand of `peer`.
pub(super) fn peer_command(
    action: &str,
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: &AssistantInstanceId,
    work: &WorkId,
) -> std::io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--home")
        .arg(home)
        .args(["--profile", profile, "uia", "team", "--device"])
        .arg(device.as_str())
        .args(["peer", action])
        // Both may begin with a hyphen.
        .arg(format!("--instance={}", instance.as_str()))
        .arg(format!("--work-id={}", work.as_str()))
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    harw_job_runtime::detached::detach_command(&mut command);
    Ok(command)
}

/// Start a detached process and leave it. False if it did not start.
pub(super) fn detach(command: std::io::Result<Command>) -> bool {
    let Ok(mut child) = command.and_then(|mut command| command.spawn()) else {
        return false;
    };
    // The process outlives this one. Reap it only while this one lives.
    let _ = std::thread::Builder::new()
        .name("harw-peer-contribution-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    true
}

/// Start the worker of an admitted job. It checks everything again, so a
/// needless start has no effect. If this fails, the job stays admitted and
/// the next request starts it.
pub(super) fn launch(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: &AssistantInstanceId,
    work: &WorkId,
) -> bool {
    let started = detach(peer_command("work", home, profile, device, instance, work));
    if !started {
        tracing::warn!("peer contribution worker did not start");
    }
    started
}

/// Perform one admitted job. Work that cannot start yet, or that has started
/// before, is left as it is.
pub(super) fn run(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: &AssistantInstanceId,
    work: &WorkId,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(home, device, Some(instance.as_str())))?;
    if target.profile_name() != profile {
        return Err("The local gateway profile changed.".into());
    }
    let (grant, store, job) = with_retry(COMMIT_ATTEMPTS, || {
        with_owner(home, &target, None, false, false, |owner, journal| {
            let row = journal.for_work(work)?;
            if row.side != Side::Recipient || row.grant.work().is_none() {
                return Err(TeamError::Conflict);
            }
            owner.check(row, true)?;
            let store = JobStore::new(&journal.root);
            let job = jobs::latest(&store, row)?;
            Ok((row.grant.clone(), store, job))
        })
    })
    .map_err(|error| error.to_string())?;
    let Some(mut job) = job.filter(|job| job.job.state == JobState::Ready) else {
        return Ok(());
    };
    let attempt = Arc::new(Attempt {
        home: home.to_owned(),
        ticket: grant.ticket().map_err(|error| error.to_string())?,
        target,
        grant,
        store,
    });
    let deadline = attempt
        .grant
        .work()
        .ok_or("This is no model work.")?
        .deadline;
    // The wait for the budget is not part of the approved run time.
    job.submitted_at = Timestamp::now();
    let permit = personal_uia_budget::admit(
        attempt.target.remote_dir(),
        &attempt.target.record().instance,
        &attempt.store,
        &job,
        || {
            let ready = attempt
                .store
                .get(work)
                .is_ok_and(|job| job.job.state == JobState::Ready);
            (ready && Timestamp::now() < deadline)
                .then_some(())
                .ok_or_else(|| "The contribution can no longer start.".to_owned())
        },
    )?;
    let done = attempt.perform(&runtime);
    // The job record decides, also if the work never started.
    if let Some(permit) = permit {
        permit.settle(&attempt.store);
    }
    done.map_err(|error| error.to_string())
}

struct Attempt {
    home: PathBuf,
    target: Target,
    grant: Grant,
    ticket: Ticket,
    store: JobStore,
}

/// Everything that was fixed at the start.
struct Started {
    claimed: Claimed,
    config: ResolvedConfig,
    /// Commits to the model destination that was approved at the start.
    destination: ContentDigest,
    evidence: File,
}

/// What became of the model call.
struct Called {
    result: Option<ContributionResult>,
    tokens: Option<u64>,
}

impl Attempt {
    /// `administration` only allows to record a failure, see [`with_owner`].
    fn with_row<T>(
        &self,
        administration: bool,
        operation: impl FnOnce(&Owner<'_>, &mut Journal, usize) -> TeamResult<T>,
    ) -> TeamResult<T> {
        with_owner(
            &self.home,
            &self.target,
            None,
            false,
            administration,
            |owner, journal| {
                let index = journal.index(&self.ticket, Side::Recipient)?;
                if journal.entry(index)?.grant != self.grant {
                    return Err(TeamError::Conflict);
                }
                operation(owner, journal, index)
            },
        )
    }

    /// The approved configuration of this assistant's model. Only called while
    /// [`with_owner`] holds the membership and catalog guards.
    fn destination(&self) -> TeamResult<(ResolvedConfig, ContentDigest)> {
        let route = self
            .target
            .record()
            .model_route
            .as_ref()
            .ok_or(TeamError::Conflict)?;
        approved_config(&self.home, &self.target, route).map_err(|_| TeamError::Denied)
    }

    fn perform(self: &Arc<Self>, runtime: &tokio::runtime::Runtime) -> TeamResult<()> {
        let Some(started) = self.begin()? else {
            return Ok(());
        };
        let clock = Instant::now();
        // From here on the work is never started again. No lock is held.
        let called = match self.prepare(&started) {
            Some((provider, request)) => {
                match runtime.block_on(self.call(provider, request, &started.claimed)) {
                    Some(called) => called,
                    None => {
                        tracing::warn!("peer contribution lost its lease and was dropped");
                        return Ok(());
                    }
                }
            }
            // No request was sent.
            None => Called {
                result: None,
                tokens: Some(0),
            },
        };
        let elapsed = clock.elapsed();
        let wall_secs = elapsed
            .as_secs()
            .saturating_add(u64::from(elapsed.subsec_nanos() > 0));
        self.commit(&started.claimed, &called, wall_secs)
    }

    /// None if there is nothing to start, or if new work is paused.
    fn begin(&self) -> TeamResult<Option<Started>> {
        with_retry(COMMIT_ATTEMPTS, || {
            self.with_row(false, |owner, journal, index| {
                owner.check(journal.entry(index)?, true)?;
                // Waiting would not end a pause.
                if owner.paused() {
                    return Ok(None);
                }
                let (config, destination) = self.destination()?;
                let evidence = journal.evidence(index, false)?;
                let current = || owner.permits(&self.grant, Side::Recipient, true);
                let claimed = work::begin(journal, index, &current)?;
                Ok(claimed.map(|claimed| Started {
                    claimed,
                    config,
                    destination,
                    evidence,
                }))
            })
        })
    }

    fn prepare(
        self: &Arc<Self>,
        started: &Started,
    ) -> Option<(Arc<dyn ModelProvider>, ModelRequest)> {
        let evidence = EvidenceDirectory::new(&started.evidence).ok()?;
        let request = contribution::prompt(&self.grant.request, &evidence)
            .ok()?
            .request();
        let route = self.target.record().model_route.as_ref()?;
        let resolver = crate::secret_store::open_personal_uia_secret_resolver(
            &self.home,
            &started.config,
            &route.provider,
        )
        .ok()?;
        let admission = {
            let attempt = Arc::clone(self);
            let claimed = started.claimed.clone();
            let destination = started.destination;
            Arc::new(move || attempt.admitted(&claimed, destination))
        };
        let provider = harw_runtime::model::build_personal_work_model(
            &self.home,
            &started.config,
            &route.provider,
            &route.model,
            resolver
                .as_ref()
                .map(|value| value as &dyn harw_runtime::SecretResolver),
            admission,
        )
        .ok()?;
        Some((provider, request))
    }

    /// Checked before the request is sent and again before its reply is used.
    /// The grant, assistant, lease and model destination must hold.
    fn admitted(&self, claimed: &Claimed, destination: ContentDigest) -> bool {
        for attempt in 0..ADMISSION_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(ADMISSION_PAUSE);
            }
            let checked = self.with_row(false, |owner, journal, index| {
                owner.check(journal.entry(index)?, false)?;
                if !work::live(&self.store, claimed) {
                    return Err(TeamError::Job);
                }
                let (_, current) = self.destination()?;
                (current == destination)
                    .then_some(())
                    .ok_or(TeamError::Conflict)
            });
            match checked {
                Ok(()) => return true,
                // Another process may hold a lock for a moment.
                Err(TeamError::Denied | TeamError::Storage(StoreError::Contended { .. })) => {}
                Err(_) => return false,
            }
        }
        false
    }

    /// The single call. None if the lease was lost, for example because the
    /// work was stopped. Then nothing may be recorded any more.
    async fn call(
        self: &Arc<Self>,
        provider: Arc<dyn ModelProvider>,
        request: ModelRequest,
        claimed: &Claimed,
    ) -> Option<Called> {
        let spec = self.grant.work()?;
        // The deadline is never later than the end of the grant.
        let end = claimed
            .started()
            .checked_add(SignedDuration::from_secs(i64::from(spec.wall_secs.get())))
            .map_or(spec.deadline, |end| end.min(spec.deadline));
        let left = Duration::try_from(end.duration_since(Timestamp::now())).unwrap_or_default();
        let cancel = CancelToken::new();
        let mut reply = std::pin::pin!(provider.respond(request.with_cancel_token(cancel.clone())));
        let mut limit = std::pin::pin!(tokio::time::sleep(left));
        let mut check = tokio::time::interval(CHECK);
        // The first tick is immediate, and the lease is still new.
        check.tick().await;
        loop {
            tokio::select! {
                reply = &mut reply => {
                    // An error does not tell whether tokens were used.
                    return Some(reply.map_or(
                        Called { result: None, tokens: None },
                        |reply| Called {
                            result: contribution::accepted(spec, &reply),
                            tokens: contribution::measured(&reply.usage),
                        },
                    ));
                }
                () = &mut limit => {
                    cancel.cancel(CancelReason::Budget);
                    return Some(Called { result: None, tokens: None });
                }
                _ = check.tick() => {
                    let attempt = Arc::clone(self);
                    let claimed = claimed.clone();
                    let live = tokio::task::spawn_blocking(move || {
                        work::live(&attempt.store, &claimed)
                    })
                    .await;
                    if !matches!(live, Ok(true)) {
                        cancel.cancel(CancelReason::LeaseLost);
                        return None;
                    }
                }
            }
        }
    }

    /// Store the one outcome. If the authority for a result has ended, only
    /// the failure is recorded, so that the work does not stay uncertain.
    fn commit(&self, claimed: &Claimed, called: &Called, wall_secs: u64) -> TeamResult<()> {
        let finished = with_retry(COMMIT_ATTEMPTS, || {
            self.with_row(false, |owner, journal, index| {
                owner.check(journal.entry(index)?, false)?;
                let current = || owner.permits(&self.grant, Side::Recipient, false);
                let result = called.result.clone();
                work::settle(
                    journal,
                    index,
                    claimed,
                    result,
                    called.tokens,
                    wall_secs,
                    &current,
                )
            })
        });
        if finished.is_ok() {
            return Ok(());
        }
        with_retry(COMMIT_ATTEMPTS, || {
            self.with_row(true, |owner, journal, index| {
                if owner.epoch < journal.entry(index)?.authorized_epoch {
                    return Err(TeamError::Denied);
                }
                let current = || owner.live();
                work::settle(
                    journal,
                    index,
                    claimed,
                    None,
                    called.tokens,
                    wall_secs,
                    &current,
                )
            })
        })
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worker_is_named_by_opaque_ids_only() -> Result<(), Box<dyn std::error::Error>> {
        let command = peer_command(
            "work",
            Path::new("/home/owner"),
            "default",
            &DeviceId::from_str("owner-device"),
            &AssistantInstanceId::parse("second")?,
            &WorkId::from_str("idem-work"),
        )?;
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            [
                "--home",
                "/home/owner",
                "--profile",
                "default",
                "uia",
                "team",
                "--device",
                "owner-device",
                "peer",
                "work",
                "--instance=second",
                "--work-id=idem-work",
            ]
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/home/owner")));
        Ok(())
    }
}

//! Bounded due pass shared by gateway supervision and the Owner CLI.
//! Only the network request leaves the short authority transaction.
//! Recovery proceeds by the original job, then the original inbox event.

use std::{
    fs::File,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_knowledge::workbench::{
    assistant::Notebook,
    topic::{HypothesisUpdate, TopicState},
};
use harw_memory::routing::federation::WorkRecordRef;
use harw_ops::workbench::agenda::{
    Action, Binding, Delta, Entry, Gap, MAX_ACTIVE, Notification, Observation, Parked,
    ResearchProgress, ResearchRun, ResearchStep, Run, Status, StepCharge, StepKind, StepSlot,
    WakeSource,
};
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantInstanceRef, AssistantNoticeKind, AssistantNoticeSource,
};
use harw_session_host::{
    HostError, SessionHost,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_session_store::JobStore;
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp};

use crate::{
    personal_uia_budget::{CheckBudget, Permit, reserve_check, reserve_wake},
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_metrics::{self, Queue},
    personal_uia_outreach::{
        enqueue_reminder,
        notices::{self, Writer},
    },
    personal_uia_policy::{
        self, Bound, Budget, Decision, Demand, EffectivePolicy, Expiry, Refusal, Reservation,
        Usage, Want,
    },
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

use super::{
    Mount, Owner, Session, diagnosis, digest,
    jobs::{self, Attempt, Receipt, SetupCheck, Step},
    research::{
        Started,
        pipeline::{self, Call, Next, Reach},
        records_stand,
    },
    scheduling,
    store::{due_devices, survey_source},
    unavailable, wake, with_owner,
};

const SWEEP_ERROR: &str = "Ein geplanter Notizbuchvorgang konnte nicht geprüft werden.";
/// Retry window of one recurring reminder or wake. The inbox keeps every event until
/// its retries are over, so the expiry of a long series would fill it.
const RECURRING_RETRY: SignedDuration = SignedDuration::from_hours(7 * 24);
/// Reserved wall time of one check, equal to the job budgets in `jobs.rs`.
const RESEARCH_WALL: Duration = Duration::from_secs(45);
const SETUP_WALL: Duration = Duration::from_secs(90);
/// A topic research ends with what it has once no step succeeded for so long.
/// This bounds one run and no permission.
const RUN_LIMIT: SignedDuration = SignedDuration::from_hours(24);
/// A pause holds a requested reminder no longer than until this close to its
/// end. Then it still reaches the pull-only inbox instead of expiring.
const LAST_CHANCE: SignedDuration = SignedDuration::from_hours(1);
/// Retention removes a settled check at the earliest after this time, so the
/// same reviewed command cannot revive it.
const SETTLED_AFTER: SignedDuration = SignedDuration::from_hours(48);
/// How long the end of an alert pass waits for its connections.
const ALERT_SHUTDOWN: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Routes {
    due: Vec<(AssistantInstanceRef, Vec<DeviceId>)>,
    /// Instances whose owner switched on alerts about one session.
    alerts: Vec<(AssistantInstanceRef, DeviceId)>,
    failed: bool,
}

fn routes(remote_dir: &Path, mounted: &[AssistantInstanceRef]) -> Result<Routes, HostError> {
    let remote = open_private(remote_dir)?;
    let index = load_profile(&remote)?;
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    ensure_owned_directory(&state)?;
    let now = Timestamp::now();
    let mut routes = Routes::default();
    for instance in mounted {
        let Some(slot) = index.slot(&instance.key) else {
            continue;
        };
        // Keep shared profile errors fatal. A damaged notebook can only
        // withhold its own work, even if it is the first mounted instance.
        let Ok(dir) = slot.open_root(&state, &instance.key) else {
            routes.failed = true;
            continue;
        };
        match due_devices(&dir, now) {
            Ok(devices) if !devices.is_empty() => routes.due.push((instance.clone(), devices)),
            Ok(_) => {}
            Err(_) => routes.failed = true,
        }
        match diagnosis::armed(&dir, now) {
            Ok(Some(device)) => routes.alerts.push((instance.clone(), device)),
            Ok(None) => {}
            Err(_) => routes.failed = true,
        }
    }
    Ok(routes)
}

/// Resolves once the gateway shuts down.
async fn ended(host: &SessionHost) {
    while !host.is_draining() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// One pass of the optional alerts. An investigation stays on one thread, so
/// the pass has a runtime of its own. A shutdown drops it. What it started
/// then has an unknown outcome and is not repeated. True is a failure.
fn alert_pass(
    home: &Path,
    remote: &Path,
    host: &SessionHost,
    instance: &AssistantInstanceRef,
    device: &DeviceId,
) -> bool {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return true;
    };
    let failed = runtime.block_on(async {
        let watch = async {
            let instance_id = Some(instance.key.instance_id.as_str());
            let Ok(target) = Target::open(home, device, instance_id).await else {
                // Revoked memberships cannot be used to inspect private data.
                return false;
            };
            let mount = Mount { remote, instance };
            !matches!(
                diagnosis::watch(home, &target, mount, host).await,
                Ok(()) | Err(HostError::Revoked | HostError::Busy(_) | HostError::Denied(_))
            )
        };
        tokio::select! {
            biased;
            () = ended(host) => false,
            failed = watch => failed,
        }
    });
    runtime.shutdown_timeout(ALERT_SHUTDOWN);
    failed
}

/// Called by the gateway only for currently mounted local instances.
/// No global scan, no loop per schedule, no model initialization or wake
/// when no routing prefix is due. An unavailable device cannot authorize a
/// replacement device with the same label. Only an instance with confirmed
/// alerts also looks at its one allowed session.
pub(crate) async fn tick(
    home: &Path,
    remote_dir: &Path,
    host: &Arc<SessionHost>,
    instances: &[AssistantInstanceRef],
) -> Result<(), String> {
    if instances.is_empty() {
        return Ok(());
    }
    let Routes {
        due,
        alerts,
        mut failed,
    } = routes(remote_dir, instances).map_err(|_| SWEEP_ERROR)?;
    let mut passes = tokio::task::JoinSet::new();
    for (instance, device) in alerts {
        let home = home.to_path_buf();
        let remote = remote_dir.to_path_buf();
        let host = Arc::clone(host);
        passes.spawn_blocking(move || alert_pass(&home, &remote, &host, &instance, &device));
    }
    for (instance, devices) in due {
        let home = home.to_path_buf();
        let remote = remote_dir.to_path_buf();
        passes.spawn(async move {
            let mount = Mount {
                remote: &remote,
                instance: &instance,
            };
            let mut failed = false;
            for device in devices {
                let Ok(target) =
                    Target::open(&home, &device, Some(instance.key.instance_id.as_str())).await
                else {
                    // Revoked memberships cannot be used to inspect private data.
                    continue;
                };
                match run_due(&home, &target, Some(mount), None).await {
                    Ok(_) | Err(HostError::Revoked | HostError::Busy(_)) => {}
                    Err(_) => failed = true,
                }
            }
            failed
        });
    }
    while let Some(done) = passes.join_next().await {
        failed |= !matches!(done, Ok(false));
    }
    if failed {
        Err(SWEEP_ERROR.to_owned())
    } else {
        Ok(())
    }
}

enum Advance {
    /// The reservations are settled once the result is recorded.
    Fetch(Attempt, Started, Charge),
    /// One model call, with everything it may use.
    Think(Attempt, Box<wake::Material>, Charge),
    /// One step of a topic research, either a web request or a model call.
    Research(Attempt, Box<Call>, Charge),
    /// The further checks of a setup schedule, made without the notebook guards.
    Setup(Attempt, Box<SetupCheck>, Charge),
    Done(Option<Run>),
}

/// Reservations of one check in the shared pool and in its own policy.
struct Charge {
    pool: Option<Box<Permit>>,
    policy: Option<Box<Reservation>>,
    web_requests: u64,
    /// Only for a model call. None is unknown and keeps the reservation.
    model_calls: Option<u64>,
    tokens: Option<u64>,
    thinks: bool,
    /// Zero for the further steps of a topic research.
    wakes: u64,
    started: Instant,
}

impl Charge {
    fn new(web_requests: u64) -> Self {
        Self {
            pool: None,
            policy: None,
            web_requests,
            model_calls: None,
            tokens: None,
            thinks: false,
            wakes: 1,
            started: Instant::now(),
        }
    }

    /// Nothing is sent until the answer says otherwise.
    fn wake() -> Self {
        Self {
            model_calls: Some(0),
            tokens: Some(0),
            thinks: true,
            ..Self::new(0)
        }
    }

    /// Only for a check which was never attempted.
    fn release(self) {
        if let Some(pool) = self.pool {
            pool.release();
        }
        if let Some(policy) = self.policy {
            policy.release();
        }
    }

    fn usage(&self) -> Usage {
        Usage {
            model_calls: self.model_calls,
            tokens: self.tokens,
            // Only a wake without a request is known to cost nothing.
            cost_micro_usd: (self.thinks && self.model_calls == Some(0)).then_some(0),
            wall_seconds: Some(whole_seconds(self.started.elapsed())),
            web_requests: Some(self.web_requests),
            wakes: Some(self.wakes),
        }
    }

    /// The attempt is over, recorded or not.
    fn settle_check(self) {
        let used = self.usage();
        if let Some(pool) = self.pool {
            if self.thinks {
                pool.settle_wake(self.tokens);
            } else {
                pool.settle_check();
            }
        }
        if let Some(policy) = self.policy {
            policy.settle(used);
        }
    }
}

/// Rounded up.
fn whole_seconds(time: Duration) -> u64 {
    time.as_secs()
        .saturating_add(u64::from(time.subsec_nanos() > 0))
}

/// A manual pass cannot force an early occurrence, enlarge a budget or skip
/// review. A requested additional run is stored as due by its own command and
/// then only passes through here like every other one. Process reminder
/// publications first and at most one network check or wake per pass. The
/// notebook transaction protects against competing callers.
pub(super) async fn run_due(
    home: &Path,
    target: &Target,
    mount: Option<Mount<'_>>,
    selected: Option<&WorkId>,
) -> Result<Vec<Run>, HostError> {
    let ids = with_owner(home, target, mount, |owner, session| {
        let binding = owner.enrollment(session)?;
        let now = Timestamp::now();
        if let Some(id) = selected {
            authorized(owner, session, &binding, id)?;
        }
        let mut ids = session
            .state
            .agenda
            .entries
            .iter()
            .filter(|row| row.binding == binding && selected.is_none_or(|id| &row.plan.id == id))
            .filter_map(|row| {
                let wake = row.wake()?;
                let slow = row.plan.research()
                    || row.plan.thinks()
                    || row.plan.surveys()
                    || row.plan.extended_setup();
                (wake <= now).then(|| (slow, wake, row.plan.id.clone()))
            })
            .collect::<Vec<_>>();
        ids.sort_by_key(|(slow, at, _)| (*slow, *at));
        Ok(ids)
    })?;
    let mut results = Vec::new();
    let mut slow_started = false;
    let mut error = None;
    for (slow, _, id) in ids.into_iter().take(MAX_ACTIVE) {
        if slow && slow_started {
            continue;
        }
        let advance = with_owner(home, target, mount, |owner, session| {
            begin(owner, session, &id)
        });
        let result = match advance {
            Ok(Advance::Done(result)) => Ok(result),
            Ok(Advance::Fetch(attempt, request, charge)) => {
                slow_started = true;
                let observation = request.observe().await;
                let result = with_owner(home, target, mount, |owner, session| {
                    let binding = owner.enrollment(session)?;
                    super::links::refresh(owner, session)?;
                    let row = authorized(owner, session, &binding, &id)?;
                    if !row.source_live(&session.state.notes) {
                        return Err(HostError::Revoked);
                    }
                    if !row.plan.research() {
                        return Err(HostError::Revoked);
                    }
                    let deadline = row.plan.expires_at;
                    let receipt = jobs::complete(owner, row, &attempt, observation)?;
                    record(owner, session, &id, receipt, deadline).map(Some)
                });
                charge.settle_check();
                result
            }
            Ok(Advance::Setup(attempt, check, charge)) => {
                slow_started = true;
                let observation = check.observe().await;
                let result = with_owner(home, target, mount, |owner, session| {
                    let binding = owner.enrollment(session)?;
                    super::links::refresh(owner, session)?;
                    let row = authorized(owner, session, &binding, &id)?;
                    if !row.source_live(&session.state.notes) || !row.plan.extended_setup() {
                        return Err(HostError::Revoked);
                    }
                    let deadline = row.plan.expires_at;
                    let receipt = jobs::complete(owner, row, &attempt, observation)?;
                    record(owner, session, &id, receipt, deadline).map(Some)
                });
                charge.settle_check();
                result
            }
            Ok(Advance::Think(mut attempt, material, mut charge)) => {
                slow_started = true;
                let answer = wake::think(home, *material, &attempt).await;
                attempt.tokens = answer.tokens.unwrap_or(0);
                charge.model_calls = answer.model_calls;
                charge.tokens = answer.tokens;
                let result = with_owner(home, target, mount, |owner, session| {
                    finish_wake(owner, session, &id, &attempt, answer.observation).map(Some)
                });
                charge.settle_check();
                result
            }
            Ok(Advance::Research(mut attempt, call, mut charge)) => {
                slow_started = true;
                let answer = call.run(home, &attempt).await;
                if charge.thinks {
                    attempt.tokens = answer.tokens.unwrap_or(0);
                    charge.model_calls = answer.model_calls;
                    charge.tokens = answer.tokens;
                }
                let result = with_owner(home, target, mount, |owner, session| {
                    finish_step(owner, session, &id, &attempt, answer.step)
                });
                charge.settle_check();
                result
            }
            Err(reason) => Err(reason),
        };
        match result {
            Ok(Some(run)) => results.push(run),
            Ok(None) => {}
            Err(reason) => error = Some(reason),
        }
    }
    if mount.is_none() {
        // This process has no event pass that saves the counts later.
        personal_uia_metrics::save_target(target);
    }
    match error {
        Some(error) => Err(error),
        None => Ok(results),
    }
}

/// Record the result of one wake under the same authority it started with.
fn finish_wake(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    attempt: &Attempt,
    mut observation: Observation,
) -> Result<Run, HostError> {
    let binding = owner.enrollment(session)?;
    super::links::refresh(owner, session)?;
    let row = authorized(owner, session, &binding, id)?;
    if !row.source_live(&session.state.notes) || !row.plan.thinks() {
        return Err(HostError::Revoked);
    }
    if let Observation::Wake(result) = &observation
        && !wake::stands(owner, &session.state, &result.sources)?
    {
        observation = Observation::Unavailable(Gap::Stale);
    }
    let deadline = row.plan.expires_at;
    let receipt = jobs::complete(owner, row, attempt, observation)?;
    record(owner, session, id, receipt, deadline)
}

/// Record one step under the same authority it started with.
fn finish_step(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    attempt: &Attempt,
    step: ResearchStep,
) -> Result<Option<Run>, HostError> {
    let binding = owner.enrollment(session)?;
    super::links::refresh(owner, session)?;
    let row = authorized(owner, session, &binding, id)?;
    if !row.source_live(&session.state.notes) || !row.plan.surveys() {
        return Err(HostError::Revoked);
    }
    let deadline = row.plan.expires_at;
    let receipt = jobs::complete(owner, row, attempt, Observation::Step(Box::new(step)))?;
    record_step(owner, session, id, &binding, receipt, deadline)
}

fn authorized<'a>(
    owner: &Owner<'_>,
    session: &'a Session<'_>,
    binding: &Binding,
    id: &WorkId,
) -> Result<&'a Entry, HostError> {
    let row = session.state.agenda.find(id).ok_or(HostError::NotFound)?;
    if &row.binding != binding || owner.approval(binding, &row.plan)? != row.approval {
        return Err(HostError::Revoked);
    }
    Ok(row)
}

fn begin(owner: &Owner<'_>, session: &mut Session<'_>, id: &WorkId) -> Result<Advance, HostError> {
    let binding = owner.enrollment(session)?;
    // A forgotten source ends its schedule here.
    super::links::refresh(owner, session)?;
    let row = authorized(owner, session, &binding, id)?;
    let now = Timestamp::now();
    let expiry = row.plan.expires_at;
    let revoked = scheduling::withdrawn(&session.state, id, owner.record.config_revision);
    let topic = topic_state(row, &session.state.notes);
    let closed = topic == Some(Some(TopicState::Closed));
    if revoked
        || now >= expiry
        || !row.source_live(&session.state.notes)
        || closed
        || topic == Some(None)
    {
        let status = if revoked {
            Status::Revoked
        } else if now >= expiry {
            Status::Expired
        } else if closed && row.source_live(&session.state.notes) {
            // The owner is done with the topic. Earlier results stay.
            Status::Finished
        } else {
            Status::SourceChanged
        };
        // It was due while its approval still held.
        let lost = status == Status::Expired
            && checked_kind(&row.plan.action).is_none()
            && row.wake().is_some_and(|at| at < expiry);
        let row = session
            .state
            .agenda
            .find_mut(id)
            .ok_or(HostError::NotFound)?;
        invalidate(owner, row, status)?;
        session.state.agenda.settle_surveys();
        session.save(owner.grant.expires_at)?;
        if lost {
            personal_uia_metrics::missed(&owner.record.instance, 1);
        }
        return Ok(Advance::Done(None));
    }
    if row.wake().is_none_or(|wake| now < wake) {
        return Ok(Advance::Done(None));
    }
    let plan = row.plan.clone();
    if let Some(advance) = super::calendar::with_permission(owner, &plan, |deadline| {
        begin_current(owner, session, id, &binding, deadline)
    })? {
        return Ok(advance);
    }
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    invalidate(owner, row, Status::SourceChanged)?;
    session.state.agenda.settle_surveys();
    session.save(owner.grant.expires_at)?;
    Ok(Advance::Done(None))
}

/// The state of the topic that a topic research belongs to. The inner None is
/// a removed topic. The outer one is another kind of schedule.
fn topic_state(row: &Entry, notes: &Notebook) -> Option<Option<TopicState>> {
    let Action::Survey { topic, .. } = &row.plan.action else {
        return None;
    };
    Some(notes.topics().get(topic).map(|topic| topic.state))
}

fn begin_current(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    deadline: Timestamp,
) -> Result<Advance, HostError> {
    let row = authorized(owner, session, binding, id)?;
    let now = Timestamp::now();
    if now >= deadline {
        return Err(HostError::Revoked);
    }
    let expiry = row.plan.expires_at;
    // A notice held during quiet hours does not block the next check.
    if row.notice_due(now) {
        return deliver(owner, session, id, deadline).map(|run| Advance::Done(Some(run)));
    }
    let already_reserved = row.reservation.is_some();
    let wall = match &row.plan.action {
        Action::Research { .. } => Some(RESEARCH_WALL),
        Action::SetupHealth { .. } => Some(SETUP_WALL),
        Action::Briefing { .. } | Action::Reflect { .. } | Action::Survey { .. } => {
            Some(wake::WALL)
        }
        Action::Reminder | Action::PersonaAnniversary { .. } => None,
    };
    // Held rows are not saved, so they stay due and use no daily web slot.
    let policy = personal_uia_policy::current(owner.catalog, owner.record);
    let held = match wall {
        Some(_) => !allows_check(&policy, row, &session.state.notes),
        None => {
            !already_reserved && holds_reminder(&policy, expiry.min(deadline).duration_since(now))
        }
    };
    if held {
        return Ok(Advance::Done(None));
    }
    // A check is new work and stays due. A reminder or an anniversary is
    // contact with the owner, which this switch does not hold.
    if !already_reserved && wall.is_some() && owner.catalog.work_intake(owner.record)?.paused {
        return Ok(Advance::Done(None));
    }
    if row.plan.surveys() {
        return begin_survey(owner, session, id, binding, deadline, &policy);
    }
    // An owner limit in the policy replaces the default one.
    let limited = policy
        .stored
        .as_ref()
        .is_some_and(|policy| policy.settings.budget.wakes.is_some());
    let thinks = row.plan.thinks();
    if thinks && !already_reserved && !limited && !session.state.agenda.wake_free(now) {
        return Ok(Advance::Done(None));
    }
    // The same before and after the calendar reservation and a restart.
    let web_requests = u64::from(row.plan.research() || row.plan.requests_update());
    let check = match wall {
        Some(wall) => Some((
            digest(&(
                "harw.personal-uia.notebook.owner-budget/v1",
                owner.scope,
                &row.plan.id,
                row.approval,
                row.next_due,
                row.revision,
            ))?,
            wall,
        )),
        None => None,
    };
    if thinks {
        // Saved together with the reservation.
        wake::tidy(owner, session, id)?;
    }
    let Some(_) = session
        .state
        .agenda
        .reserve(id, binding, &session.state.notes, now)
        .map_err(super::denied)?
    else {
        return Ok(Advance::Done(None));
    };
    let mut charge = if thinks {
        Charge::wake()
    } else {
        Charge::new(web_requests)
    };
    if let Some((occurrence, wall)) = check {
        match shared_budget(owner, occurrence, wall, thinks)? {
            CheckBudget::Unmetered => {}
            CheckBudget::Reserved(permit) => charge.pool = Some(permit),
            // The calendar changed only in memory. Without a save the
            // occurrence stays due and uses no daily web slot.
            CheckBudget::Waiting => return Ok(Advance::Done(None)),
        }
        match own_budget(owner, occurrence, wall, web_requests, thinks, charge.wakes) {
            Ok(Decision::Unmetered) => {}
            Ok(Decision::Granted(reservation)) => charge.policy = Some(Box::new(reservation)),
            Ok(Decision::Waiting(reason)) => {
                tracing::debug!(%reason, "scheduled check stays due");
                charge.release();
                return Ok(Advance::Done(None));
            }
            Err(error) => {
                charge.release();
                return Err(error);
            }
        }
    }
    if !already_reserved {
        // Persist the logical slot and rolling charge before the job outbox.
        if let Err(error) = session.save(expiry.min(owner.grant.expires_at)) {
            charge.release();
            return Err(error);
        }
    }
    let mut attempted = false;
    let mut advance = dispatch(owner, session, id, binding, deadline, &mut attempted);
    match &mut advance {
        Ok(
            Advance::Fetch(_, _, slot) | Advance::Setup(_, _, slot) | Advance::Think(_, _, slot),
        ) => *slot = charge,
        // Waiting or cancelled. This pass claimed no attempt.
        Ok(Advance::Done(None)) => charge.release(),
        // Refused before the claim, or an earlier result was recorded. Nothing ran.
        _ if !attempted => charge.release(),
        // Recorded, or failed in this process. The attempt is over.
        _ => charge.settle_check(),
    }
    advance
}

/// Whether the owner's policy allows this network check, setup check or wake
/// now.
fn allows_check(policy: &EffectivePolicy, row: &Entry, notes: &Notebook) -> bool {
    if row.plan.thinks() {
        return wake::allowed(policy, row, notes);
    }
    if row.plan.surveys() {
        return pipeline::allowed(policy, row, notes);
    }
    let Action::Research {
        url,
        term,
        source_turn,
        ..
    } = &row.plan.action
    else {
        return policy.runs(AssistantBackgroundMode::Observe);
    };
    let labels = research_labels(row, notes, term);
    let host = host_of(url).unwrap_or_default();
    policy.research(&host, &labels, source_turn.is_none())
}

/// What names the topic of a source check.
fn research_labels<'a>(row: &Entry, notes: &'a Notebook, term: &'a str) -> Vec<&'a str> {
    // A detached schedule outlives its note. Then only the term is left.
    let note = notes.resolve(&row.plan.source);
    note.and_then(|note| note.title.as_deref())
        .into_iter()
        .chain(
            note.into_iter()
                .flat_map(|note| &note.tags)
                .map(String::as_str),
        )
        .chain([term])
        .collect()
}

fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
}

/// Only a readable pause holds a requested reminder or an anniversary, and
/// never until it would be lost.
fn holds_reminder(policy: &EffectivePolicy, left: SignedDuration) -> bool {
    policy.paused() && left >= LAST_CHANCE
}

/// Ask the budget of this assistant once. Like the shared one it runs under
/// the notebook locks and does not wait for a turn.
fn own_budget(
    owner: &Owner<'_>,
    occurrence: ContentDigest,
    wall: Duration,
    web_requests: u64,
    thinks: bool,
    wakes: u64,
) -> Result<Decision, HostError> {
    let mut demand = Demand {
        wall_seconds: Bound::Known(whole_seconds(wall)),
        web_requests: Bound::Known(web_requests),
        wakes: Bound::Known(wakes),
        ..Demand::default()
    };
    if thinks {
        demand.model_calls = Bound::Known(1);
        demand.tokens = Bound::Known(wake::TOKENS);
        demand.cost_micro_usd = Bound::Unknown;
    }
    Budget::of(
        owner.target.remote_dir(),
        owner.dir,
        owner.catalog,
        owner.record,
    )?
    .reserve(&format!("check-{occurrence}"), &demand, Want::Observe)
}

/// Ask the shared owner budget once. This runs under the notebook locks and
/// must not wait for a turn.
fn shared_budget(
    owner: &Owner<'_>,
    occurrence: ContentDigest,
    wall: Duration,
    thinks: bool,
) -> Result<CheckBudget, HostError> {
    let profile = harw_home::profile_dir(owner.home, owner.target.profile_name())
        .map_err(|_| unavailable())?;
    let remote = owner.target.remote_dir();
    let instance = &owner.record.instance;
    let jobs = JobStore::new(&profile);
    let answer = if thinks {
        reserve_wake(remote, instance, &jobs, occurrence, wall, wake::TOKENS)
    } else {
        reserve_check(remote, instance, &jobs, occurrence, wall)
    };
    answer.map_err(HostError::Storage)
}

/// What the budgets say about one step of a topic research.
enum Admission {
    Granted(Charge),
    /// The step stays due. True is the shared budget of all assistants.
    Waiting(bool),
    /// No room for this step in this run.
    Exhausted,
}

/// Ask both budgets for one reserved step. The occurrence is the same before
/// and after the calendar reservation and a restart.
fn admit_step(
    owner: &Owner<'_>,
    progress: &ResearchProgress,
    kind: StepKind,
) -> Result<Admission, HostError> {
    let occurrence = digest(&(
        "harw.personal-uia.notebook.research-budget/v1",
        owner.scope,
        &progress.schedule,
        progress.approval,
        progress.due_at,
        progress.steps,
    ))?;
    let thinks = kind.model();
    let mut charge = if thinks {
        Charge::wake()
    } else {
        Charge::new(1)
    };
    charge.wakes = u64::from(progress.steps == 0);
    match shared_budget(owner, occurrence, wake::WALL, thinks)? {
        CheckBudget::Unmetered => {}
        CheckBudget::Reserved(permit) => charge.pool = Some(permit),
        CheckBudget::Waiting => return Ok(Admission::Waiting(true)),
    }
    match own_budget(
        owner,
        occurrence,
        wake::WALL,
        charge.web_requests,
        thinks,
        charge.wakes,
    ) {
        Ok(Decision::Unmetered) => {}
        Ok(Decision::Granted(reservation)) => charge.policy = Some(Box::new(reservation)),
        Ok(Decision::Waiting(reason)) => {
            tracing::debug!(%reason, "research step was not admitted");
            charge.release();
            return Ok(match reason {
                Refusal::Spent | Refusal::NeverFits | Refusal::PriceUnknown => Admission::Exhausted,
                Refusal::Busy
                | Refusal::Paused
                | Refusal::Scope
                | Refusal::Mode
                | Refusal::Unreadable => Admission::Waiting(false),
            });
        }
        Err(error) => {
            charge.release();
            return Err(error);
        }
    }
    Ok(Admission::Granted(charge))
}

/// Start at most one step of a topic research. The caller checked the owner,
/// the note, the policy and the pause of new work. Nothing is saved while the
/// step stays due, except that the run waited for a budget.
fn begin_survey(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    deadline: Timestamp,
    policy: &EffectivePolicy,
) -> Result<Advance, HostError> {
    let now = Timestamp::now();
    let row = authorized(owner, session, binding, id)?;
    let until = row.plan.expires_at.min(owner.grant.expires_at);
    let reserved = row.reservation.is_some();
    let started = session.state.agenda.survey(id).cloned();
    let mut progress = match (started, row.next_due) {
        (Some(progress), _) => progress,
        (None, Some(due_at)) if !reserved => {
            ResearchProgress::new(id.clone(), row.approval, due_at, now)
        }
        _ => return Err(unavailable()),
    };
    let reach = Reach::read(owner, session, policy, id)?;
    let access = |host: &str| reach.access(host);
    if reserved {
        // The step before a restart. Its job says whether it already ran.
        let kind = progress.running.ok_or_else(unavailable)?;
        let budget = match admit_step(owner, &progress, kind)? {
            Admission::Granted(charge) => {
                return start_step(owner, session, id, binding, deadline, &reach, kind, charge);
            }
            Admission::Waiting(budget) => budget,
            Admission::Exhausted => true,
        };
        let row = authorized(owner, session, binding, id)?.clone();
        if jobs::claimed(owner, &row)? {
            // A claimed job never starts again, so its result needs no budget.
            let charge = Charge::new(0);
            return start_step(owner, session, id, binding, deadline, &reach, kind, charge);
        }
        if now.duration_since(progress.last_step_at) <= RUN_LIMIT {
            return Ok(Advance::Done(None));
        }
        // Nothing was sent for this step. Give it up, so that the run can end.
        let reservation = row.reservation.ok_or_else(unavailable)?;
        session
            .state
            .agenda
            .end_step(id, reservation)
            .map_err(super::denied)?;
        progress.running = None;
        progress.waited |= budget;
        store_survey(session, &progress)?;
        session.save(until)?;
        // Without its reservation no later pass opens this job. A crash before
        // the cancellation only leaves an unclaimed one behind.
        jobs::cancel(owner, &row)?;
    }
    if let Some(parked) = &progress.parked {
        if now < parked.until {
            return ask_owner(owner, session, id).map(|()| Advance::Done(None));
        }
        pipeline::expire(&mut progress);
        progress.last_step_at = now;
        store_survey(session, &progress)?;
        session.save(until)?;
    }
    let first = progress.steps == 0;
    if !first && now.duration_since(progress.last_step_at) > RUN_LIMIT {
        progress.miss(
            if progress.waited {
                Gap::BudgetExhausted
            } else {
                Gap::Interrupted
            },
            None,
        );
        // The time is over. That is no missing decision about a website.
        progress.web_closed = true;
        return conclude(owner, session, id, binding, progress, &access, deadline)
            .map(Advance::Done);
    }
    // An owner limit in the policy replaces the default one.
    let limited = policy
        .stored
        .as_ref()
        .is_some_and(|policy| policy.settings.budget.wakes.is_some());
    // Each round either starts a step, ends the run or rules something out.
    loop {
        pipeline::screen(&mut progress, &access);
        let kind = match pipeline::next_step(&progress, &access) {
            Next::Step(kind) => kind,
            Next::Finish => {
                return conclude(owner, session, id, binding, progress, &access, deadline)
                    .map(Advance::Done);
            }
            Next::Park(hosts) => {
                if park(owner, session, id, &mut progress, &hosts, now)? {
                    session.save(until)?;
                    return ask_owner(owner, session, id).map(|()| Advance::Done(None));
                }
                // No time is left for an answer.
                for host in &hosts {
                    pipeline::skip_host(&mut progress, host, Gap::PendingDomain);
                }
                continue;
            }
        };
        let agenda = &mut session.state.agenda;
        // A plan without room for the findings would be wasted.
        if kind == StepKind::Plan && !limited && !agenda.wakes_free(now, 2) {
            return Ok(Advance::Done(None));
        }
        let before = agenda.clone();
        let charge = if kind.model() {
            StepCharge::Wake { limited }
        } else {
            StepCharge::Web
        };
        let slot = agenda
            .reserve_step(id, binding, &session.state.notes, now, charge)
            .map_err(super::denied)?;
        let admission = match slot {
            StepSlot::Reserved(_) => admit_step(owner, &progress, kind)?,
            StepSlot::NotDue => return Ok(Advance::Done(None)),
            StepSlot::Spent => Admission::Exhausted,
        };
        let charge = match admission {
            Admission::Granted(charge) => charge,
            Admission::Waiting(budget) => {
                session.state.agenda = before;
                if !first && budget && !progress.waited {
                    progress.waited = true;
                    store_survey(session, &progress)?;
                    session.save(until)?;
                }
                return Ok(Advance::Done(None));
            }
            Admission::Exhausted => {
                session.state.agenda = before;
                if first {
                    return Ok(Advance::Done(None));
                }
                if kind.model() {
                    progress.model_closed = true;
                } else {
                    progress.web_closed = true;
                }
                progress.miss(Gap::BudgetExhausted, None);
                continue;
            }
        };
        progress.running = Some(kind);
        progress.last_reserved_at = Some(now);
        // Persist the step, its slot and the progress before the job outbox.
        let saved = store_survey(session, &progress).and_then(|()| session.save(until));
        if let Err(error) = saved {
            charge.release();
            return Err(error);
        }
        return start_step(owner, session, id, binding, deadline, &reach, kind, charge);
    }
}

fn store_survey(session: &mut Session<'_>, progress: &ResearchProgress) -> Result<(), HostError> {
    session
        .state
        .agenda
        .set_survey(progress.clone())
        .map_err(super::denied)
}

/// Hand the reserved step to its job. A job that ran before only returns its
/// result.
#[allow(clippy::too_many_arguments)]
fn start_step(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    deadline: Timestamp,
    reach: &Reach,
    kind: StepKind,
    charge: Charge,
) -> Result<Advance, HostError> {
    let mut attempted = false;
    let claimed = claim_step(
        owner,
        session,
        id,
        binding,
        deadline,
        reach,
        kind,
        &mut attempted,
    );
    let done = match claimed {
        Ok(Claimed::Call(attempt, call)) => return Ok(Advance::Research(attempt, call, charge)),
        Ok(Claimed::Done(run)) => Ok(Advance::Done(run)),
        Err(error) => Err(error),
    };
    if attempted {
        charge.settle_check();
    } else {
        charge.release();
    }
    done
}

enum Claimed {
    Call(Attempt, Box<Call>),
    Done(Option<Run>),
}

/// `attempted` stays false only if this pass certainly claimed no job.
#[allow(clippy::too_many_arguments)]
fn claim_step(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    deadline: Timestamp,
    reach: &Reach,
    kind: StepKind,
    attempted: &mut bool,
) -> Result<Claimed, HostError> {
    let progress = session.state.agenda.survey(id).ok_or_else(unavailable)?;
    let prepared = pipeline::prepare(owner, session, progress, kind, reach)?;
    let row = authorized(owner, session, binding, id)?;
    match jobs::begin_step(
        owner,
        row,
        kind.model(),
        || prepared.start(owner),
        attempted,
    )? {
        Step::Research(attempt, call) => Ok(Claimed::Call(attempt, call)),
        Step::Waiting => Ok(Claimed::Done(None)),
        Step::Cancelled => {
            let row = session
                .state
                .agenda
                .find_mut(id)
                .ok_or(HostError::NotFound)?;
            row.stop(Status::Cancelled);
            session.state.agenda.settle_surveys();
            session.save(owner.grant.expires_at)?;
            Ok(Claimed::Done(None))
        }
        Step::Committed(receipt) => {
            record_step(owner, session, id, binding, receipt, deadline).map(Claimed::Done)
        }
        Step::Fetch(..) | Step::Setup(..) | Step::Think(_) => Err(HostError::Revoked),
    }
}

/// Add the result of one step to the progress. A crash before this save finds
/// the finished job again and starts nothing twice.
fn record_step(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    receipt: Receipt,
    deadline: Timestamp,
) -> Result<Option<Run>, HostError> {
    let agenda = &session.state.agenda;
    let row = agenda.find(id).ok_or(HostError::NotFound)?;
    let Action::Survey { search_host, .. } = &row.plan.action else {
        return Err(HostError::Revoked);
    };
    let until = row.plan.expires_at.min(owner.grant.expires_at);
    let reservation = row.reservation.ok_or_else(unavailable)?;
    let mut progress = agenda.survey(id).cloned().ok_or_else(unavailable)?;
    let kind = progress.running.take().ok_or_else(unavailable)?;
    let step = match receipt.observation {
        Observation::Step(step) => *step,
        // The attempt was lost. Its use is unknown.
        Observation::Unavailable(gap) => ResearchStep::Failed {
            model: kind.model(),
            gap,
            tokens: None,
        },
        _ => return Err(HostError::Revoked),
    };
    pipeline::apply(&mut progress, kind, step, search_host);
    progress.steps = progress.steps.saturating_add(1);
    progress.last_work = Some(receipt.work_id);
    progress.last_step_at = Timestamp::now();
    progress.waited = false;
    session
        .state
        .agenda
        .end_step(id, reservation)
        .map_err(super::denied)?;
    store_survey(session, &progress)?;
    session.save(until)?;
    let policy = personal_uia_policy::current(owner.catalog, owner.record);
    let reach = Reach::read(owner, session, &policy, id)?;
    let access = |host: &str| reach.access(host);
    pipeline::screen(&mut progress, &access);
    if pipeline::next_step(&progress, &access) != Next::Finish {
        return Ok(None);
    }
    conclude(owner, session, id, binding, progress, &access, deadline)
}

/// Turn the progress into the one result of this date. Suggested statuses,
/// the result and the end of the progress are one save. None is a clock that
/// has not passed the last step yet, so the end stays due. A busy memory store
/// is an error before any change, so it stays due as well.
fn conclude(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    mut progress: ResearchProgress,
    access: &dyn Fn(&str) -> pipeline::Access,
    deadline: Timestamp,
) -> Result<Option<Run>, HostError> {
    let row = authorized(owner, session, binding, id)?;
    let Action::Survey { topic, records, .. } = &row.plan.action else {
        return Err(HostError::Revoked);
    };
    let (topic, records) = (topic.clone(), records.clone());
    // A restart may lie between the answer and its report.
    let answered = progress.answer.is_some();
    if answered && !records_stand(owner, &records)? {
        progress.failed = Some(Gap::SourceWithdrawn);
    }
    let now = Timestamp::now();
    let state = &mut session.state;
    if !state
        .agenda
        .conclude(id, binding, &state.notes, now)
        .map_err(super::denied)?
    {
        return Ok(None);
    }
    let work_id = match &progress.last_work {
        Some(work) => work.clone(),
        None => {
            let key = digest(&(
                "harw.personal-uia.notebook.research-end/v1",
                owner.scope,
                id,
                progress.approval,
                progress.due_at,
            ))?;
            WorkId::from_str(format!("research-{key}"))
        }
    };
    let mut result = pipeline::outcome(progress, access);
    if let Ok(run) = &mut result {
        if answered {
            run.memories = records;
        }
        let entry = state.agenda.find(id).ok_or(HostError::NotFound)?;
        // Also track proposals issued since the last committed snapshot.
        // Even a final validation failure below can erase the run's updates.
        session.survey_sources.extend(suggest(
            &mut state.notes,
            entry,
            run,
            &work_id,
            now,
            owner.scope,
        )?);
        let title = state
            .notes
            .topics()
            .get(&topic)
            .map(|topic| topic.title.as_str())
            .ok_or(HostError::Revoked)?;
        let text = pipeline::message(pipeline::language(owner.home), title, run);
        run.message = Some(text);
        if !run.valid() {
            // Nothing unreadable reaches the inbox or blocks the next date.
            run.forget();
        }
    }
    state.agenda.drop_survey(id);
    let receipt = Receipt {
        work_id,
        completed_at: now,
        observation: pipeline::observation(result),
    };
    record(owner, session, id, receipt, deadline).map(Some)
}

/// Store the suggested statuses in the topic. The owner still decides about
/// each of them. A refused suggestion does not fail the run. A topic cannot
/// carry the release of a memory, so a run with memories suggests nothing.
fn suggest(
    notes: &mut Notebook,
    entry: &Entry,
    run: &mut ResearchRun,
    work: &WorkId,
    now: Timestamp,
    scope: ContentDigest,
) -> Result<Vec<ContentDigest>, HostError> {
    let Action::Survey { topic, .. } = &entry.plan.action else {
        return Err(HostError::Revoked);
    };
    let reservation = entry.reservation.ok_or_else(unavailable)?;
    let mut accepted = Vec::new();
    if !run.memories.is_empty() || !run.valid() {
        for row in &mut run.hypothesis_updates {
            row.refused = true;
        }
        return Ok(accepted);
    }
    let mut revision = notes.topic_for_run(topic).map(|topic| topic.revision);
    for (index, row) in run.hypothesis_updates.iter_mut().enumerate() {
        if row.refused {
            continue;
        }
        let source = survey_source(scope, entry, reservation, now, work, index, row)?;
        let update = HypothesisUpdate {
            hypothesis: row.hypothesis.clone(),
            status: row.status,
            reason: row.reason.clone(),
            source_work: work.clone(),
        };
        let receipt = revision.and_then(|expected| {
            notes.propose_survey_update(topic, expected, update, source, now).ok()
        });
        match receipt {
            Some(receipt) => {
                accepted.push(source);
                revision = Some(receipt.current_revision);
            }
            None => row.refused = true,
        }
    }
    Ok(accepted)
}

/// Note the question about these hosts in the progress. False if the next date
/// or the end of the approval is too close for an answer.
fn park(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    progress: &mut ResearchProgress,
    hosts: &[String],
    now: Timestamp,
) -> Result<bool, HostError> {
    let state = &session.state;
    let Some(until) = state.agenda.park_limit(id, now) else {
        return Ok(false);
    };
    let row = state.agenda.find(id).ok_or(HostError::NotFound)?;
    let Action::Survey { topic, .. } = &row.plan.action else {
        return Err(HostError::Revoked);
    };
    let title = state
        .notes
        .topics()
        .get(topic)
        .map(|topic| topic.title.as_str())
        .ok_or(HostError::Revoked)?;
    let mut hosts = hosts.to_vec();
    hosts.sort();
    // A second question of the same run is another notice.
    let key = digest(&(
        "harw.personal-uia.notebook.research-question/v1",
        owner.scope,
        id,
        progress.approval,
        progress.due_at,
        progress.asked,
        &hosts,
    ))?;
    let message = pipeline::question(pipeline::language(owner.home), title, &hosts);
    progress.asked = progress
        .asked
        .saturating_add(u8::try_from(hosts.len()).unwrap_or(u8::MAX));
    progress.parked = Some(Parked {
        hosts,
        decided: Vec::new(),
        message,
        notice: WorkId::from_str(format!("question-{key}")),
        asked: false,
        created_at: now,
        until,
    });
    store_survey(session, progress)?;
    Ok(true)
}

/// Publish the stored question and wait. A retry repeats the same notice, and
/// quiet hours hold it like every other notice of a check.
fn ask_owner(owner: &Owner<'_>, session: &mut Session<'_>, id: &WorkId) -> Result<(), HostError> {
    let agenda = &session.state.agenda;
    let row = agenda.find(id).ok_or(HostError::NotFound)?;
    let until = row.plan.expires_at.min(owner.grant.expires_at);
    let parked = agenda
        .survey(id)
        .and_then(|progress| progress.parked.as_ref())
        .ok_or_else(unavailable)?;
    if !parked.asked {
        if row.plan.quiet_until(Timestamp::now()).is_some() {
            return Ok(());
        }
        owner.require_live(until)?;
        notices::enqueue(
            &Writer {
                dir: owner.dir,
                record: owner.record,
                member: owner.target.member(),
                grant_revision: owner.grant.revision,
                due: None,
                created_at: parked.created_at,
                retry_until: parked.until.min(until),
            },
            AssistantNoticeKind::Proposal,
            &parked.notice,
            Some(AssistantNoticeSource::Schedule {
                id: id.as_str().to_owned(),
            }),
            &parked.message,
            Some(parked.until),
        )?;
    }
    session.state.agenda.park(id).map_err(super::denied)?;
    session.save(until)
}

/// `attempted` stays false only if this pass certainly claimed no job.
fn dispatch(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    binding: &Binding,
    deadline: Timestamp,
    attempted: &mut bool,
) -> Result<Advance, HostError> {
    let row = authorized(owner, session, binding, id)?;
    // Collected before the claim, so an error here uses no attempt.
    let gathered = if row.plan.thinks() {
        Some(wake::gather(owner, session, id)?)
    } else {
        None
    };
    match jobs::begin(owner, row, attempted)? {
        Step::Waiting => Ok(Advance::Done(None)),
        Step::Think(attempt) => match gathered.ok_or_else(unavailable)? {
            wake::Gathered::Ask(material) => Ok(Advance::Think(attempt, material, Charge::wake())),
            wake::Gathered::Done(result) => {
                let receipt = jobs::complete(owner, row, &attempt, Observation::Wake(result))?;
                record(owner, session, id, receipt, deadline).map(|run| Advance::Done(Some(run)))
            }
        },
        Step::Fetch(attempt, request) => Ok(Advance::Fetch(attempt, request, Charge::new(1))),
        // The caller sets the real charge.
        Step::Setup(attempt, check) => Ok(Advance::Setup(attempt, check, Charge::new(0))),
        // Only `begin_survey` starts the steps of a topic research.
        Step::Research(..) => Err(HostError::Revoked),
        Step::Cancelled => {
            let row = session
                .state
                .agenda
                .find_mut(id)
                .ok_or(HostError::NotFound)?;
            row.stop(Status::Cancelled);
            session.save(owner.grant.expires_at)?;
            Ok(Advance::Done(None))
        }
        Step::Committed(receipt) => {
            record(owner, session, id, receipt, deadline).map(|run| Advance::Done(Some(run)))
        }
    }
}

fn record(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    receipt: Receipt,
    contact_deadline: Timestamp,
) -> Result<Run, HostError> {
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    let deadline = row.plan.expires_at.min(owner.grant.expires_at);
    let reserved = row.reservation.ok_or_else(unavailable)?;
    let reminder = checked_kind(&row.plan.action).is_none();
    let result = row
        .finish(
            reserved,
            receipt.work_id,
            receipt.completed_at,
            receipt.observation,
            Timestamp::now(),
        )
        .map_err(super::denied)?
        .clone();
    // A crash before this write reopens the terminal JobStore result. A
    // crash afterwards sees only the pending notification, never a new GET.
    session.save(deadline)?;
    if reminder && let Some(seen) = result.occurrence {
        personal_uia_metrics::missed(&owner.record.instance, seen.skipped);
    }
    let publish = result.inbox == Notification::Pending
        && session
            .state
            .agenda
            .find(id)
            .is_some_and(|row| row.notice_due(Timestamp::now()));
    if publish {
        deliver(owner, session, id, contact_deadline)
    } else {
        Ok(result)
    }
}

/// References to the released memories behind the pending result of a topic
/// research. Every other result has none here.
fn pending_records(row: &Entry) -> &[WorkRecordRef] {
    row.runs
        .iter()
        .find(|run| run.inbox == Notification::Pending)
        .and_then(|run| match &run.observation {
            Observation::Research(result) => Some(result.memories.as_slice()),
            _ => None,
        })
        .unwrap_or_default()
}

fn pending(row: &mut Entry) -> Result<&mut Run, HostError> {
    row.runs
        .iter_mut()
        .find(|run| run.inbox == Notification::Pending)
        .ok_or_else(unavailable)
}

/// Notice kind of a checked result. None is a requested reminder, which keeps
/// its own write path so that retries of stored rows still match.
fn checked_kind(action: &Action) -> Option<AssistantNoticeKind> {
    match action {
        Action::Research { .. } | Action::Survey { .. } => Some(AssistantNoticeKind::Research),
        Action::SetupHealth { .. } => Some(AssistantNoticeKind::Watch),
        Action::Briefing { .. } | Action::Reflect { .. } => Some(AssistantNoticeKind::Briefing),
        Action::Reminder | Action::PersonaAnniversary { .. } => None,
    }
}

fn deliver(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    contact_deadline: Timestamp,
) -> Result<Run, HostError> {
    let binding = owner.enrollment(session)?;
    let expiry = authorized(owner, session, &binding, id)?.plan.expires_at;
    let deadline = expiry.min(owner.grant.expires_at);
    let mut retry_until = deadline.min(contact_deadline);
    let now = Timestamp::now();
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    // A late pass may fall into the next quiet window.
    let deferred = row.defer_notice(now);
    if deferred || !row.notice_due(now) {
        let held = pending(row)?.clone();
        if deferred {
            session.save(deadline)?;
        }
        return Ok(held);
    }
    owner.require_live(deadline)?;
    let sources = match &pending(row)?.observation {
        Observation::Wake(result) => Some((result.message.is_some(), result.sources.clone())),
        _ => None,
    };
    if let Some((readable, sources)) = sources {
        // No notice shows what the owner has withdrawn in the meantime.
        if !readable || !wake::stands(owner, &session.state, &sources)? {
            let row = session
                .state
                .agenda
                .find_mut(id)
                .ok_or(HostError::NotFound)?;
            let run = pending(row)?;
            run.inbox = Notification::Suppressed;
            if let Observation::Wake(result) = &mut run.observation {
                result.forget();
            }
            let result = run.clone();
            row.release_source();
            session.save(deadline)?;
            return Ok(result);
        }
    }
    let row = session.state.agenda.find(id).ok_or(HostError::NotFound)?;
    // The same holds for the memories of a topic research.
    let gone = topic_state(row, &session.state.notes) == Some(None)
        || !records_stand(owner, pending_records(row))?;
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    let run = pending(row)?;
    if let Observation::Research(result) = &mut run.observation
        && (gone || result.message.is_none())
    {
        run.inbox = Notification::Suppressed;
        result.forget();
        let result = run.clone();
        row.release_source();
        session.save(deadline)?;
        return Ok(result);
    }
    if row.plan.recurrence.is_some()
        && (matches!(row.plan.action, Action::Reminder) || row.plan.thinks() || row.plan.surveys())
    {
        let reminder = matches!(row.plan.action, Action::Reminder);
        let run = pending(row)?;
        let until = run
            .completed_at
            .checked_add(RECURRING_RETRY)
            .map_err(|_| unavailable())?;
        if now >= until {
            run.inbox = Notification::Suppressed;
            let result = run.clone();
            row.release_source();
            session.save(deadline)?;
            if reminder {
                personal_uia_metrics::missed(&owner.record.instance, 1);
            }
            return Ok(result);
        }
        retry_until = retry_until.min(until);
    }
    let row = session.state.agenda.find(id).ok_or(HostError::NotFound)?;
    if !row.source_live(&session.state.notes) {
        return Err(HostError::Revoked);
    }
    let run = row
        .runs
        .iter()
        .find(|run| run.inbox == Notification::Pending)
        .ok_or_else(unavailable)?;
    let message = match &row.plan.action {
        Action::Reminder | Action::PersonaAnniversary { .. } => row
            .source_text(&session.state.notes)
            .ok_or(HostError::Revoked)?
            .to_owned(),
        Action::SetupHealth {
            notify_changes: true,
            ..
        } if run.delta.is_some_and(|delta| delta.material()) => {
            format!(
                "Lokaler Einrichtungsstand für {} geändert. Details im Notizbuch.",
                id.as_str()
            )
        }
        Action::Research {
            notify_changes: true,
            ..
        } if run.delta.is_some_and(|delta| delta.material()) => {
            // No fetched text, URLs or inferred instructions in the inbox.
            format!(
                "Die geprüfte Quelle für {} hat sich geändert. Details im Notizbuch.",
                id.as_str()
            )
        }
        // Rendered once with the result, so a retry repeats the same bytes.
        Action::Briefing { .. } | Action::Reflect { .. } => match &run.observation {
            Observation::Wake(result) => result.message.clone().ok_or(HostError::Revoked)?,
            _ => return Err(HostError::Revoked),
        },
        Action::Survey { .. } => match &run.observation {
            Observation::Research(result) => result.message.clone().ok_or(HostError::Revoked)?,
            _ => return Err(HostError::Revoked),
        },
        _ => return Err(HostError::Revoked),
    };
    if let Some(kind) = checked_kind(&row.plan.action) {
        notices::enqueue(
            &Writer {
                dir: owner.dir,
                record: owner.record,
                member: owner.target.member(),
                grant_revision: owner.grant.revision,
                due: Some(run.reservation.due_at),
                created_at: run.completed_at,
                retry_until,
            },
            kind,
            &run.work_id,
            Some(AssistantNoticeSource::Schedule {
                id: row.plan.id.as_str().to_owned(),
            }),
            &message,
            None,
        )?;
    } else {
        enqueue_reminder(
            owner.dir,
            owner.record,
            owner.target.member(),
            &run.work_id,
            &message,
            run.reservation.due_at,
            run.completed_at,
            owner.grant.revision,
            retry_until,
        )?;
    }
    let row = session
        .state
        .agenda
        .find_mut(id)
        .ok_or(HostError::NotFound)?;
    let run = pending(row)?;
    run.inbox = Notification::Published;
    let result = run.clone();
    row.release_source();
    session.save(deadline)?;
    Ok(result)
}

/// A recorded result may back a message only while it is this fresh.
pub(crate) const RECORDED_AGE: SignedDuration = SignedDuration::from_hours(7 * 24);

/// One recorded result that may back a message in the chat. The labels only
/// compare topics and are never sent, and page text is not included at all.
pub(crate) struct Recorded {
    pub(crate) schedule: WorkId,
    pub(crate) work: WorkId,
    pub(crate) completed_at: Timestamp,
    /// Covers the approval and the complete stored observation.
    pub(crate) evidence: ContentDigest,
    pub(crate) labels: Vec<String>,
    pub(crate) content: RecordedContent,
}

pub(crate) enum RecordedContent {
    Finding {
        host: String,
        url: String,
        observed_at: Timestamp,
        change: Delta,
    },
    Reflection {
        progress: String,
        sources: Vec<WakeSource>,
    },
}

/// Read the results that reached the inbox and still stand. This writes nothing
/// and contacts nothing. The caller already holds the work directory and the
/// send grant of this record. The notebook stays locked through `effect`, so no
/// schedule can be withdrawn between this check and what it publishes.
pub(crate) fn with_recorded<T>(
    home: &Path,
    target: &Target,
    dir: &File,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    effect: impl FnOnce(Vec<Recorded>) -> Result<T, HostError>,
) -> Result<T, HostError> {
    require_delegate_owner(target.remote_dir(), target.member())?;
    let grant = target.current_send_grant()?;
    let owner = Owner {
        home,
        dir,
        catalog,
        target,
        record,
        epoch,
        grant: &grant,
        scope: super::notebook_scope(record)?,
    };
    owner.require_live(grant.expires_at)?;
    let Some(mut session) = Session::existing(dir, owner.scope)? else {
        return effect(Vec::new());
    };
    match owner.enrollment(&session) {
        Ok(binding) => {
            // Only for this answer, nothing is saved.
            super::links::look(
                &super::links::Sight::owner(&owner, &binding),
                &mut session.state,
            );
            effect(recorded(&owner, &session, &binding)?)
        }
        Err(HostError::Denied(_) | HostError::Revoked) => effect(Vec::new()),
        Err(error) => Err(error),
    }
}

fn recorded(
    owner: &Owner<'_>,
    session: &Session<'_>,
    binding: &Binding,
) -> Result<Vec<Recorded>, HostError> {
    let now = Timestamp::now();
    let state = &session.state;
    let policy = personal_uia_policy::current(owner.catalog, owner.record);
    let mut rows = Vec::new();
    for row in &state.agenda.entries {
        let Some(run) = tellable(row, now) else {
            continue;
        };
        let revoked = scheduling::withdrawn(state, &row.plan.id, owner.record.config_revision);
        if revoked
            || authorized(owner, session, binding, &row.plan.id).is_err()
            || !row.source_live(&state.notes)
            || !allows_check(&policy, row, &state.notes)
        {
            continue;
        }
        let (labels, content) = match (&row.plan.action, &run.observation) {
            (Action::Research { term, .. }, Observation::Measured(seen)) => {
                let (Some(host), Some(change)) = (host_of(&seen.url), run.delta) else {
                    continue;
                };
                let labels = research_labels(row, &state.notes, term);
                (
                    labels.into_iter().map(str::to_owned).collect(),
                    RecordedContent::Finding {
                        host,
                        url: seen.url.clone(),
                        observed_at: seen.observed_at,
                        change,
                    },
                )
            }
            (Action::Reflect { processor, .. }, Observation::Wake(result)) => {
                let Some(checkpoint) = &result.checkpoint else {
                    continue;
                };
                let route = wake::route(owner.home, owner.target.profile_name(), owner.record)?;
                if *processor != route || !wake::stands(owner, state, &result.sources)? {
                    continue;
                }
                (
                    Vec::new(),
                    RecordedContent::Reflection {
                        progress: checkpoint.progress.clone(),
                        sources: result.sources.clone(),
                    },
                )
            }
            _ => continue,
        };
        rows.push(Recorded {
            schedule: row.plan.id.clone(),
            work: run.work_id.clone(),
            completed_at: run.completed_at,
            evidence: digest(&(
                "harw.personal-uia.outreach-evidence/v1",
                &row.approval,
                &run.work_id,
                &run.observation,
            ))?,
            labels,
            content,
        });
    }
    Ok(rows)
}

/// The newest result of a source check or reflection that is worth telling. A
/// later unchanged check does not cancel a change. Nothing older replaces a
/// newest one that did not reach the inbox.
fn tellable(row: &Entry, now: Timestamp) -> Option<&Run> {
    if matches!(
        row.status,
        Status::Cancelled | Status::Revoked | Status::SourceChanged
    ) {
        return None;
    }
    let mut newest = row.runs.iter().rev();
    let run = match &row.plan.action {
        Action::Research { .. } => {
            newest.find(|run| run.delta.is_some_and(|delta| delta.material()))?
        }
        Action::Reflect { .. } => newest.find(
            |run| matches!(&run.observation, Observation::Wake(wake) if wake.checkpoint.is_some()),
        )?,
        Action::Reminder
        | Action::PersonaAnniversary { .. }
        | Action::SetupHealth { .. }
        | Action::Briefing { .. }
        | Action::Survey { .. } => return None,
    };
    (run.inbox == Notification::Published
        && run.completed_at <= now
        && now.duration_since(run.completed_at) <= RECORDED_AGE)
        .then_some(run)
}

pub(super) fn invalidate(
    owner: &Owner<'_>,
    row: &mut Entry,
    status: Status,
) -> Result<(), HostError> {
    jobs::cancel(owner, row)?;
    row.suppress_pending();
    row.stop(status);
    Ok(())
}

impl Expiry<'_> {
    /// Count or remove settled research, setup checks and wakes with their evidence.
    /// Their number of runs drives the recurrence of an active schedule, so
    /// its evidence stays until it ends. Reminders and anniversaries stay.
    pub(crate) fn research(&self, apply: bool) -> Result<u32, HostError> {
        let scope = super::notebook_scope(self.record)?;
        let Some(mut session) = Session::existing(self.dir, scope)? else {
            return Ok(0);
        };
        let now = Timestamp::now();
        let removed: Vec<WorkId> = session
            .state
            .agenda
            .entries
            .iter()
            .filter(|row| expired_check(row, self.before, now))
            .map(|row| row.plan.id.clone())
            .collect();
        if apply && !removed.is_empty() {
            let state = &mut session.state;
            state
                .agenda
                .entries
                .retain(|row| !removed.contains(&row.plan.id));
            // A scheduling grant may only list schedules that still exist.
            for grant in &mut state.scheduling {
                grant.reminders.retain(|id| !removed.contains(id));
            }
            // This save also marks the topic evidence of the runs as expired.
            session.save(Timestamp::MAX)?;
        }
        Ok(u32::try_from(removed.len()).unwrap_or(u32::MAX))
    }
}

impl Queue {
    /// The due reminders, checks and held notices of one notebook. It saves
    /// nothing. Without a due device the notebook stays closed.
    pub(crate) fn read(
        dir: &File,
        record: &PersonalUiaRecord,
        now: Timestamp,
    ) -> Result<Self, HostError> {
        if due_devices(dir, now)?.is_empty() {
            return Ok(Self::default());
        }
        let session = Session::existing(dir, super::notebook_scope(record)?)?;
        Ok(session.map_or_else(Self::default, |session| {
            Self::of(&session.state.agenda.entries, now)
        }))
    }

    fn of(rows: &[Entry], now: Timestamp) -> Self {
        let mut queue = Self::default();
        for at in rows.iter().filter_map(Entry::wake).filter(|at| *at <= now) {
            let age = u64::try_from(now.duration_since(at).as_secs()).unwrap_or(0);
            queue.size = queue.size.saturating_add(1);
            queue.oldest_secs = queue.oldest_secs.max(Some(age));
        }
        queue
    }
}

/// Whether nothing can run, publish or show this check again and its last
/// result is over age.
fn expired_check(row: &Entry, before: Timestamp, now: Timestamp) -> bool {
    let ended = match &row.plan.action {
        Action::Research { .. }
        | Action::Briefing { .. }
        | Action::Reflect { .. }
        | Action::Survey { .. } => true,
        Action::SetupHealth { .. } => now >= row.plan.expires_at,
        Action::Reminder | Action::PersonaAnniversary { .. } => false,
    };
    ended
        && !row.status.active()
        && row.reservation.is_none()
        && row.wake().is_none()
        && row.runs.last().is_some_and(|run| {
            run.completed_at < before
                && run
                    .completed_at
                    .checked_add(SETTLED_AFTER)
                    .is_ok_and(|end| end <= now)
        })
}

#[cfg(test)]
pub(super) mod tests {
    use harw_knowledge::workbench::assistant::{AssistantScope, NoteRef};
    use harw_ops::workbench::agenda::{Plan, Question};
    use harw_protocol::uia::AssistantPolicyStatus;
    use harw_session_host::uia_catalog::PersonalUiaPolicy;

    use super::*;

    #[test]
    fn a_pause_holds_a_reminder_only_while_it_cannot_be_lost() {
        let policy = |paused| EffectivePolicy {
            status: AssistantPolicyStatus::Stored,
            stored: Some(PersonalUiaPolicy {
                revision: 1,
                paused,
                ..PersonalUiaPolicy::default()
            }),
        };
        let (long, short) = (SignedDuration::from_hours(2), SignedDuration::from_mins(59));
        assert!(holds_reminder(&policy(true), long));
        assert!(!holds_reminder(&policy(true), short));
        assert!(!holds_reminder(&policy(false), long));
        let unreadable = EffectivePolicy {
            status: AssistantPolicyStatus::Unreadable,
            stored: None,
        };
        assert!(!holds_reminder(&unreadable, long));
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn research(source_turn: Option<ContentDigest>) -> Action {
        Action::Research {
            url: "https://docs.example.org/page".into(),
            term: "Garden".into(),
            source_turn,
            interval_seconds: 3600,
            max_runs: 1,
            notify_changes: true,
        }
    }

    fn setup() -> Action {
        Action::SetupHealth {
            receipt: ContentDigest::of(b"receipt"),
            scope: None,
            interval_seconds: 3600,
            max_runs: 1,
            notify_changes: true,
        }
    }

    fn wakes() -> [Action; 2] {
        let processor = ContentDigest::of(b"route");
        [
            Action::Briefing { processor },
            Action::Reflect {
                about: Question::Note {},
                memories: Vec::new(),
                processor,
            },
        ]
    }

    fn survey() -> TestResult<Action> {
        Ok(Action::Survey {
            topic: WorkId::try_from_str("offers")?,
            search_host: "search.example.org".into(),
            processor: ContentDigest::of(b"route"),
            only_changes: false,
            records: Vec::new(),
        })
    }

    /// Ended at `expires_at`, with one published result.
    fn ended(action: Action, expires_at: Timestamp, completed_at: Timestamp) -> TestResult<Entry> {
        let id = WorkId::try_from_str("check")?;
        Ok(Entry {
            plan: Plan {
                id: id.clone(),
                source: NoteRef {
                    id: id.clone(),
                    revision: 1,
                    receipt: ContentDigest::of(b"note"),
                },
                action,
                due_at: completed_at,
                timezone: "UTC".into(),
                expires_at,
                recurrence: None,
                quiet_hours: None,
            },
            binding: Binding {
                device: DeviceId::try_from_str("phone")?,
                enrollment: 1,
                grant_revision: std::num::NonZeroU64::MIN,
                digest: ContentDigest::of(b"binding"),
            },
            approval: ContentDigest::of(b"approval"),
            approved_at: completed_at,
            revision: 1,
            status: Status::Finished,
            next_due: None,
            reservation: None,
            runs: vec![Run {
                work_id: id,
                reservation: harw_ops::workbench::agenda::Reservation {
                    due_at: completed_at,
                    reserved_at: completed_at,
                    revision: 1,
                },
                completed_at,
                observation: Observation::Reminder,
                compared_with: None,
                delta: None,
                inbox: Notification::Published,
                occurrence: None,
                notice_at: None,
            }],
            anchor: None,
            detached: None,
            requests: Vec::new(),
        })
    }

    #[test]
    fn only_a_wake_without_a_request_costs_nothing() {
        let spent = |charge: &Charge| {
            let used = charge.usage();
            (used.model_calls, used.tokens, used.cost_micro_usd)
        };
        let mut wake = Charge::wake();
        assert_eq!(spent(&wake), (Some(0), Some(0), Some(0)));
        // Sent without a reported use, so the reservation counts.
        (wake.model_calls, wake.tokens) = (Some(1), None);
        assert_eq!(spent(&wake), (Some(1), None, None));
        assert_eq!(spent(&Charge::new(1)), (None, None, None));
    }

    #[test]
    fn only_the_first_step_of_a_research_counts_as_a_wake() {
        assert_eq!(Charge::new(1).usage().wakes, Some(1));
        let mut later = Charge::wake();
        later.wakes = 0;
        assert_eq!(later.usage().wakes, Some(0));
        assert_eq!(later.usage().model_calls, Some(0));
    }

    #[test]
    fn a_research_needs_its_active_topic_and_the_research_switch() -> TestResult {
        use harw_knowledge::workbench::topic::{TopicChange, TopicContent};

        let policy = |change: fn(&mut PersonalUiaPolicy)| {
            let mut policy = PersonalUiaPolicy {
                revision: 1,
                ..PersonalUiaPolicy::default()
            };
            change(&mut policy);
            EffectivePolicy {
                status: AssistantPolicyStatus::Stored,
                stored: Some(policy),
            }
        };
        let now = Timestamp::now();
        let row = ended(survey()?, now, now)?;
        let mut notes = Notebook::new(AssistantScope::from_catalog_digest(ContentDigest::of(
            b"scope",
        )));
        let open = policy(|_| {});
        assert_eq!(topic_state(&row, &notes), Some(None));
        assert!(!allows_check(&open, &row, &notes));
        let topic = WorkId::try_from_str("offers")?;
        let mut change = |expected, change| {
            notes
                .change_topic(&topic, expected, change, now)
                .map(|receipt| (receipt.current_revision, notes.clone()))
                .map_err(|error| format!("{error:?}"))
        };
        let content = TopicContent {
            title: "Offers".into(),
            objective: "Find the best one".into(),
            questions: Vec::new(),
            hypotheses: Vec::new(),
            baseline: None,
            gaps: Vec::new(),
            next_review_at: None,
            stopping: Vec::new(),
        };
        let (revision, active) = change(0, TopicChange::Save { content })?;
        assert!(allows_check(&open, &row, &active));
        assert!(!allows_check(
            &policy(|policy| policy.paused = true),
            &row,
            &active
        ));
        let suggest = policy(|policy| {
            policy.settings.research = harw_protocol::uia::AssistantResearchMode::SuggestOnly;
        });
        assert!(!allows_check(&suggest, &row, &active));
        // The title of the topic is a label. A source list holds no step back,
        // because it decides about each website.
        let listed = policy(|policy| {
            policy.settings.topics = Some(vec!["offers".into()]);
            policy.settings.sources = Some(Vec::new());
        });
        assert!(allows_check(&listed, &row, &active));
        let elsewhere = policy(|policy| policy.settings.topics = Some(vec!["garden".into()]));
        assert!(!allows_check(&elsewhere, &row, &active));
        let state = TopicState::Closed;
        let (_, closed) = change(revision, TopicChange::SetState { state })?;
        assert!(!allows_check(&open, &row, &closed));
        assert_eq!(topic_state(&row, &closed), Some(Some(TopicState::Closed)));
        Ok(())
    }

    pub(in super::super) fn survey_fixture(now: Timestamp) -> TestResult<(Notebook, ResearchRun)> {
        use harw_knowledge::workbench::topic::{
            HypothesisStatus, HypothesisText, TopicChange, TopicContent,
        };
        use harw_ops::workbench::agenda::{ResearchState, ResearchUpdate};

        let topic = WorkId::try_from_str("offers")?;
        let hypothesis = WorkId::try_from_str("cheap")?;
        let mut notes = Notebook::new(AssistantScope::from_catalog_digest(ContentDigest::of(
            b"scope",
        )));
        let content = TopicContent {
            title: "Offers".into(),
            objective: "Find the best one".into(),
            questions: Vec::new(),
            hypotheses: vec![HypothesisText {
                id: hypothesis.clone(),
                statement: "The first one is cheap".into(),
            }],
            baseline: None,
            gaps: Vec::new(),
            next_review_at: None,
            stopping: Vec::new(),
        };
        notes
            .change_topic(&topic, 0, TopicChange::Save { content }, now)
            .map_err(|error| format!("{error:?}"))?;
        let mut run = ResearchRun {
            queries: Vec::new(),
            observations: Vec::new(),
            findings: Vec::new(),
            hypothesis_updates: vec![ResearchUpdate {
                hypothesis,
                status: HypothesisStatus::Supported,
                reason: "Two prices agree".into(),
                evidence: vec![ContentDigest::of(b"page")],
                refused: false,
            }],
            open: Vec::new(),
            gaps: Vec::new(),
            uncited: 0,
            next_step: None,
            message: None,
            tokens: None,
            memories: vec![WorkRecordRef {
                space: "home".into(),
                fact: "garden".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"text"),
                grant_revision: NonZeroU64::MIN,
                expires_at: Timestamp::MAX,
            }],
            state: ResearchState::Complete,
        };
        run.observations.push(harw_ops::workbench::agenda::ResearchSource {
            term: "price".into(),
            measurement: harw_ops::workbench::agenda::measure(
                "https://example.org/page",
                "price",
                now,
                "text/plain",
                None,
                ContentDigest::of(b"page"),
                "The price is 5",
            )
            .map_err(|_| "measurement")?,
        });
        Ok((notes, run))
    }

    #[test]
    fn a_research_with_memories_suggests_nothing_in_its_topic() -> TestResult {
        let now = Timestamp::now();
        let topic = WorkId::try_from_str("offers")?;
        let (mut notes, mut run) = survey_fixture(now)?;
        let work = WorkId::try_from_str("work")?;
        let revision = |notes: &Notebook| notes.topics().get(&topic).map(|topic| topic.revision);
        let before = revision(&notes);

        let mut entry = ended(survey()?, now, now)?;
        entry.reservation = Some(entry.runs.pop().ok_or("slot")?.reservation);
        let scope = ContentDigest::of(b"scope");
        let mut released = run.clone();
        assert!(suggest(&mut notes, &entry, &mut released, &work, now, scope)?.is_empty());
        assert_eq!(revision(&notes), before);
        assert!(released.hypothesis_updates.iter().all(|row| row.refused));

        run.memories.clear();
        let mut refused = run.clone();
        refused.hypothesis_updates[0].refused = true;
        assert!(suggest(&mut notes, &entry, &mut refused, &work, now, scope)?.is_empty());
        assert_eq!(revision(&notes), before);
        assert_eq!(suggest(&mut notes, &entry, &mut run, &work, now, scope)?.len(), 1);
        assert_ne!(revision(&notes), before);
        assert!(run.hypothesis_updates.iter().all(|row| !row.refused));
        let stored = notes.topics().get(&topic).ok_or("missing topic")?;
        assert!(stored.hypotheses[0].proposal.is_some());

        // Only the pending result of a research names its memories.
        let mut row = ended(survey()?, now, now)?;
        assert!(pending_records(&row).is_empty());
        let memories = released.memories.clone();
        row.runs[0].observation = Observation::Research(Box::new(released));
        assert!(pending_records(&row).is_empty());
        row.runs[0].inbox = Notification::Pending;
        assert_eq!(pending_records(&row), memories.as_slice());
        Ok(())
    }

    pub(in super::super) fn attach_survey(
        session: &mut Session<'_>,
        name: &str,
        now: Timestamp,
        mut result: ResearchRun,
    ) -> TestResult {
        let mut row = ended(survey()?, now.checked_add(SignedDuration::from_hours(1))?, now)?;
        row.plan.id = WorkId::try_from_str(name)?;
        let slot = row.runs.pop().ok_or("slot")?.reservation;
        row.status = Status::Scheduled;
        row.next_due = Some(slot.due_at);
        row.reservation = Some(slot);
        let work = WorkId::try_from_str("shared-work")?;
        result.memories.clear();
        let pins = suggest(
            &mut session.state.notes,
            &row,
            &mut result,
            &work,
            now,
            ContentDigest::of(b"scope"),
        )?;
        assert_eq!(pins.len(), 1);
        session.survey_sources.extend(pins);
        result.message = Some("Prices checked".into());
        row.finish(slot, work, now, Observation::Research(Box::new(result)), now)?;
        if session.state.enrolled.is_empty() {
            session.state.enrolled.push(row.binding.clone());
        }
        session.state.agenda.entries.push(row);
        Ok(())
    }

    fn survey_topic(
        session: &Session<'_>,
    ) -> TestResult<harw_knowledge::workbench::topic::ResearchTopic> {
        Ok(session
            .state
            .notes
            .topics()
            .get(&WorkId::try_from_str("offers")?)
            .ok_or("missing topic")?
            .clone())
    }

    #[test]
    fn survey_loss_paths_retire_the_exact_pending_update_once_across_restart() -> TestResult {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        use harw_ops::workbench::agenda::MAX_SCHEDULES;
        use harw_knowledge::workbench::topic::{HypothesisStatus, TopicChange};

        let now = Timestamp::now();
        let then = now.checked_sub(SignedDuration::from_hours(72))?;
        let scope = ContentDigest::of(b"scope");
        for loss in ["withdraw", "expire", "capacity", "revoked", "changed"] {
            let root = tempfile::tempdir()?;
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
            let dir = File::open(root.path())?;
            let mut session = Session::open(&dir, scope)?;
            let (mut notes, run) = survey_fixture(then)?;
            let decision = TopicChange::Review {
                hypothesis: WorkId::try_from_str("cheap")?,
                status: HypothesisStatus::Rejected,
                reason: "Owner checked".into(),
            };
            notes.change_topic(&WorkId::try_from_str("offers")?, 1, decision, then)?;
            session.state.notes = notes;
            attach_survey(&mut session, "check", then, run)?;
            let before = survey_topic(&session)?;
            assert!(before.hypotheses[0].proposal.is_some());
            session.save(Timestamp::MAX)?;
            drop(session);

            let mut session = Session::open(&dir, scope)?;
            assert_eq!(session.survey_sources.len(), 1);
            if loss != "withdraw" {
                session.state.agenda.entries[0].suppress_pending();
                session.save(Timestamp::MAX)?;
            }
            assert_eq!(survey_topic(&session)?, before);
            let state = &mut session.state;
            match loss {
                "withdraw" => {
                    let run = &mut state.agenda.entries[0].runs[0];
                    run.inbox = Notification::Withdrawn;
                    let Observation::Research(result) = &mut run.observation else {
                        return Err("missing survey".into());
                    };
                    result.forget();
                }
                "expire" => {
                    state.agenda.entries.retain(|row| !expired_check(row, now, now));
                    assert!(state.agenda.entries.is_empty());
                }
                "capacity" => {
                    for n in 1..MAX_SCHEDULES {
                        let mut other = ended(Action::Reminder, then, then)?;
                        other.plan.id = WorkId::try_from_str(format!("old-{n}"))?;
                        state.agenda.entries.push(other);
                    }
                    state.make_room(1, now);
                    assert!(state.agenda.find(&WorkId::try_from_str("check")?).is_none());
                }
                "revoked" => state.agenda.entries[0].stop(Status::Revoked),
                _ => state.agenda.entries[0].stop(Status::SourceChanged),
            }
            session.save(Timestamp::MAX)?;
            drop(session);
            let mut session = Session::open(&dir, scope)?;
            let after = survey_topic(&session)?;
            let mut expected = before.hypotheses.clone();
            expected[0].proposal = None;
            assert_eq!(after.hypotheses, expected, "{loss}");
            assert_eq!(after.revision, before.revision + 1);
            assert!(session.survey_sources.is_empty());
            session.save(Timestamp::MAX)?;
            assert_eq!(survey_topic(&session)?, after);
        }
        Ok(())
    }

    #[test]
    fn survey_replacement_survives_loss_of_same_work_on_another_schedule() -> TestResult {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let dir = File::open(root.path())?;
        let scope = ContentDigest::of(b"scope");
        let mut session = Session::open(&dir, scope)?;
        let now = Timestamp::now();
        let (notes, run) = survey_fixture(now)?;
        session.state.notes = notes;
        attach_survey(&mut session, "first", now, run.clone())?;
        session.save(Timestamp::MAX)?;
        let original = survey_topic(&session)?;
        attach_survey(&mut session, "second", now, run)?;
        let replacement = survey_topic(&session)?;
        assert_eq!(original.hypotheses, replacement.hypotheses);
        assert_eq!(session.survey_sources.len(), 2);
        session.state.agenda.entries[0].stop(Status::Revoked);
        session.save(Timestamp::MAX)?;
        assert_eq!(survey_topic(&session)?, replacement);
        assert_eq!(session.survey_sources.len(), 1);
        session.state.agenda.entries[1].stop(Status::Revoked);
        assert!(session.save_guarded(Timestamp::MAX, None, || false).is_err());
        drop(session);
        let mut session = Session::open(&dir, scope)?;
        assert_eq!(survey_topic(&session)?, replacement);
        session.state.agenda.entries[1].stop(Status::Revoked);
        session.save(Timestamp::MAX)?;
        assert!(survey_topic(&session)?.hypotheses[0].proposal.is_none());
        Ok(())
    }

    #[test]
    fn forgotten_before_first_save_never_publishes_a_pending_survey_proposal() -> TestResult {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let dir = File::open(root.path())?;
        let scope = ContentDigest::of(b"scope");
        let mut session = Session::open(&dir, scope)?;
        let now = Timestamp::now();
        let (notes, run) = survey_fixture(now)?;
        session.state.notes = notes;
        attach_survey(&mut session, "first", now, run)?;
        assert!(survey_topic(&session)?.hypotheses[0].proposal.is_some());
        let entry = &mut session.state.agenda.entries[0];
        let Observation::Research(result) = &mut entry.runs[0].observation else {
            return Err("missing survey".into());
        };
        result.forget();
        session.save(Timestamp::MAX)?;
        drop(session);
        let session = Session::open(&dir, scope)?;
        assert!(survey_topic(&session)?.hypotheses[0].proposal.is_none());
        Ok(())
    }

    #[test]
    fn a_check_follows_the_mode_the_switch_and_its_labels() -> TestResult {
        let policy = |change: fn(&mut PersonalUiaPolicy)| {
            let mut policy = PersonalUiaPolicy {
                revision: 1,
                ..PersonalUiaPolicy::default()
            };
            change(&mut policy);
            EffectivePolicy {
                status: AssistantPolicyStatus::Stored,
                stored: Some(policy),
            }
        };
        let notes = Notebook::new(AssistantScope::from_catalog_digest(ContentDigest::of(
            b"scope",
        )));
        let now = Timestamp::now();
        let recurring = ended(research(None), now, now)?;
        let requested = ended(research(Some(ContentDigest::of(b"turn"))), now, now)?;
        let health = ended(setup(), now, now)?;
        let allowed = |policy: &EffectivePolicy| {
            [&recurring, &requested, &health].map(|row| allows_check(policy, row, &notes))
        };
        assert_eq!(allowed(&policy(|_| {})), [true; 3]);
        assert_eq!(allowed(&policy(|policy| policy.paused = true)), [false; 3]);
        let off = policy(|policy| policy.settings.background = AssistantBackgroundMode::Off);
        assert_eq!(allowed(&off), [false; 3]);
        let suggest = policy(|policy| {
            policy.settings.research = harw_protocol::uia::AssistantResearchMode::SuggestOnly;
        });
        assert_eq!(allowed(&suggest), [false, true, true]);
        // The note is gone, but the term still names the topic.
        let garden = policy(|policy| policy.settings.topics = Some(vec!["garden".into()]));
        assert_eq!(allowed(&garden), [true; 3]);
        let elsewhere = policy(|policy| {
            policy.settings.sources = Some(vec!["example.org".into()]);
        });
        assert_eq!(allowed(&elsewhere), [false, false, true]);

        // A reflection follows the topic list, a briefing names no topic.
        let [briefing, reflect] = wakes();
        let (briefing, reflect) = (ended(briefing, now, now)?, ended(reflect, now, now)?);
        let allowed = |policy: &EffectivePolicy| {
            [&briefing, &reflect].map(|row| allows_check(policy, row, &notes))
        };
        assert_eq!(allowed(&policy(|_| {})), [true; 2]);
        assert_eq!(allowed(&policy(|policy| policy.paused = true)), [false; 2]);
        assert_eq!(allowed(&off), [false; 2]);
        assert_eq!(allowed(&garden), [true, false]);
        Ok(())
    }

    #[test]
    fn only_the_newest_fresh_and_published_result_may_be_told() -> TestResult {
        let now = Timestamp::now();
        let ago = |hours| now.checked_sub(SignedDuration::from_hours(hours));
        let mut source = ended(research(None), now, ago(48)?)?;
        // A first or unchanged result is no news.
        assert!(tellable(&source, now).is_none());
        source.runs[0].delta = Some(Delta::Changed);
        assert!(tellable(&source, now).is_some());
        let mut unchanged = source.runs[0].clone();
        unchanged.delta = Some(Delta::Unchanged);
        unchanged.completed_at = ago(24)?;
        unchanged.inbox = Notification::None;
        source.runs.push(unchanged);
        let changed = source.runs[0].completed_at;
        assert!(tellable(&source, now).is_some_and(|run| run.completed_at == changed));
        let end = changed.checked_add(RECORDED_AGE)?;
        assert!(tellable(&source, end).is_some());
        let later = end.checked_add(SignedDuration::from_secs(1))?;
        assert!(tellable(&source, later).is_none());

        // A newer change that is still held does not fall back to the old one.
        source.runs[1].delta = Some(Delta::Appeared);
        source.runs[1].inbox = Notification::Pending;
        assert!(tellable(&source, now).is_none());
        source.runs[1].inbox = Notification::Published;
        assert!(tellable(&source, now).is_some_and(|run| run.delta == Some(Delta::Appeared)));
        for status in [Status::Cancelled, Status::Revoked, Status::SourceChanged] {
            source.status = status;
            assert!(tellable(&source, now).is_none());
        }

        let [briefing, reflect] = wakes();
        let thought = |checkpoint| {
            Observation::Wake(harw_ops::workbench::agenda::Wake {
                until: now,
                message: Some("Two offers remain.".into()),
                checkpoint,
                sources: Vec::new(),
                tokens: None,
            })
        };
        let state = harw_ops::workbench::agenda::Checkpoint {
            revision: 1,
            progress: "Two offers remain.".into(),
            open: Vec::new(),
            next_step: None,
        };
        let mut reflect = ended(reflect, now, ago(1)?)?;
        reflect.runs[0].observation = thought(None);
        assert!(tellable(&reflect, now).is_none());
        reflect.runs[0].observation = thought(Some(state.clone()));
        assert!(tellable(&reflect, now).is_some());
        // A briefing, a setup check and a reminder never count.
        let mut briefing = ended(briefing, now, ago(1)?)?;
        briefing.runs[0].observation = thought(Some(state));
        assert!(tellable(&briefing, now).is_none());
        for action in [setup(), Action::Reminder] {
            let mut row = ended(action, now, ago(1)?)?;
            row.runs[0].delta = Some(Delta::Changed);
            assert!(tellable(&row, now).is_none());
        }
        Ok(())
    }

    #[test]
    fn retention_removes_only_settled_checks_over_age() -> TestResult {
        let now = Timestamp::now();
        let ago = |hours| now.checked_sub(SignedDuration::from_hours(hours));
        let (old, before) = (ago(24 * 40)?, ago(24 * 30)?);
        let expired = |row: &Entry| expired_check(row, before, now);
        let done = ended(research(None), old, old)?;
        assert!(expired(&done));
        assert!(expired(&ended(setup(), old, old)?));
        for action in wakes().into_iter().chain([survey()?]) {
            assert!(expired(&ended(action, Timestamp::MAX, old)?));
        }
        assert!(!expired(&ended(setup(), Timestamp::MAX, old)?));
        assert!(!expired(&ended(Action::Reminder, old, old)?));
        assert!(!expired(&ended(research(None), old, ago(24)?)?));
        // A command from the last two days could still be repeated.
        assert!(!expired_check(
            &ended(research(None), old, ago(24)?)?,
            now,
            now
        ));

        let mut active = done.clone();
        active.status = Status::Paused;
        assert!(!expired(&active));
        let mut unpublished = done.clone();
        unpublished.runs[0].inbox = Notification::Pending;
        assert!(!expired(&unpublished));
        let mut uncertain = done;
        uncertain.reservation = Some(uncertain.runs[0].reservation);
        assert!(!expired(&uncertain));
        Ok(())
    }

    #[test]
    fn the_queue_counts_only_what_is_due() -> TestResult {
        let now = Timestamp::now();
        let waiting = |hours| -> TestResult<Entry> {
            let due = now.checked_sub(SignedDuration::from_hours(hours))?;
            let mut row = ended(Action::Reminder, Timestamp::MAX, due)?;
            row.runs.clear();
            row.status = Status::Scheduled;
            row.next_due = Some(due);
            Ok(row)
        };
        // Nothing waits without a due row, and its age is then unknown.
        let done = ended(Action::Reminder, now, now)?;
        let rows = [done.clone(), waiting(-1)?];
        assert_eq!(Queue::of(&rows, now), Queue::default());

        let mut held = done;
        held.runs[0].inbox = Notification::Pending;
        let rows = [waiting(1)?, waiting(3)?, waiting(-1)?, held];
        let expected = Queue {
            size: 3,
            oldest_secs: Some(3 * 3600),
        };
        assert_eq!(Queue::of(&rows, now), expected);
        Ok(())
    }

    #[test]
    fn only_checked_results_leave_the_reminder_path() -> TestResult {
        let research = Action::Research {
            url: "https://example.org/".into(),
            term: "fixture".into(),
            source_turn: None,
            interval_seconds: 3600,
            max_runs: 1,
            notify_changes: true,
        };
        let setup = Action::SetupHealth {
            receipt: ContentDigest::of(b"receipt"),
            scope: None,
            interval_seconds: 3600,
            max_runs: 1,
            notify_changes: true,
        };
        let anniversary = Action::PersonaAnniversary {
            calendar_year: 2027,
            anchor: ContentDigest::of(b"anchor"),
            persona_revision: 1,
            quiet_from: jiff::civil::Time::midnight(),
            quiet_until: jiff::civil::Time::midnight(),
        };
        for action in wakes() {
            assert_eq!(checked_kind(&action), Some(AssistantNoticeKind::Briefing));
        }
        assert_eq!(checked_kind(&research), Some(AssistantNoticeKind::Research));
        assert_eq!(checked_kind(&setup), Some(AssistantNoticeKind::Watch));
        assert_eq!(
            checked_kind(&survey()?),
            Some(AssistantNoticeKind::Research)
        );
        assert_eq!(checked_kind(&Action::Reminder), None);
        assert_eq!(checked_kind(&anniversary), None);
        Ok(())
    }
}

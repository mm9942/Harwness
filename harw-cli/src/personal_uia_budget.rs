//! One shared daily budget for the background work of all own personal UIAs.
//!
//! The pool belongs to the verified owner scope, never to a device. It is
//! backpressure only: every ticket, grant and claim check stays with its
//! launcher. Without a configured pool nothing here reads further, waits or
//! creates a file. A scheduled check asks once and stays due, it never waits
//! here. The policy of a single assistant can narrow its own work further. It
//! is asked together with the pool, and a job starts only if both agree.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use clap::{Args, Subcommand};
use harw_job_runtime::{JobState, StoredJob};
use harw_job_store::{
    StoreError,
    owner_budget::{
        BudgetClass, BudgetDecision, BudgetError, BudgetEvidence, BudgetLease, BudgetLimits,
        BudgetRequest, BudgetSeat, FsOwnerBudgetStore, MeasuredUse, OwnerBudgetPolicy,
    },
};
use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceKey, AssistantScope};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaRecord, PolicyScope},
};
use harw_session_store::{JobListQuery, JobStore};
use harw_types::{ContentDigest, DeviceId, PermissionTier, SessionId, WorkId};
use jiff::{Timestamp, tz::TimeZone};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    chat_work_driver::remaining_wall,
    cli::GlobalArgs,
    job_worker::measured_tokens,
    output::Printer,
    personal_uia_capabilities::workspace_fingerprint,
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, active_device},
    personal_uia_policy::{self, Bound, Decision, Demand, Refusal, Reservation, Usage, Want},
    personal_uia_provision::{
        INVALID_CONFIRMATION, STORAGE_ERROR, STORE, open_private, private_child,
    },
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::load_profile,
};

const DIRECTORY: &str = "owner-budget";
const POLL: Duration = Duration::from_secs(1);
/// A worker with a replaced ticket gives up its seat on its next poll.
const SEAT_WAIT: Duration = Duration::from_secs(5);
/// Ledger ID prefix of a scheduled check, followed by its occurrence digest.
const CHECK: &str = "notebook-check-";
/// Directory of the private job records in `personal_uia_workbench/jobs.rs`.
const CHECK_RUNTIME: &str = "notebook-runtime";

#[derive(Debug, Args)]
pub struct BudgetArgs {
    /// Eigenes Owner-Gerät mit aktueller Mitgliedschaft an diesem Gateway.
    #[arg(long)]
    device: String,
    /// Persönliche UIA, über die der Besitz geprüft wird. Nötig bei mehreren Instanzen.
    /// Das Budget gilt immer für alle eigenen Instanzen.
    #[arg(long)]
    instance: Option<String>,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Zeigt Grenzen, heutigen Verbrauch, Reservierungen und wartende Aufträge.
    Status,
    /// Ersetzt alle Grenzen nach Vorschau und Bestätigung. Eine weggelassene Grenze
    /// gilt danach nicht mehr, so lässt sie sich auch wieder aufheben.
    Set(Box<SetArgs>),
}

#[derive(Debug, Args)]
struct SetArgs {
    /// IANA-Zeitzone für den Tageswechsel. Ohne Angabe bleibt die bisherige Zone,
    /// beim ersten Mal gilt die Zone dieses Systems.
    #[arg(long, value_name = "ZONE")]
    zone: Option<String>,
    /// Höchstzahl der Tokens pro Tag.
    #[arg(long, value_name = "N")]
    tokens: Option<u64>,
    /// Höchste Kosten pro Tag in US-Dollar. Erfordert --max-cost-per-mtok-usd.
    #[arg(long, value_name = "USD", value_parser = micro_usd)]
    cost_usd: Option<u64>,
    /// Oberer Preis je Million Tokens in US-Dollar. Damit werden Kosten reserviert.
    /// Gemessene Kosten sind nicht bekannt, deshalb zählt die volle Reservierung.
    #[arg(long, value_name = "USD", value_parser = micro_usd)]
    max_cost_per_mtok_usd: Option<u64>,
    /// Höchste Laufzeit aller Aufträge zusammen pro Tag in Sekunden.
    #[arg(long, value_name = "N")]
    wall_secs: Option<u64>,
    /// Höchstzahl gleichzeitig laufender Aufträge.
    #[arg(long, value_name = "N")]
    concurrency: Option<u32>,
    /// Anteil von --tokens, den Hintergrundarbeit nicht nutzen darf.
    #[arg(long, value_name = "N")]
    reserve_tokens: Option<u64>,
    /// Anteil von --cost-usd, den Hintergrundarbeit nicht nutzen darf.
    #[arg(long, value_name = "USD", value_parser = micro_usd)]
    reserve_cost_usd: Option<u64>,
    /// Anteil von --wall-secs, den Hintergrundarbeit nicht nutzen darf.
    #[arg(long, value_name = "N")]
    reserve_wall_secs: Option<u64>,
    /// Anteil von --concurrency, den Hintergrundarbeit nicht nutzen darf.
    #[arg(long, value_name = "N")]
    reserve_concurrency: Option<u32>,
    /// Zusätzliche Grenzen einer Instanz, etwa studio:tokens=500,concurrency=1.
    /// Erlaubt sind tokens, cost-usd, wall-secs und concurrency. Pro Instanz einmal angeben.
    #[arg(long, value_name = "INSTANCE:LIMITS", value_parser = quota)]
    quota: Vec<Quota>,
    /// Exakte Bestätigung der Vorschau für diese Grenzen.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Quota {
    instance: String,
    limits: BudgetLimits,
}

/// Exact decimal dollars, never a float.
pub(crate) fn micro_usd(value: &str) -> Result<u64, String> {
    let invalid = || "Gib einen Dollarbetrag mit höchstens sechs Nachkommastellen an.".to_owned();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let (whole, fraction) = value.split_once('.').unwrap_or((value, "0"));
    if !digits(whole) || !digits(fraction) || fraction.len() > 6 {
        return Err(invalid());
    }
    let whole = whole.parse::<u64>().map_err(|_| invalid())?;
    let fraction = format!("{fraction:0<6}")
        .parse::<u64>()
        .map_err(|_| invalid())?;
    whole
        .checked_mul(1_000_000)
        .and_then(|micro| micro.checked_add(fraction))
        .ok_or_else(invalid)
}

/// `None` if the limit was already given.
fn once<T>(slot: &mut Option<T>, value: T) -> Option<()> {
    slot.replace(value).is_none().then_some(())
}

fn quota(value: &str) -> Result<Quota, String> {
    let invalid = || "Erwartet INSTANCE:tokens=N,cost-usd=X,wall-secs=N,concurrency=N.".to_owned();
    let (instance, entries) = value.split_once(':').ok_or_else(invalid)?;
    let instance = AssistantInstanceId::parse(instance).map_err(|_| invalid())?;
    let mut limits = BudgetLimits::default();
    for entry in entries.split(',') {
        let (name, amount) = entry.split_once('=').ok_or_else(invalid)?;
        let accepted = match name {
            "tokens" => once(&mut limits.tokens, amount.parse().map_err(|_| invalid())?),
            "cost-usd" => once(&mut limits.cost_micro_usd, micro_usd(amount)?),
            "wall-secs" => once(
                &mut limits.wall_secs,
                amount.parse().map_err(|_| invalid())?,
            ),
            "concurrency" => once(
                &mut limits.concurrency,
                amount.parse().map_err(|_| invalid())?,
            ),
            _ => None,
        };
        accepted.ok_or_else(invalid)?;
    }
    Ok(Quota {
        instance: instance.as_str().to_owned(),
        limits,
    })
}

pub(crate) fn run(global: &GlobalArgs, args: BudgetArgs) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(&args.device).map_err(|_| "Ungültige Geräte-ID.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(&home, &device, args.instance.as_deref()))?;
    let profile =
        harw_home::profile_dir(&home, target.profile_name()).map_err(|error| error.to_string())?;
    let jobs = JobStore::new(&profile);
    let value = target
        .with_current_catalog(|_, record| {
            if active_device(target.remote_dir(), target.member())?.tier != PermissionTier::Owner {
                return Err(HostError::Revoked);
            }
            match &args.operation {
                Operation::Status => status(target.remote_dir(), record, &jobs),
                Operation::Set(change) => set(&target, record, change),
            }
        })
        .map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(&value).map_err(|_| STORAGE_ERROR)?;
    Printer::new(global.output()).value(&text, value)
}

fn status(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
    jobs: &JobStore,
) -> Result<Value, HostError> {
    let unconfigured = json!({"version": 1, "configured": false, "chat_metered": false});
    let owner = owner_id(&record.instance.scope).map_err(HostError::Storage)?;
    let Some(store) = open(remote_dir).map_err(HostError::Storage)? else {
        return Ok(unconfigured);
    };
    let scope = &record.instance.scope;
    reconcile_abandoned(remote_dir, scope, &store, &owner, None, jobs).map_err(refused)?;
    let Some(state) = store.snapshot(&owner, Timestamp::now()).map_err(refused)? else {
        return Ok(unconfigured);
    };
    let held = state
        .held
        .iter()
        .map(|(lease, abandoned)| {
            json!({
                "instance": lease.request.instance,
                "work_id": lease.request.work,
                "tokens": lease.request.tokens,
                "cost_micro_usd": lease.cost_micro_usd,
                "wall_secs": lease.request.wall_secs,
                "granted_at": lease.granted_at,
                "uncertain": abandoned,
            })
        })
        .collect::<Vec<_>>();
    let waiting = state
        .waiting
        .iter()
        .map(|(request, since, reason)| {
            json!({
                "instance": request.instance,
                "work_id": request.work,
                "since": since,
                "reason": reason,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "version": 1,
        "configured": true,
        "policy": state.policy,
        "day": state.day,
        "spent": state.spent,
        "instances": state.instances,
        "held": held,
        "waiting": waiting,
        // Chat is never refused here and does not count towards the budget yet.
        "chat_metered": false,
    }))
}

fn set(target: &Target, record: &PersonalUiaRecord, change: &SetArgs) -> Result<Value, HostError> {
    require_local_writer(target)?;
    let scope = &record.instance.scope;
    let owner = owner_id(scope).map_err(HostError::Storage)?;
    let current = match open(target.remote_dir()).map_err(HostError::Storage)? {
        Some(store) => store.policy(&owner).map_err(refused)?,
        None => None,
    };
    let expected = current.as_ref().map(|policy| policy.revision);
    let next = change.policy(current.as_ref())?;
    next.validate().map_err(refused)?;
    let index = load_profile(&open_private(target.remote_dir())?)?;
    for instance in next.quotas.keys() {
        let key = AssistantInstanceKey {
            scope: scope.clone(),
            instance_id: AssistantInstanceId::parse(instance).map_err(|_| HostError::NotFound)?,
        };
        if index.slot(&key).is_none() {
            return Err(HostError::Denied(
                "--quota nennt keine eigene persönliche UIA an diesem Gateway.".into(),
            ));
        }
    }
    let member = target.member();
    let review = serde_json::to_vec(&(
        "harw.personal-uia.owner-budget-change/v1",
        &owner,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        expected,
        &next,
    ))
    .map_err(|_| HostError::Revoked)?;
    let exact = ContentDigest::of(&review);
    let mut value = json!({
        "version": 1,
        "state": "preview",
        "previous": current,
        "next": next,
        "chat_metered": false,
    });
    match change.confirm.as_deref() {
        None => value["confirmation"] = json!(exact),
        Some(token) if token == exact.to_string() => {
            create(target.remote_dir())?
                .configure(&owner, expected, next, Timestamp::now())
                .map_err(refused)?;
            value["state"] = json!("applied");
        }
        Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    }
    Ok(value)
}

impl SetArgs {
    fn policy(&self, current: Option<&OwnerBudgetPolicy>) -> Result<OwnerBudgetPolicy, HostError> {
        let zone = self
            .zone
            .clone()
            .or_else(|| current.map(|policy| policy.zone.clone()))
            .or_else(|| TimeZone::system().iana_name().map(str::to_owned))
            .unwrap_or_else(|| "UTC".to_owned());
        let mut quotas = BTreeMap::new();
        for quota in &self.quota {
            if quotas
                .insert(quota.instance.clone(), quota.limits)
                .is_some()
            {
                return Err(HostError::Denied(
                    "Gib --quota für jede Instanz nur einmal an.".into(),
                ));
            }
        }
        Ok(OwnerBudgetPolicy {
            revision: current
                .map_or(0, |policy| policy.revision)
                .checked_add(1)
                .ok_or(HostError::Revoked)?,
            zone,
            limits: BudgetLimits {
                tokens: self.tokens,
                cost_micro_usd: self.cost_usd,
                wall_secs: self.wall_secs,
                concurrency: self.concurrency,
            },
            max_cost_per_mtok_micro_usd: self.max_cost_per_mtok_usd,
            foreground_reserve: BudgetLimits {
                tokens: self.reserve_tokens,
                cost_micro_usd: self.reserve_cost_usd,
                wall_secs: self.reserve_wall_secs,
                concurrency: self.reserve_concurrency,
            },
            quotas,
        })
    }
}

fn refused(error: BudgetError) -> HostError {
    HostError::Denied(match error {
        BudgetError::PolicyChanged => INVALID_CONFIRMATION.into(),
        BudgetError::InvalidPolicy => {
            "Ungültige Budgetgrenzen. Prüfe die Zeitzone. Jede Reserve braucht eine mindestens gleich hohe Grenze, jede Kostengrenze --max-cost-per-mtok-usd."
                .into()
        }
        BudgetError::Damaged => {
            "Der gespeicherte Budgetstand ist beschädigt. Neue Hintergrundarbeit bleibt gesperrt."
                .into()
        }
        other => format!("Das gemeinsame Budget ist nicht verfügbar: {other}."),
    })
}

fn owner_id(scope: &AssistantScope) -> Result<String, String> {
    let bytes = serde_json::to_vec(&("harw.personal-uia.owner-budget/v1", scope))
        .map_err(|_| STORAGE_ERROR)?;
    Ok(ContentDigest::of(&bytes).to_string())
}

fn open(remote_dir: &Path) -> Result<Option<FsOwnerBudgetStore>, String> {
    let path = remote_dir.join(DIRECTORY);
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(STORAGE_ERROR.into()),
        Ok(_) => {}
    }
    open_private(&path).map_err(|_| STORAGE_ERROR)?;
    // A directory which disappears here is a failure, not an absent pool.
    FsOwnerBudgetStore::open_existing_ambient(&path)
        .map_err(|error| error.to_string())?
        .map(Some)
        .ok_or_else(|| STORAGE_ERROR.into())
}

/// Only a confirmed owner change creates the directory.
fn create(remote_dir: &Path) -> Result<FsOwnerBudgetStore, HostError> {
    private_child(&open_private(remote_dir)?, DIRECTORY)?;
    FsOwnerBudgetStore::create_ambient(&remote_dir.join(DIRECTORY)).map_err(refused)
}

struct Pool {
    store: FsOwnerBudgetStore,
    owner: String,
}

impl Pool {
    /// `None` if this owner has no pool. Damaged state is an error.
    fn configured(
        remote_dir: &Path,
        instance: &AssistantInstanceKey,
    ) -> Result<Option<Self>, String> {
        let Some(store) = open(remote_dir)? else {
            return Ok(None);
        };
        let owner = owner_id(&instance.scope)?;
        let policy = store.policy(&owner).map_err(|error| error.to_string())?;
        Ok(policy.map(|_| Self { store, owner }))
    }
}

/// What the pool fixes for the policy of one instance.
pub(crate) struct PoolTerms {
    pub(crate) zone: String,
    /// Upper price per million tokens in micro dollars.
    pub(crate) price: Option<u64>,
    pub(crate) quota: Option<BudgetLimits>,
}

/// `None` without a pool of this owner. This creates and changes nothing.
pub(crate) fn pool_terms(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
) -> Result<Option<PoolTerms>, String> {
    let Some(store) = open(remote_dir)? else {
        return Ok(None);
    };
    let policy = store
        .policy(&owner_id(&instance.scope)?)
        .map_err(|error| error.to_string())?;
    Ok(policy.map(|policy| PoolTerms {
        price: policy.max_cost_per_mtok_micro_usd,
        quota: policy.quotas.get(instance.instance_id.as_str()).copied(),
        zone: policy.zone,
    }))
}

fn request(instance: &AssistantInstanceKey, job: &StoredJob) -> Result<BudgetRequest, String> {
    let prior = job.job.usage.tokens;
    let ceiling = job.job.budget.max_tokens.or_else(|| {
        // The driver applies this ceiling to a job without its own.
        harw_ops::work_driver::is_work_driver_job(job)
            .then(|| harw_plan_bridge::WorkDriveLimits::default().token_budget)
    });
    Ok(BudgetRequest {
        instance: instance.instance_id.as_str().to_owned(),
        work: job.job.id.clone(),
        attempt: job
            .lease_epoch
            .checked_add(1)
            .ok_or("The Personal UIA job has no further attempt.")?,
        class: BudgetClass::Background,
        tokens: ceiling.map(|ceiling| ceiling.saturating_sub(prior)),
        wall_secs: Some(seconds(remaining_wall(job))),
        prior_tokens: prior,
    })
}

/// Rounded up.
fn seconds(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0))
}

/// The same request for the policy of the assistant. A job does not say how
/// often it will call its model, and only its tokens can bound its cost.
fn demand(request: &BudgetRequest) -> Demand {
    let bound = |known: Option<u64>| known.map_or(Bound::Unknown, Bound::Known);
    Demand {
        model_calls: Bound::Unknown,
        tokens: bound(request.tokens),
        cost_micro_usd: Bound::Unknown,
        wall_seconds: bound(request.wall_secs),
        ..Demand::default()
    }
}

/// Refuse a job which can never fit, before any ticket or process exists.
/// This neither reserves nor waits.
pub(crate) fn preflight(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
    job: &StoredJob,
) -> Result<(), String> {
    let project = personal_uia_policy::job_project(job);
    let scope = PolicyScope {
        project: project.as_deref(),
        session: None,
    };
    preflight_in(remote_dir, instance, job, scope)
}

/// As [`preflight`] for a caller which knows the project and session. A pause
/// or a used up day is no refusal here, because [`admit_in`] waits for both.
pub(crate) fn preflight_in(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
    job: &StoredJob,
    scope: PolicyScope<'_>,
) -> Result<(), String> {
    let request = request(instance, job)?;
    if let Some(pool) = Pool::configured(remote_dir, instance)? {
        pool.store
            .check(&pool.owner, &request)
            .map_err(|error| error.to_string())?;
    }
    let policy = personal_uia_policy::Budget::open(remote_dir, instance)
        .map_err(|error| error.to_string())?;
    match policy.check(&demand(&request), Want::Work(scope)) {
        Err(refusal) if !refusal.waits() => Err(refusal.to_string()),
        _ => Ok(()),
    }
}

/// The reservation in the shared pool.
struct PoolHold {
    store: FsOwnerBudgetStore,
    lease: BudgetLease,
    _seat: BudgetSeat,
}

/// One attempt of a job in the durable record.
struct AttemptRef {
    work: WorkId,
    attempt: u64,
    prior_tokens: u64,
}

impl AttemptRef {
    fn of(request: &BudgetRequest) -> Self {
        Self {
            work: request.work.clone(),
            attempt: request.attempt,
            prior_tokens: request.prior_tokens,
        }
    }
}

/// One granted reservation. Dropping it without [`Permit::settle`] keeps the
/// charge until a later pass reconciles it with the durable job record.
#[must_use]
pub(crate) struct Permit {
    pool: Option<PoolHold>,
    policy: Option<Reservation>,
    attempt: AttemptRef,
    started: Instant,
}

/// Wait for the shared budget before any profile lane and claim. `current`
/// rechecks the launch before each attempt, and no pool lock is held during
/// it or while waiting. `None` means that no pool and no policy is configured.
pub(crate) fn admit(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
    jobs: &JobStore,
    job: &StoredJob,
    current: impl FnMut() -> Result<(), String>,
) -> Result<Option<Permit>, String> {
    let project = personal_uia_policy::job_project(job);
    let scope = PolicyScope {
        project: project.as_deref(),
        session: None,
    };
    admit_in(remote_dir, instance, jobs, job, scope, current)
}

/// As [`admit`] for a caller which knows the project and session. A paused
/// assistant or a used up day waits like a full pool. A mode or list which
/// does not cover the job ends the wait.
pub(crate) fn admit_in(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
    jobs: &JobStore,
    job: &StoredJob,
    scope: PolicyScope<'_>,
    mut current: impl FnMut() -> Result<(), String>,
) -> Result<Option<Permit>, String> {
    let pool = Pool::configured(remote_dir, instance)?;
    let policy = personal_uia_policy::Budget::open(remote_dir, instance)
        .map_err(|error| error.to_string())?;
    if pool.is_none() && !policy.has_policy() {
        return Ok(None);
    }
    // The remaining wall time shrinks. Keep one request for the whole wait,
    // so an unchanged poll does not rewrite the ledger.
    let request = request(instance, job)?;
    let demand = demand(&request);
    let want = Want::Work(scope);
    let entry = format!(
        "job-{}-{}",
        ContentDigest::of(request.work.as_str().as_bytes()),
        request.attempt
    );
    let start = Instant::now();
    let pool = match pool {
        None => None,
        Some(pool) => loop {
            current()?;
            if let Some(seat) = pool
                .store
                .seat(&request.work)
                .map_err(|error| error.to_string())?
            {
                break Some((pool, seat));
            }
            if start.elapsed() >= SEAT_WAIT {
                return Err("This Personal UIA job is already being started.".into());
            }
        },
    };
    let mut shown = None;
    let mut held_back = None;
    let mut policy_waits = |refusal: Refusal| -> Result<(), String> {
        if !refusal.waits() {
            return Err(refusal.to_string());
        }
        if held_back.replace(refusal) != Some(refusal) {
            tracing::info!(?refusal, "Personal UIA job waits for the assistant policy");
        }
        Ok(())
    };
    loop {
        if remaining_wall(job).is_zero() {
            return Err("The approved job budget elapsed before the owner budget was free.".into());
        }
        current()?;
        // Asking first keeps a held back job from taking a turn in the pool.
        if let Err(refusal) = policy.check(&demand, want) {
            policy_waits(refusal)?;
            // The entry of a crashed worker would hold the job back for good.
            if refusal != Refusal::Paused {
                policy.reclaim().map_err(|error| error.to_string())?;
            }
            std::thread::sleep(POLL.min(remaining_wall(job)));
            continue;
        }
        let lease = match &pool {
            None => None,
            Some((Pool { store, owner }, seat)) => {
                match reconcile_abandoned(
                    remote_dir,
                    &instance.scope,
                    store,
                    owner,
                    Some(seat),
                    jobs,
                )
                .and_then(|()| store.reserve(owner, seat, &request, Timestamp::now))
                {
                    Ok(BudgetDecision::Granted(lease)) => Some(lease),
                    Ok(BudgetDecision::Waiting(reason)) => {
                        if shown.replace(reason) != Some(reason) {
                            tracing::info!(
                                ?reason,
                                "Personal UIA job waits for the shared owner budget"
                            );
                        }
                        None
                    }
                    Err(BudgetError::Store(StoreError::Contended { .. })) => None,
                    Err(error) => return Err(error.to_string()),
                }
            }
        };
        if pool.is_none() || lease.is_some() {
            let refused = match policy.reserve(&entry, &demand, want) {
                Ok(Decision::Waiting(refusal)) => Ok(refusal),
                Err(error) => Err(error.to_string()),
                Ok(granted) => {
                    let policy = match granted {
                        Decision::Granted(reservation) => Some(reservation),
                        Decision::Unmetered | Decision::Waiting(_) => None,
                    };
                    let pool = match (pool, lease) {
                        (Some((pool, seat)), Some(lease)) => Some(PoolHold {
                            store: pool.store,
                            lease,
                            _seat: seat,
                        }),
                        _ => None,
                    };
                    return Ok(Some(Permit {
                        pool,
                        policy,
                        attempt: AttemptRef::of(&request),
                        started: Instant::now(),
                    }));
                }
            };
            // Nothing started, so the pool gets its turn back.
            if let (Some((pool, _)), Some(lease)) = (&pool, &lease) {
                pool.store
                    .reconcile(lease, BudgetEvidence::NeverStarted)
                    .map_err(|error| error.to_string())?;
            }
            policy_waits(refused?)?;
        }
        std::thread::sleep(POLL.min(remaining_wall(job)));
    }
}

/// Answer for one scheduled check.
pub(crate) enum CheckBudget {
    /// No pool is configured.
    Unmetered,
    /// Nothing is reserved. The occurrence stays due.
    Waiting,
    Reserved(Box<Permit>),
}

/// Ask once for one scheduled check, before its calendar entry is saved and
/// its job is claimed. `occurrence` stays the same across polls and restarts.
/// The caller holds its notebook locks, so there is no wait for a turn.
pub(crate) fn reserve_check(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
    jobs: &JobStore,
    occurrence: ContentDigest,
    wall: Duration,
) -> Result<CheckBudget, String> {
    // A check never calls a model.
    reserve_due(remote_dir, instance, jobs, occurrence, wall, 0)
}

/// As [`reserve_check`] for one wake, with the upper bound of its model call.
pub(crate) fn reserve_wake(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
    jobs: &JobStore,
    occurrence: ContentDigest,
    wall: Duration,
    tokens: u64,
) -> Result<CheckBudget, String> {
    reserve_due(remote_dir, instance, jobs, occurrence, wall, tokens)
}

fn reserve_due(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
    jobs: &JobStore,
    occurrence: ContentDigest,
    wall: Duration,
    tokens: u64,
) -> Result<CheckBudget, String> {
    let Some(Pool { store, owner }) = Pool::configured(remote_dir, instance)? else {
        return Ok(CheckBudget::Unmetered);
    };
    let request = BudgetRequest {
        instance: instance.instance_id.as_str().to_owned(),
        work: WorkId::from_str(format!("{CHECK}{occurrence}")),
        attempt: 1,
        class: BudgetClass::Background,
        tokens: Some(tokens),
        wall_secs: Some(seconds(wall)),
        prior_tokens: 0,
    };
    let ask = || -> Result<Option<(BudgetLease, BudgetSeat)>, BudgetError> {
        // Another process runs this occurrence.
        let Some(seat) = store.seat(&request.work)? else {
            return Ok(None);
        };
        reconcile_abandoned(
            remote_dir,
            &instance.scope,
            &store,
            &owner,
            Some(&seat),
            jobs,
        )?;
        match store.reserve(&owner, &seat, &request, Timestamp::now)? {
            BudgetDecision::Granted(lease) => Ok(Some((lease, seat))),
            BudgetDecision::Waiting(reason) => {
                tracing::debug!(?reason, "scheduled check waits for the shared owner budget");
                Ok(None)
            }
        }
    };
    let answer = ask();
    match answer {
        Ok(Some((lease, seat))) => Ok(CheckBudget::Reserved(Box::new(Permit {
            attempt: AttemptRef::of(&request),
            pool: Some(PoolHold {
                store,
                lease,
                _seat: seat,
            }),
            // The scheduler asks the policy itself.
            policy: None,
            started: Instant::now(),
        }))),
        Ok(None) => Ok(CheckBudget::Waiting),
        // The next pass asks again. The owner may also change the limits.
        Err(
            error @ (BudgetError::Store(StoreError::Contended { .. })
            | BudgetError::Uncertain
            | BudgetError::NeverFits
            | BudgetError::Unbounded
            | BudgetError::LedgerFull),
        ) => {
            tracing::debug!(%error, "scheduled check stays due");
            Ok(CheckBudget::Waiting)
        }
        Err(error) => Err(error.to_string()),
    }
}

impl Permit {
    /// Charge the finished attempt once and release the rest. Uncertain use
    /// keeps the whole reservation.
    pub(crate) fn settle(self, jobs: &JobStore) {
        let elapsed = Some(self.started.elapsed());
        let Some(evidence) = judge_attempt(jobs, &self.attempt, elapsed) else {
            tracing::warn!("Personal UIA job use is uncertain, its owner budget stays reserved");
            if let Some(policy) = self.policy {
                policy.settle(Usage::default());
            }
            return;
        };
        self.close(evidence);
    }

    /// Charge a scheduled check once. Its attempt ran in this process and is
    /// over, recorded or not.
    pub(crate) fn settle_check(self) {
        let used = MeasuredUse {
            tokens: Some(0),
            cost_micro_usd: None,
            wall_secs: Some(seconds(self.started.elapsed())),
        };
        self.close(BudgetEvidence::Ended(used));
    }

    /// Charge a wake once. `None` is unknown use and keeps the reserved
    /// amount. Zero tokens mean that nothing was sent, so nothing was spent.
    pub(crate) fn settle_wake(self, tokens: Option<u64>) {
        let used = MeasuredUse {
            tokens,
            cost_micro_usd: (tokens == Some(0)).then_some(0),
            wall_secs: Some(seconds(self.started.elapsed())),
        };
        self.close(BudgetEvidence::Ended(used));
    }

    /// Give back the reservation of an attempt which was never claimed.
    pub(crate) fn release(self) {
        self.close(BudgetEvidence::NeverStarted);
    }

    fn close(self, evidence: BudgetEvidence) {
        if let Some(pool) = &self.pool
            && let Err(error) = pool.store.reconcile(&pool.lease, evidence)
        {
            tracing::warn!(%error, "could not settle the owner budget of a Personal UIA job");
        }
        match (self.policy, evidence) {
            (None, _) => {}
            (Some(policy), BudgetEvidence::NeverStarted) => policy.release(),
            (Some(policy), BudgetEvidence::Ended(used)) => policy.settle(Usage {
                tokens: used.tokens,
                cost_micro_usd: used.cost_micro_usd,
                wall_seconds: used.wall_secs,
                ..Usage::default()
            }),
        }
    }
}

/// Only the durable job record decides. `elapsed` is known to the process
/// which ran the attempt, and `None` for an entry left behind by another one.
fn judge(
    jobs: &JobStore,
    lease: &BudgetLease,
    elapsed: Option<Duration>,
) -> Option<BudgetEvidence> {
    judge_attempt(jobs, &AttemptRef::of(&lease.request), elapsed)
}

fn judge_attempt(
    jobs: &JobStore,
    attempt: &AttemptRef,
    elapsed: Option<Duration>,
) -> Option<BudgetEvidence> {
    let work = &attempt.work;
    let row = jobs.get(work).ok()?;
    let unknown = MeasuredUse::default();
    if row.lease_epoch < attempt.attempt {
        return Some(BudgetEvidence::NeverStarted);
    }
    if row.lease_epoch > attempt.attempt {
        return Some(BudgetEvidence::Ended(unknown));
    }
    if row.job.state != JobState::Running {
        return Some(BudgetEvidence::Ended(MeasuredUse {
            // The record is cumulative. Earlier attempts are already charged.
            tokens: measured_tokens(jobs, work)
                .and_then(|total| total.checked_sub(attempt.prior_tokens)),
            cost_micro_usd: None,
            wall_secs: elapsed.map(seconds),
        }));
    }
    let expired = row
        .lease
        .as_ref()
        .is_some_and(|lease| lease.is_expired(Timestamp::now()));
    (elapsed.is_none() && expired).then_some(BudgetEvidence::Ended(unknown))
}

/// Ledger entry of a scheduled check, not of a job in the profile store.
fn is_check(work: &WorkId) -> bool {
    work.as_str()
        .strip_prefix(CHECK)
        .is_some_and(|rest| rest.parse::<ContentDigest>().is_ok())
}

/// Private job records of the instance which held this check. `None` if the
/// instance is unknown.
fn check_runtime(
    remote_dir: &Path,
    scope: &AssistantScope,
    lease: &BudgetLease,
) -> Option<PathBuf> {
    let key = AssistantInstanceKey {
        scope: scope.clone(),
        instance_id: AssistantInstanceId::parse(&lease.request.instance).ok()?,
    };
    let index = load_profile(&open_private(remote_dir).ok()?).ok()?;
    let root = index.slot(&key)?.relative_root(&key).ok()?;
    Some(remote_dir.join(STORE).join(root).join(CHECK_RUNTIME))
}

/// The free seat shows that the only process which could run the check is
/// gone. The private records must also show no attempt with a live lease. The
/// ledger does not know the job ID, so any live attempt of the instance keeps
/// the reservation. The unknown wall time then charges all of it. The listing
/// skips single damaged records, which is safe only because of the free seat.
fn ended_check(runtime: &Path) -> Option<BudgetEvidence> {
    let running = JobStore::new(runtime)
        .list(&JobListQuery {
            states: Some(vec![JobState::Running]),
            ..JobListQuery::default()
        })
        .ok()?;
    let now = Timestamp::now();
    let over = running.next_cursor.is_none()
        && running.jobs.iter().all(|row| {
            row.lease
                .as_ref()
                .is_some_and(|lease| lease.is_expired(now))
        });
    over.then_some(BudgetEvidence::Ended(MeasuredUse {
        tokens: Some(0),
        ..MeasuredUse::default()
    }))
}

/// Private job records of this owner's team and peer work. Absent or unsafe
/// directories are skipped, so their reservations stay held.
fn private_stores(remote_dir: &Path, scope: &AssistantScope) -> Vec<JobStore> {
    [
        ("harw.team.owner/v1", "personal-uia-teams", Some("ledger")),
        ("harw.peer-work.owner/v1", "personal-uia-peer-v1", None),
    ]
    .into_iter()
    .filter_map(|(domain, root, child)| {
        let owner = ContentDigest::of(&serde_json::to_vec(&(domain, scope)).ok()?);
        let mut path = remote_dir.join(root).join(owner.to_string());
        if let Some(child) = child {
            path.push(child);
        }
        open_private(&path).ok()?;
        Some(JobStore::new(&path))
    })
    .collect()
}

fn reconcile_abandoned(
    remote_dir: &Path,
    scope: &AssistantScope,
    store: &FsOwnerBudgetStore,
    owner: &str,
    own: Option<&BudgetSeat>,
    jobs: &JobStore,
) -> Result<(), BudgetError> {
    for lease in store.abandoned(owner, own)? {
        let evidence = if is_check(&lease.request.work) {
            check_runtime(remote_dir, scope, &lease)
                .and_then(|runtime| ended_check(&runtime))
                .map(|evidence| match evidence {
                    // A lost wake may have reached the model.
                    BudgetEvidence::Ended(used) if lease.request.tokens != Some(0) => {
                        BudgetEvidence::Ended(MeasuredUse {
                            tokens: None,
                            ..used
                        })
                    }
                    other => other,
                })
        } else {
            judge(jobs, &lease, None).or_else(|| {
                private_stores(remote_dir, scope)
                    .iter()
                    .find_map(|jobs| judge(jobs, &lease, None))
            })
        };
        let Some(evidence) = evidence else {
            continue;
        };
        match store.reconcile(&lease, evidence) {
            // Another process has settled the same entry.
            Ok(()) | Err(BudgetError::StaleLease) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Owner of a personal WorkDriver job, read from its launch-bound origin. The
/// digest is already checked. The full authority check follows separately.
pub(crate) struct WorkOwner {
    remote_dir: PathBuf,
    instance: AssistantInstanceKey,
    /// `None` if this process cannot prove the project of the job.
    project: Option<String>,
    session: Option<SessionId>,
}

#[derive(Deserialize)]
struct RouteView {
    work: RouteWork,
}

#[derive(Deserialize)]
struct RouteWork {
    instance: AssistantInstanceKey,
    #[serde(default)]
    session: Option<SessionId>,
    #[serde(default)]
    workspace: Option<ContentDigest>,
}

/// A WorkDriver job does not record its root. The launcher and the worker run
/// in it, and only the fingerprint approved with the job proves that.
fn proven_project(profile_root: &Path, approved: ContentDigest) -> Option<String> {
    let home = profile_root.parent()?.parent()?;
    let cwd = std::env::current_dir().ok()?.canonicalize().ok()?;
    (workspace_fingerprint(home, &cwd).ok()? == approved)
        .then(|| personal_uia_policy::project_id(&cwd))
}

impl WorkOwner {
    /// `None` without any budget directory and without a policy. The origin
    /// is not read if this profile has no personal store either.
    pub(crate) fn from_route(profile_root: &Path, bytes: &[u8]) -> Result<Option<Self>, String> {
        let remote_dir = profile_root.join(STATE_DIR_NAME).join("remote");
        let pool = open(&remote_dir)?.is_some();
        let store = match remote_dir.join(STORE).symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(_) => return Err(STORAGE_ERROR.into()),
            Ok(_) => true,
        };
        if !pool && !store {
            return Ok(None);
        }
        let view: RouteView =
            serde_json::from_slice(bytes).map_err(|_| "Invalid WorkDriver personal origin.")?;
        let RouteWork {
            instance,
            session,
            workspace,
        } = view.work;
        if !pool
            && !personal_uia_policy::Budget::open(&remote_dir, &instance)
                .map_err(|error| error.to_string())?
                .has_policy()
        {
            return Ok(None);
        }
        Ok(Some(Self {
            remote_dir,
            instance,
            project: workspace.and_then(|digest| proven_project(profile_root, digest)),
            session,
        }))
    }

    fn scope(&self) -> PolicyScope<'_> {
        PolicyScope {
            project: self.project.as_deref(),
            session: self.session.as_ref(),
        }
    }

    pub(crate) fn preflight(&self, job: &StoredJob) -> Result<(), String> {
        preflight_in(&self.remote_dir, &self.instance, job, self.scope())
    }

    pub(crate) fn admit(
        &self,
        jobs: &JobStore,
        job: &StoredJob,
        current: impl FnMut() -> Result<(), String>,
    ) -> Result<Option<Permit>, String> {
        let (remote_dir, instance) = (&self.remote_dir, &self.instance);
        admit_in(remote_dir, instance, jobs, job, self.scope(), current)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use harw_job_runtime::{
        Budget, BudgetUsage, Job, JobKind, JobOutcome, JobScope, LeaseToken, RetryPolicy,
    };
    use harw_session_store::{ClaimRequest, CompleteRequest};
    use harw_types::{ApprovalActor, NodeId, TenantId, WorkspaceId};
    use jiff::SignedDuration;

    use super::*;
    use crate::{
        personal_uia_policy::tests as policy_fixture,
        session_serve_remote::personal_uia::{CONFIG_FILE, Config},
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn instance() -> TestResult<AssistantInstanceKey> {
        Ok(AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("fixture-gateway")?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::from_str("fixture-tenant"),
                user_id: "fixture-owner".into(),
            },
            instance_id: AssistantInstanceId::parse("studio").map_err(|_| "fixture instance")?,
        })
    }

    fn admitted(jobs: &JobStore, id: &str, at: Timestamp) -> TestResult<StoredJob> {
        let mut job = Job::new(
            WorkId::from_str(id),
            JobKind::Custom("budget_fixture".into()),
            Budget {
                max_tokens: Some(500),
                max_wall: Some(SignedDuration::from_secs(3600)),
                max_tool_calls: None,
            },
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            at,
        );
        job.mark_ready(at)?;
        let record = StoredJob {
            job,
            scope: JobScope::new(
                TenantId::from_str("fixture-tenant"),
                WorkspaceId::from_str("project"),
                ApprovalActor::Operator { id: "owner".into() },
            ),
            input: json!({}),
            submitted_at: at,
            not_before: at,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        };
        jobs.admit(&record)?;
        Ok(jobs.get(&record.job.id)?)
    }

    fn claim(jobs: &JobStore, id: &str, now: Timestamp) -> TestResult<LeaseToken> {
        let request = ClaimRequest {
            worker_id: "budget-fixture".into(),
            lease_ttl: SignedDuration::from_secs(60),
            now,
        };
        Ok(jobs.claim(&WorkId::from_str(id), &request)?.token)
    }

    fn finish(jobs: &JobStore, token: LeaseToken, tokens: u64) -> TestResult {
        let work = token.work_id.clone();
        let usage = BudgetUsage {
            tokens,
            ..BudgetUsage::default()
        };
        jobs.record_usage(&work, &token, &usage)?;
        jobs.complete(
            &work,
            &CompleteRequest {
                token,
                completed_at: Timestamp::now(),
                outcome: JobOutcome::Succeeded { result: json!({}) },
            },
        )?;
        Ok(())
    }

    fn lease(id: &str, attempt: u64, prior_tokens: u64) -> BudgetLease {
        BudgetLease {
            owner: "owner".into(),
            epoch: 1,
            policy_revision: 1,
            request: BudgetRequest {
                instance: "studio".into(),
                work: WorkId::from_str(id),
                attempt,
                class: BudgetClass::Background,
                tokens: Some(500),
                wall_secs: Some(60),
                prior_tokens,
            },
            cost_micro_usd: None,
            granted_at: Timestamp::now(),
        }
    }

    fn ended(tokens: Option<u64>, wall_secs: Option<u64>) -> Option<BudgetEvidence> {
        Some(BudgetEvidence::Ended(MeasuredUse {
            tokens,
            cost_micro_usd: None,
            wall_secs,
        }))
    }

    #[test]
    fn only_the_durable_job_record_decides_about_a_reservation() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let ran = Some(Duration::from_millis(1_500));
        assert_eq!(judge(&jobs, &lease("absent", 1, 0), ran), None);

        admitted(&jobs, "job", Timestamp::now())?;
        for elapsed in [ran, None] {
            assert_eq!(
                judge(&jobs, &lease("job", 1, 0), elapsed),
                Some(BudgetEvidence::NeverStarted)
            );
        }
        let token = claim(&jobs, "job", Timestamp::now())?;
        for elapsed in [ran, None] {
            // A live lease keeps the reservation.
            assert_eq!(judge(&jobs, &lease("job", 1, 0), elapsed), None);
            assert_eq!(
                judge(&jobs, &lease("job", 0, 0), elapsed),
                ended(None, None)
            );
            assert_eq!(
                judge(&jobs, &lease("job", 2, 0), elapsed),
                Some(BudgetEvidence::NeverStarted)
            );
        }
        finish(&jobs, token, 70)?;
        assert_eq!(
            judge(&jobs, &lease("job", 1, 20), ran),
            ended(Some(50), Some(2))
        );
        assert_eq!(
            judge(&jobs, &lease("job", 1, 20), None),
            ended(Some(50), None)
        );
        assert_eq!(judge(&jobs, &lease("job", 1, 71), None), ended(None, None));

        let past = Timestamp::UNIX_EPOCH;
        admitted(&jobs, "lost", past)?;
        claim(&jobs, "lost", past)?;
        assert_eq!(judge(&jobs, &lease("lost", 1, 0), ran), None);
        assert_eq!(judge(&jobs, &lease("lost", 1, 0), None), ended(None, None));
        Ok(())
    }

    #[test]
    fn without_a_pool_nothing_is_checked_or_created() -> TestResult {
        let temp = tempfile::tempdir()?;
        let jobs = JobStore::new(temp.path());
        let job = admitted(&jobs, "job", Timestamp::now())?;
        let remote = temp.path().join("remote");
        std::fs::create_dir(&remote)?;
        let mut calls = 0;
        let permit = admit(&remote, &instance()?, &jobs, &job, || {
            calls += 1;
            Err("must not be called".into())
        })?;
        assert!(permit.is_none());
        assert_eq!(calls, 0);
        preflight(&remote, &instance()?, &job)?;
        assert!(WorkOwner::from_route(temp.path(), b"not read")?.is_none());
        assert_eq!(std::fs::read_dir(&remote)?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_configured_pool_is_charged_once_with_the_measured_use() -> TestResult {
        let temp = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let remote = temp.path();
        let jobs = JobStore::new(remote);
        let job = admitted(&jobs, "job", Timestamp::now())?;
        let key = instance()?;
        let owner = owner_id(&key.scope)?;
        let policy = |revision, tokens| OwnerBudgetPolicy {
            revision,
            zone: "UTC".into(),
            limits: BudgetLimits {
                tokens: Some(tokens),
                ..BudgetLimits::default()
            },
            max_cost_per_mtok_micro_usd: None,
            foreground_reserve: BudgetLimits::default(),
            quotas: BTreeMap::new(),
        };
        let store = create(remote)?;
        store.configure(&owner, None, policy(1, 499), Timestamp::now())?;
        assert!(preflight(remote, &key, &job).is_err());
        assert!(admit(remote, &key, &jobs, &job, || Ok(())).is_err());
        store.configure(&owner, Some(1), policy(2, 1_000), Timestamp::now())?;
        preflight(remote, &key, &job)?;
        assert!(admit(remote, &key, &jobs, &job, || Err("revoked".into())).is_err());

        let permit = admit(remote, &key, &jobs, &job, || Ok(()))?.ok_or("no reservation")?;
        let now = Timestamp::now();
        let state = store.snapshot(&owner, now)?.ok_or("no pool")?;
        assert_eq!(state.held.len(), 1);
        assert_eq!(state.held[0].0.request.tokens, Some(500));
        let token = claim(&jobs, "job", now)?;
        finish(&jobs, token, 70)?;
        permit.settle(&jobs);
        reconcile_abandoned(remote, &key.scope, &store, &owner, None, &jobs)?;
        let state = store.snapshot(&owner, Timestamp::now())?.ok_or("no pool")?;
        assert!(state.held.is_empty() && state.waiting.is_empty());
        assert_eq!((state.spent.jobs, state.spent.tokens), (1, 70));
        assert_eq!(state.spent.cost_unmeasured, 1);
        Ok(())
    }

    const WALL: Duration = Duration::from_secs(45);

    #[test]
    fn an_assistant_policy_alone_reserves_and_settles_a_job() -> TestResult {
        let (_root, remote, record) = policy_fixture::instance()?;
        let jobs = JobStore::new(&remote);
        let job = admitted(&jobs, "job", Timestamp::now())?;
        let key = &record.instance;
        assert!(admit(&remote, key, &jobs, &job, || Err("not called".into()))?.is_none());

        policy_fixture::store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(499);
        })?;
        assert!(preflight(&remote, key, &job).is_err());
        assert!(admit(&remote, key, &jobs, &job, || Ok(())).is_err());
        policy_fixture::store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(550);
        })?;
        preflight(&remote, key, &job)?;
        let permit = admit(&remote, key, &jobs, &job, || Ok(()))?.ok_or("no reservation")?;
        assert!(permit.pool.is_none() && permit.policy.is_some());
        let token = claim(&jobs, "job", Timestamp::now())?;
        finish(&jobs, token, 70)?;
        permit.settle(&jobs);

        // 480 tokens are left, so the next job of 500 waits for its next day.
        let next = admitted(&jobs, "next", Timestamp::now())?;
        preflight(&remote, key, &next)?;
        let mut rounds = 0;
        let waited = admit(&remote, key, &jobs, &next, || {
            rounds += 1;
            if rounds > 1 {
                return Err("cancelled".into());
            }
            Ok(())
        });
        assert_eq!(waited.err().as_deref(), Some("cancelled"));

        // A mode or list which excludes the work never waits.
        policy_fixture::store_policy(&remote, &record, |policy| {
            policy.settings.sessions = Some(vec![record.canonical_session.clone()]);
        })?;
        assert!(preflight(&remote, key, &next).is_err());
        let own = PolicyScope {
            project: None,
            session: Some(&record.canonical_session),
        };
        preflight_in(&remote, key, &next, own)?;
        Ok(())
    }

    #[test]
    fn a_job_reclaims_the_assistant_budget_of_a_crashed_worker() -> TestResult {
        let (_root, remote, record) = policy_fixture::instance()?;
        let jobs = JobStore::new(&remote);
        let key = &record.instance;
        policy_fixture::store_policy(&remote, &record, |policy| {
            policy.settings.budget.concurrent = Some(1);
        })?;
        let lost = admitted(&jobs, "lost", Timestamp::now())?;
        drop(admit(&remote, key, &jobs, &lost, || Ok(()))?.ok_or("no reservation")?);

        let next = admitted(&jobs, "next", Timestamp::now())?;
        let mut rounds = 0;
        let permit = admit(&remote, key, &jobs, &next, || {
            rounds += 1;
            if rounds > 5 {
                return Err("still held back".into());
            }
            Ok(())
        })?;
        permit.ok_or("no reservation")?.release();
        Ok(())
    }

    #[test]
    fn a_job_held_back_by_its_assistant_takes_no_place_in_the_pool() -> TestResult {
        let (_root, remote, record) = policy_fixture::instance()?;
        let jobs = JobStore::new(&remote);
        let job = admitted(&jobs, "job", Timestamp::now())?;
        let key = &record.instance;
        let pool = pool(
            &remote,
            key,
            BudgetLimits {
                concurrency: Some(1),
                ..BudgetLimits::default()
            },
        )?;
        policy_fixture::store_policy(&remote, &record, |policy| policy.paused = true)?;
        // A pause is no refusal of the start itself.
        preflight(&remote, key, &job)?;
        let mut rounds = 0;
        let waited = admit(&remote, key, &jobs, &job, || {
            rounds += 1;
            // The first call belongs to the seat of the job.
            if rounds > 2 {
                return Err("cancelled".into());
            }
            Ok(())
        });
        assert_eq!(waited.err().as_deref(), Some("cancelled"));
        let held = state(&pool)?;
        assert!(held.held.is_empty() && held.waiting.is_empty());

        policy_fixture::store_policy(&remote, &record, |_| {})?;
        let permit = admit(&remote, key, &jobs, &job, || Ok(()))?.ok_or("no reservation")?;
        assert!(permit.pool.is_some() && permit.policy.is_some());
        assert_eq!(state(&pool)?.held.len(), 1);
        // The job was never claimed.
        permit.settle(&jobs);
        assert!(state(&pool)?.held.is_empty());
        Ok(())
    }

    fn private_dir() -> TestResult<tempfile::TempDir> {
        Ok(tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?)
    }

    fn pool(remote: &Path, key: &AssistantInstanceKey, limits: BudgetLimits) -> TestResult<Pool> {
        let pool = Pool {
            store: create(remote)?,
            owner: owner_id(&key.scope)?,
        };
        let policy = OwnerBudgetPolicy {
            revision: 1,
            zone: "UTC".into(),
            limits,
            max_cost_per_mtok_micro_usd: None,
            foreground_reserve: BudgetLimits::default(),
            quotas: BTreeMap::new(),
        };
        pool.store
            .configure(&pool.owner, None, policy, Timestamp::now())?;
        Ok(pool)
    }

    fn state(pool: &Pool) -> TestResult<harw_job_store::owner_budget::BudgetSnapshot> {
        Ok(pool
            .store
            .snapshot(&pool.owner, Timestamp::now())?
            .ok_or("no pool")?)
    }

    fn reserved(budget: CheckBudget) -> TestResult<Box<Permit>> {
        match budget {
            CheckBudget::Reserved(permit) => Ok(permit),
            CheckBudget::Unmetered => Err("no pool".into()),
            CheckBudget::Waiting => Err("still waiting".into()),
        }
    }

    #[test]
    fn a_check_without_a_pool_is_unmetered_and_creates_nothing() -> TestResult {
        let temp = private_dir()?;
        let jobs = JobStore::new(temp.path());
        let first = ContentDigest::of(b"first");
        let budget = reserve_check(temp.path(), &instance()?, &jobs, first, WALL)?;
        assert!(matches!(budget, CheckBudget::Unmetered));
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_check_waits_without_a_place_and_is_charged_once() -> TestResult {
        let temp = private_dir()?;
        let remote = temp.path();
        let jobs = JobStore::new(remote);
        let key = instance()?;
        let pool = pool(
            remote,
            &key,
            BudgetLimits {
                tokens: Some(0),
                concurrency: Some(1),
                ..BudgetLimits::default()
            },
        )?;
        let check = |name: &str| {
            let occurrence = ContentDigest::of(name.as_bytes());
            reserve_check(remote, &key, &jobs, occurrence, WALL)
        };

        let first = reserved(check("first")?)?;
        assert!(matches!(check("second")?, CheckBudget::Waiting));
        let held = state(&pool)?;
        assert_eq!(held.held.len(), 1);
        assert!(is_check(&held.held[0].0.request.work));
        assert!(held.waiting.is_empty());
        first.settle_check();

        let second = reserved(check("second")?)?;
        let spent = state(&pool)?.spent;
        assert_eq!((spent.jobs, spent.tokens), (1, 0));
        assert_eq!((spent.tokens_unmeasured, spent.wall_unmeasured), (0, 0));
        assert!(spent.wall_secs <= 45);
        second.release();
        let after = state(&pool)?;
        assert_eq!(after.spent, spent);
        assert!(after.held.is_empty());
        Ok(())
    }

    #[test]
    fn an_unresolved_or_oversized_check_waits_and_damage_refuses() -> TestResult {
        let temp = private_dir()?;
        let remote = temp.path();
        let jobs = JobStore::new(remote);
        let key = instance()?;
        let pool = pool(
            remote,
            &key,
            BudgetLimits {
                wall_secs: Some(60),
                ..BudgetLimits::default()
            },
        )?;
        let check = |name: &str, wall: Duration| {
            let occurrence = ContentDigest::of(name.as_bytes());
            reserve_check(remote, &key, &jobs, occurrence, wall)
        };
        assert!(matches!(
            check("large", Duration::from_secs(61))?,
            CheckBudget::Waiting
        ));

        // The profile index does not know the instance.
        drop(reserved(check("first", WALL)?)?);
        reconcile_abandoned(remote, &key.scope, &pool.store, &pool.owner, None, &jobs)?;
        assert!(matches!(check("first", WALL)?, CheckBudget::Waiting));
        let held = state(&pool)?;
        assert_eq!(held.held.len(), 1);
        assert!(held.held[0].1);
        assert_eq!(held.spent.jobs, 0);

        let ledger = remote
            .join(DIRECTORY)
            .join(format!("pool-{}.json", pool.owner));
        assert!(ledger.is_file());
        std::fs::write(ledger, b"{}")?;
        assert!(check("first", WALL).is_err());
        Ok(())
    }

    #[test]
    fn an_abandoned_check_is_charged_in_full_after_its_lease() -> TestResult {
        let temp = private_dir()?;
        let remote = temp.path();
        let profile = JobStore::new(remote);
        let key = instance()?;
        let config = remote.join(CONFIG_FILE);
        std::fs::write(
            &config,
            serde_json::to_vec(&Config {
                version: 1,
                owner: key.scope.clone(),
                instance: key.instance_id.clone(),
            })?,
        )?;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600))?;
        let pool = pool(
            remote,
            &key,
            BudgetLimits {
                concurrency: Some(1),
                ..BudgetLimits::default()
            },
        )?;
        let first = ContentDigest::of(b"first");
        let check = || reserve_check(remote, &key, &profile, first, WALL);
        let runtime = remote.join(STORE).join(CHECK_RUNTIME);
        std::fs::create_dir_all(&runtime)?;
        let private = JobStore::new(&runtime);
        admitted(&private, "job", Timestamp::now())?;
        let token = claim(&private, "job", Timestamp::now())?;

        drop(reserved(check()?)?);
        assert!(matches!(check()?, CheckBudget::Waiting));
        assert_eq!(state(&pool)?.held.len(), 1);

        finish(&private, token, 0)?;
        let again = reserved(check()?)?;
        let spent = state(&pool)?.spent;
        assert_eq!((spent.jobs, spent.tokens, spent.wall_secs), (1, 0, 45));
        assert_eq!((spent.tokens_unmeasured, spent.wall_unmeasured), (0, 1));
        again.release();
        Ok(())
    }

    #[test]
    fn a_live_private_attempt_keeps_the_check_reserved() -> TestResult {
        let temp = tempfile::tempdir()?;
        let over = ended(Some(0), None);
        let absent = temp.path().join("absent");
        assert_eq!(ended_check(&absent), over);
        assert!(!absent.exists());

        let jobs = JobStore::new(temp.path());
        let past = Timestamp::UNIX_EPOCH;
        admitted(&jobs, "lost", past)?;
        claim(&jobs, "lost", past)?;
        assert_eq!(ended_check(temp.path()), over);
        admitted(&jobs, "job", Timestamp::now())?;
        let token = claim(&jobs, "job", Timestamp::now())?;
        assert_eq!(ended_check(temp.path()), None);
        finish(&jobs, token, 0)?;
        assert_eq!(ended_check(temp.path()), over);
        Ok(())
    }

    #[test]
    fn dollar_amounts_and_quotas_are_exact() -> TestResult {
        for (text, micro) in [
            ("0", 0),
            ("12", 12_000_000),
            ("1.5", 1_500_000),
            ("0.000001", 1),
        ] {
            assert_eq!(micro_usd(text)?, micro);
        }
        for text in [
            "",
            ".5",
            "1.",
            "-1",
            "+1",
            "1,5",
            "1e3",
            "0.0000001",
            "18446744073709551615",
        ] {
            assert!(micro_usd(text).is_err(), "{text}");
        }
        assert_eq!(
            quota("studio:tokens=500,cost-usd=1.25,wall-secs=60,concurrency=2")?,
            Quota {
                instance: "studio".into(),
                limits: BudgetLimits {
                    tokens: Some(500),
                    cost_micro_usd: Some(1_250_000),
                    wall_secs: Some(60),
                    concurrency: Some(2),
                },
            }
        );
        for text in [
            "studio",
            "studio:",
            ":tokens=1",
            "studio:tokens",
            "studio:tokens=-1",
            "studio:tokens=1,tokens=2",
            "studio:calls=1",
        ] {
            assert!(quota(text).is_err(), "{text}");
        }
        Ok(())
    }
}

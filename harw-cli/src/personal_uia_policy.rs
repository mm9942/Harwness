//! Owner policy of a personal instance: what its background work may do, how
//! much it may use each day and how long its records stay. A policy only
//! narrows. Every grant, enrollment, approval, ticket and claim check stays
//! where it is, and a reply is only asked about the daily limits before it
//! starts.
//!
//! Without a stored policy nothing here reads further, waits, locks or creates
//! a file. An unreadable policy stops background work, but never conversation,
//! reading, cancelling or a requested reminder.

use std::{
    collections::HashMap,
    fs::File,
    os::fd::AsFd as _,
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use harw_fsutil::open_dir_at;
use harw_job_runtime::StoredJob;
use harw_plan_bridge::cycle_job::{IntentCycleJobInput, is_intent_cycle_job};
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantInstanceKey, AssistantPolicyStatus, AssistantResearchMode,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaPolicy, PersonalUiaRecord, PolicyScope},
};
use jiff::{SignedDuration, Timestamp};

use crate::{
    personal_uia_grant::Target,
    personal_uia_provision::{STORE, open_private},
};

mod access;
mod change;
mod command;
mod ledger;
mod remote;
mod storage;

pub use command::PolicyArgs;
pub(crate) use command::run;
pub(crate) use ledger::{
    Bound, Budget, Decision, Demand, Refusal, Reservation, Usage, Want, price_of,
};
pub(crate) use remote::{Served, install};

const DAY_SECS: i64 = 86_400;
/// Retention runs at most this often for one instance.
const MAINTENANCE: Duration = Duration::from_secs(60 * 60);

fn unavailable() -> HostError {
    HostError::Storage("Die Richtlinie der persönlichen UIA ist nicht verfügbar.".into())
}

/// The stored policy as background work sees it. Unreadable is a status here,
/// so a caller cannot mistake it for an absent policy.
pub(crate) struct EffectivePolicy {
    pub(crate) status: AssistantPolicyStatus,
    /// Present for exactly a stored policy.
    pub(crate) stored: Option<PersonalUiaPolicy>,
}

/// The locking requirement of [`PersonalUiaCatalog::policy`] applies.
pub(crate) fn current(catalog: &PersonalUiaCatalog, record: &PersonalUiaRecord) -> EffectivePolicy {
    match catalog.policy(record) {
        Ok(policy) if policy.revision == 0 => EffectivePolicy {
            status: AssistantPolicyStatus::Default,
            stored: None,
        },
        Ok(policy) => EffectivePolicy {
            status: AssistantPolicyStatus::Stored,
            stored: Some(policy),
        },
        Err(_) => EffectivePolicy {
            status: AssistantPolicyStatus::Unreadable,
            stored: None,
        },
    }
}

impl EffectivePolicy {
    /// Without a stored policy the default holds. An unreadable one is refused.
    fn holds(&self, rule: impl FnOnce(&PersonalUiaPolicy) -> bool) -> bool {
        match &self.stored {
            Some(policy) => rule(policy),
            None => self.status == AssistantPolicyStatus::Default,
        }
    }

    /// Only a readable pause. An unreadable policy never holds a reminder.
    pub(crate) fn paused(&self) -> bool {
        self.stored.as_ref().is_some_and(|policy| policy.paused)
    }

    pub(crate) fn runs(&self, need: AssistantBackgroundMode) -> bool {
        self.holds(|policy| policy.runs(need))
    }

    pub(crate) fn captures_memory(&self) -> bool {
        self.holds(|policy| policy.settings.memory_capture)
    }

    /// A check of `host` which the owner did not ask for in a turn is
    /// `recurring` and needs the research switch.
    pub(crate) fn research(&self, host: &str, labels: &[&str], recurring: bool) -> bool {
        self.runs(AssistantBackgroundMode::Observe)
            && self.topic(labels)
            && self.holds(|policy| {
                let settings = &policy.settings;
                (!recurring || settings.research == AssistantResearchMode::Authorized)
                    && settings
                        .sources
                        .as_ref()
                        .is_none_or(|list| list.iter().any(|source| source == host))
            })
    }

    /// Whether one of the labels is a listed topic. No label is no topic.
    pub(crate) fn topic(&self, labels: &[&str]) -> bool {
        self.holds(|policy| {
            policy.settings.topics.as_ref().is_none_or(|list| {
                list.iter()
                    .any(|topic| labels.iter().any(|label| normal(label) == normal(topic)))
            })
        })
    }
}

fn normal(label: &str) -> String {
    label.trim().to_lowercase()
}

/// Gate for new work inside a commit which already holds the catalog lock on
/// this exact record, like `Target::require_new_work`. It takes no lock.
pub(crate) fn require_work(target: &Target, scope: PolicyScope<'_>) -> Result<(), HostError> {
    let record = target.record();
    let state = open_private(&target.remote_dir().join(STORE))?;
    let catalog =
        PersonalUiaCatalog::from_directory(open_dir_at(state.as_fd(), Path::new("catalog"))?)?;
    if catalog.read(&record.instance)?.as_ref() != Some(record) {
        return Err(HostError::Revoked);
    }
    catalog.require_work_in(record, scope)
}

/// Identity of a project in a policy. Every sandbox names its workspace the
/// same, so that ID cannot tell two projects apart.
pub(crate) fn project_id(root: &Path) -> String {
    harw_home::project::project_key(root)
}

/// Project of a job which records its own root. Others are unknown.
pub(crate) fn job_project(job: &StoredJob) -> Option<String> {
    if !is_intent_cycle_job(job) {
        return None;
    }
    IntentCycleJobInput::from_job(job)
        .ok()?
        .workspace_root
        .filter(|root| root.is_absolute())
        .map(|root| project_id(&root))
}

/// One retention run for one record class. The class itself is implemented
/// next to its private types.
pub(crate) struct Expiry<'a> {
    pub(crate) dir: &'a File,
    pub(crate) record: &'a PersonalUiaRecord,
    /// Records from before this moment are over age.
    pub(crate) before: Timestamp,
}

impl<'a> Expiry<'a> {
    fn after_days(
        dir: &'a File,
        record: &'a PersonalUiaRecord,
        days: u16,
        now: Timestamp,
    ) -> Option<Self> {
        let age = SignedDuration::from_secs(i64::from(days) * DAY_SECS);
        Some(Self {
            dir,
            record,
            before: now.checked_sub(age).ok()?,
        })
    }
}

/// Delete what the stored policy no longer keeps. The caller holds the owner
/// membership, epoch and catalog lock. This also runs while paused.
///
/// # Errors
/// Names the first class which could not be cleaned. The next run repeats it.
pub(crate) fn maintain(
    dir: &File,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
) -> Result<(), HostError> {
    let Some(policy) = current(catalog, record).stored else {
        return Ok(());
    };
    let retention = policy.settings.retention;
    if (
        retention.memory_days,
        retention.research_days,
        retention.notice_days,
    ) == (None, None, None)
        || !maintenance_due(&record.instance)
    {
        return Ok(());
    }
    let now = Timestamp::now();
    let run = |days: Option<u16>, clean: fn(&Expiry<'_>) -> Result<u32, HostError>| {
        days.and_then(|days| Expiry::after_days(dir, record, days, now))
            .map_or(Ok(0), |expiry| clean(&expiry))
    };
    let research = run(retention.research_days, |expiry| expiry.research(true));
    let notices = run(retention.notice_days, |expiry| expiry.notices(true));
    let memories = run(retention.memory_days, |expiry| expiry.memories(true));
    let removed = research?.saturating_add(notices?).saturating_add(memories?);
    if removed > 0 {
        tracing::info!(removed, "Personal UIA retention removed old records");
    }
    Ok(())
}

/// Per process. A restart may repeat a run, which finds nothing left.
fn maintenance_due(key: &AssistantInstanceKey) -> bool {
    static LAST: LazyLock<Mutex<HashMap<AssistantInstanceKey, Instant>>> =
        LazyLock::new(Mutex::default);
    let Ok(mut last) = LAST.lock() else {
        return false;
    };
    if last.get(key).is_some_and(|at| at.elapsed() < MAINTENANCE) {
        return false;
    }
    last.insert(key.clone(), Instant::now());
    true
}

#[cfg(test)]
pub(crate) mod tests;

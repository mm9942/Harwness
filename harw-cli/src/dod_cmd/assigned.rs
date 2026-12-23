//! Explicit, independent Client Onion visits. A missing, unsupported or
//! withdrawn source contributes no incident metadata, including correlations.

use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_types::ContentDigest;
use harwness_sdk::{AssignedIncident, DodAssignmentOverview, DodSnapshot};
use tokio::{task::JoinSet, time::timeout};

use super::{EXIT_FAILURE, EXIT_OK, EXIT_REFUSED, EXIT_USAGE, GlobalArgs, Outcome, Printer, json};
use crate::attach_cmd::hosted::AssignmentVisit;

mod report;
#[cfg(test)]
mod tests;

const CONNECT_BUDGET: Duration = Duration::from_secs(260);
// Leave room in the SDK's 30-second display lifetime for final caller and
// pin checks plus the single synchronous render.
const RECHECK_BUDGET: Duration = Duration::from_secs(22);
const AUTH_BUDGET: Duration = Duration::from_secs(4);

fn unavailable() -> Outcome {
    Outcome::new(
        EXIT_REFUSED,
        "DoD · Die Hostauswahl, das Profil oder die aktuellen Berechtigungen sind nicht verifizierbar.",
        json!({"state": "unavailable", "hosts": []}),
    )
}

fn emit(printer: Printer, result: Outcome) -> Result<i32, String> {
    printer.value(&result.text, result.json)?;
    Ok(result.code)
}

pub(super) fn run(global: &GlobalArgs, hosts: &[String], printer: Printer) -> Result<i32, String> {
    if !AssignmentVisit::valid_selection(hosts) {
        return emit(
            printer,
            Outcome::new(
                EXIT_USAGE,
                "Wähle mit --host jeweils einen von höchstens acht verschiedenen Onion-Aliasen.",
                json!({"state": "invalid_selection", "hosts": []}),
            ),
        );
    }
    let Ok(home) = crate::home::resolve_home(global.home.clone()) else {
        return emit(printer, unavailable());
    };
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_ref()
        .is_some_and(|expected| expected != &profile)
    {
        return emit(printer, unavailable());
    }
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    else {
        return emit(printer, unavailable());
    };
    runtime.block_on(async {
        let Ok(Ok(visits)) = timeout(
            Duration::from_secs(12),
            AssignmentVisit::select(home, &profile, hosts),
        )
        .await
        else {
            return emit(printer, unavailable());
        };
        let observed = collect(&visits).await;
        let result = project(&visits, &observed).unwrap_or_else(unavailable);
        // Keep every SDK owner and route guard alive until the printer
        // returns. No rows survive a failed final validation.
        emit(printer, result)
    })
}

enum Sample {
    Unavailable,
    Empty(Instant),
    Current(Box<Page>),
}

struct Page {
    snapshot: DodSnapshot,
    evidence: BTreeSet<ContentDigest>,
}

impl Sample {
    fn capture(snapshot: DodSnapshot) -> Self {
        let Some(until) = snapshot.assignment_observation_deadline() else {
            return Self::Unavailable;
        };
        if snapshot.assignments.is_empty() {
            return Self::Empty(until);
        }
        match evidence(snapshot.current_assignments(), snapshot.assignments.len()) {
            Some(evidence) => Self::Current(Box::new(Page { snapshot, evidence })),
            None => Self::Unavailable,
        }
    }

    fn confirms(self, newer: Self) -> Self {
        match (self, newer) {
            (Self::Empty(until), _) if until > Instant::now() => Self::Empty(until),
            (Self::Current(original), Self::Current(fresh))
                if original.snapshot.source == fresh.snapshot.source
                    && fresh.snapshot.as_of_unix >= original.snapshot.as_of_unix
                    && original.evidence == fresh.evidence =>
            {
                Self::Current(fresh)
            }
            _ => Self::Unavailable,
        }
    }

    fn valid(&self, visit: &AssignmentVisit) -> bool {
        match self {
            Self::Unavailable => true,
            Self::Empty(until) => *until > Instant::now() && visit.current(),
            Self::Current(page) => {
                visit.current()
                    && evidence(
                        page.snapshot.current_assignments(),
                        page.snapshot.assignments.len(),
                    )
                    .as_ref()
                        == Some(&page.evidence)
            }
        }
    }
}

/// Compare complete advisory rows without relying on order. A lost item,
/// live-filter expiry or changed scope cannot validate the original view.
fn evidence<'a>(
    rows: impl Iterator<Item = &'a AssignedIncident>,
    expected: usize,
) -> Option<BTreeSet<ContentDigest>> {
    if !(1..=harw_protocol::dod::MAX_ASSIGNED_INCIDENTS).contains(&expected) {
        return None;
    }
    let mut identities = BTreeSet::new();
    let mut retained = BTreeSet::new();
    for row in rows {
        if !identities.insert((&row.sentinel, row.sequence)) || identities.len() > expected {
            return None;
        }
        retained.insert(ContentDigest::of(&serde_json::to_vec(row).ok()?));
    }
    (retained.len() == expected).then_some(retained)
}

async fn batch(
    visits: &[Arc<AssignmentVisit>],
    due: impl Fn(usize) -> bool,
    budget: Duration,
) -> Vec<Sample> {
    let mut reads = JoinSet::new();
    let mut results = Vec::with_capacity(visits.len());
    for (index, visit) in visits.iter().enumerate() {
        results.push(Sample::Unavailable);
        if !due(index) {
            continue;
        }
        let visit = Arc::clone(visit);
        let issuer = (visits.len() > 1).then(|| Arc::clone(&visits[0]));
        reads.spawn(async move {
            let result = match timeout(budget, visit.read(issuer.as_deref())).await {
                Ok(Ok(snapshot)) => Sample::capture(snapshot),
                _ => Sample::Unavailable,
            };
            (index, result)
        });
    }
    while let Some(read) = reads.join_next().await {
        if let Ok((index, result)) = read {
            results[index] = result;
        }
    }
    results
}

async fn collect(visits: &[Arc<AssignmentVisit>]) -> Vec<Sample> {
    let mut admitted = vec![visits.len() == 1; visits.len()];
    if visits.len() > 1 {
        let mut bindings = JoinSet::new();
        for (index, visit) in visits.iter().enumerate() {
            let visit = Arc::clone(visit);
            bindings.spawn(async move {
                (
                    index,
                    matches!(timeout(CONNECT_BUDGET, visit.bind()).await, Ok(Ok(()))),
                )
            });
        }
        while let Some(bound) = bindings.join_next().await {
            if let Ok((index, success)) = bound {
                admitted[index] = success;
            }
        }
        // Never substitute a responding peer for a missing issuer.
        if !admitted[0] {
            return visits.iter().map(|_| Sample::Unavailable).collect();
        }
    }
    let initial = batch(
        visits,
        |i| admitted[i],
        if visits.len() > 1 {
            RECHECK_BUDGET
        } else {
            CONNECT_BUDGET
        },
    )
    .await;
    // A cold circuit for another source may have outlived this source's
    // display window. Re-read only positive observations and verify them on
    // the same visit. Never repeat a denial or substitute an unscoped read.
    let latest = batch(
        visits,
        |i| matches!(initial[i], Sample::Current(_)),
        RECHECK_BUDGET,
    )
    .await;
    let mut auth = JoinSet::new();
    let mut output = Vec::with_capacity(visits.len());
    for (index, (first, last)) in initial.into_iter().zip(latest).enumerate() {
        let page = first.confirms(last);
        output.push(Sample::Unavailable);
        if matches!(page, Sample::Unavailable) {
            continue;
        }
        let visit = visits[index].clone();
        auth.spawn(async move {
            let current = timeout(AUTH_BUDGET, visit.verify()).await.unwrap_or(false);
            (index, page, current)
        });
    }
    while let Some(result) = auth.join_next().await {
        if let Ok((index, page, true)) = result
            && page.valid(&visits[index])
        {
            output[index] = page;
        }
    }
    // The issuer may have returned no rows itself. Its withdrawal still
    // invalidates every shared result, including a uniform empty response.
    if visits.len() > 1
        && output
            .iter()
            .any(|page| !matches!(page, Sample::Unavailable))
        && !timeout(AUTH_BUDGET, visits[0].verify())
            .await
            .unwrap_or(false)
    {
        return visits.iter().map(|_| Sample::Unavailable).collect();
    }
    output
}

fn project(visits: &[Arc<AssignmentVisit>], samples: &[Sample]) -> Option<Outcome> {
    if visits.len() != samples.len() || visits.is_empty() {
        return None;
    }
    let active = || {
        visits.len() == 1
            || samples
                .iter()
                .all(|sample| matches!(sample, Sample::Unavailable))
            || visits[0].current()
    };
    if !active() {
        return None;
    }
    let overview = DodAssignmentOverview::from_sources(samples.iter().filter_map(|sample| {
        if let Sample::Current(page) = sample {
            Some(&page.snapshot)
        } else {
            None
        }
    }))
    .ok()?;
    let mut report = report::Report::default();
    for (visit, sample) in visits.iter().zip(samples) {
        if !sample.valid(visit) {
            return None;
        }
        let alias = visit.alias();
        match sample {
            Sample::Unavailable => report.missing(alias),
            Sample::Empty(_) => report.empty(alias),
            Sample::Current(page) => {
                let snapshot = &page.snapshot;
                report.current(
                    alias,
                    snapshot.as_of_unix,
                    snapshot
                        .current_assignments()
                        .map(|row| (row, overview.sources_for_rule(&row.rule))),
                )?;
            }
        }
    }
    let result = report.finish();
    (visits
        .iter()
        .zip(samples)
        .all(|(visit, sample)| sample.valid(visit))
        && active())
    .then_some(result)
}

//! One bounded investigation under a permission of the owner. It reads fixed
//! sources in turn and names what each side states. A source that is offline
//! or refuses is a finding and never ends the others.
//!
//! The local checks come first and are repeated before the result is handed
//! on. No lock is held while anything is sent, and nothing is sent twice.

use std::{fs::File, num::NonZeroU64};

use super::{
    report::{Failed, Investigation, SourceReport, Step, Symptom, recorded},
    requester::{CapturePermit, Operation, Reservation, UiaDiagnosticGrant},
    *,
};
use crate::diagnose::{CLEANUP, CaptureFit, Failure, InvestigationVisit};

/// Everything together, with the connections and the end of a recording.
pub(super) const LIMIT: Duration = Duration::from_secs(90);
/// A recording needs this much beyond its own time.
const CAPTURE_SLACK: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
pub(crate) struct InvestigationRequest {
    pub(crate) symptom: Symptom,
    /// Use up the approval of one recording.
    pub(crate) capture: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InvestigationState {
    /// Started. It stays like this after a crash and is never repeated.
    Reserved,
    Complete,
    /// At least one source or the recording failed.
    Partial,
    /// The permission ended while it ran. There is no result.
    Withdrawn,
}

/// The outcome for the caller. The stored receipt keeps no result.
#[derive(Debug, Serialize)]
pub(crate) struct InvestigationReceipt {
    /// Only for finding the stored receipt. Never for the assistant.
    pub(crate) id: ContentDigest,
    pub(crate) state: InvestigationState,
    pub(crate) observed_at: Timestamp,
    pub(crate) investigation: Option<Investigation>,
}

/// What must be the same before and after the reads.
#[derive(PartialEq, Eq)]
struct Authority {
    epoch: NonZeroU64,
    scope: ContentDigest,
}

async fn authority(
    home: &Path,
    target: &Target,
    grant: &UiaDiagnosticGrant,
) -> Result<(Authority, File)> {
    enrolled(home, target, |owner, session| {
        if owner.enrollment(session)? != grant.binding
            || owner.record.instance.instance_id != grant.instance
        {
            return Err(HostError::Revoked);
        }
        let authority = Authority {
            epoch: owner.epoch,
            scope: owner.scope,
        };
        Ok((authority, owner.dir.try_clone()?))
    })
    .await
}

/// Investigate once. `grant` is the stored permission or a narrower one. The
/// reads and the approved recording are used up before anything is sent and
/// never given back.
///
/// # Errors
///
/// `Storage` means that the outcome is unknown. Every other error means that
/// nothing was sent.
pub(super) async fn run_within(
    home: &Path,
    target: &Target,
    grant: &UiaDiagnosticGrant,
    request: InvestigationRequest,
    limit: Duration,
) -> Result<InvestigationReceipt> {
    // An older permission can still name a session of an isolated project.
    if let Some(session) = &grant.session
        && !super::requester::ordinary(home, session)
    {
        return Err(HostError::Revoked);
    }
    let until = Instant::now() + limit.min(LIMIT).saturating_sub(CLEANUP);
    let (before, directory) = authority(home, target, grant).await?;
    let reservation = Reservation::open(&directory, before.scope, grant, &request)?;
    let id = reservation.id;
    let result = gather(home, target, grant, request, &reservation, until).await;
    let same = match authority(home, target, grant).await {
        Ok((after, _)) => after == before,
        Err(HostError::Revoked | HostError::Denied(_) | HostError::NotFound) => false,
        Err(_) => return Err(unclear()),
    };
    let (state, investigation) = reservation
        .close(Some(result).filter(|_| same))
        .map_err(|_| unclear())?;
    Ok(InvestigationReceipt {
        id,
        state,
        observed_at: Timestamp::now(),
        investigation,
    })
}

/// [`run_within`] with the general limit.
pub(crate) async fn run_investigation(
    home: &Path,
    target: &Target,
    grant: &UiaDiagnosticGrant,
    request: InvestigationRequest,
) -> Result<InvestigationReceipt> {
    run_within(home, target, grant, request, LIMIT).await
}

fn unclear() -> HostError {
    HostError::Storage("Der Ausgang dieser Prüfung ist unklar. Sie wird nicht wiederholt.".into())
}

/// The numbers of the sources behind each host, in the order given.
fn by_host(grant: &UiaDiagnosticGrant) -> Vec<(&str, Vec<usize>)> {
    let mut hosts: Vec<(&str, Vec<usize>)> = Vec::new();
    for (index, endpoint) in grant.endpoints.iter().enumerate() {
        match hosts.iter_mut().find(|(alias, _)| *alias == endpoint.alias) {
            Some((_, sources)) => sources.push(index),
            None => hosts.push((endpoint.alias.as_str(), vec![index])),
        }
    }
    hosts
}

/// An equal share of the time that is left for each remaining host.
fn share(until: Instant, hosts: usize) -> Instant {
    let now = Instant::now();
    let parts = u32::try_from(hosts.max(1)).unwrap_or(u32::MAX);
    now + until.saturating_duration_since(now) / parts
}

fn read_of(grant: &UiaDiagnosticGrant, operation: Operation) -> Option<(Step, OwnerRead)> {
    Some(match operation {
        Operation::Session => {
            let session = grant.session.clone()?;
            (Step::Session, OwnerRead::Session { session })
        }
        Operation::Status => (Step::Status, OwnerRead::Status),
        Operation::Progress => (Step::Progress, OwnerRead::Progress),
    })
}

async fn gather(
    home: &Path,
    target: &Target,
    grant: &UiaDiagnosticGrant,
    request: InvestigationRequest,
    reservation: &Reservation<'_>,
    until: Instant,
) -> Investigation {
    let mut sources: Vec<SourceReport> = grant
        .endpoints
        .iter()
        .enumerate()
        .map(|(index, endpoint)| SourceReport::new(index, endpoint.pin.kind()))
        .collect();
    let mut failures = Vec::new();
    let permit = reservation.permit;
    let reserve = permit.map_or(Duration::ZERO, |permit| {
        Duration::from_secs(u64::from(permit.seconds)) + CAPTURE_SLACK
    });
    let reads_until = until.checked_sub(reserve).unwrap_or(until);
    let hosts = by_host(grant);
    let mut left = hosts.len();
    let mut open = Vec::new();
    for (alias, indices) in hosts {
        // A withdrawn permission ends it. The result is dropped at the end.
        if !reservation.live() {
            break;
        }
        let end = share(reads_until, left);
        left -= 1;
        let visit = match connect(home, target, alias, grant, end).await {
            Ok(visit) => visit,
            Err(failure) => {
                failures.extend(indices.iter().map(|source| Failed {
                    source: *source,
                    step: Step::Connect,
                    failure,
                }));
                continue;
            }
        };
        for index in &indices {
            let pin = &grant.endpoints[*index].pin;
            sources[*index].describe(visit.describe(pin).map(|(domain, _)| domain));
            // The first failure ends this source. A server that does not
            // confirm the allowed session is therefore not read any further.
            if let Err(failed) = read_source(
                &visit,
                grant,
                *index,
                &mut sources[*index],
                end,
                reservation,
            )
            .await
            {
                failures.push(failed);
            }
        }
        if permit.is_some() {
            open.push((indices, visit));
        }
    }
    let mut measured = Vec::new();
    if let Some(permit) = permit
        && reservation.live()
    {
        let (facts, failed) = record(&open, grant, permit, until, reservation).await;
        measured = facts;
        failures.extend(failed);
    }
    Investigation::new(request.symptom, sources, failures, measured)
}

/// Only the owner's own enrolled device may be the viewer.
async fn connect(
    home: &Path,
    target: &Target,
    alias: &str,
    grant: &UiaDiagnosticGrant,
    end: Instant,
) -> std::result::Result<InvestigationVisit, Failure> {
    let requester = grant.requester();
    let visit = InvestigationVisit::open(home, alias, &requester);
    let visit = tokio::time::timeout_at(end.into(), visit)
        .await
        .map_err(|_| Failure::TimedOut)??;
    visit
        .viewer()
        .is_some_and(|viewer| matches_viewer(target, viewer))
        .then_some(visit)
        .ok_or(Failure::Refused)
}

async fn read_source(
    visit: &InvestigationVisit,
    grant: &UiaDiagnosticGrant,
    index: usize,
    report: &mut SourceReport,
    end: Instant,
    reservation: &Reservation<'_>,
) -> std::result::Result<(), Failed> {
    let endpoint = &grant.endpoints[index];
    for operation in grant.reads(endpoint) {
        let Some((step, read)) = read_of(grant, operation) else {
            continue;
        };
        let failed = |failure| Failed {
            source: index,
            step,
            failure,
        };
        if !reservation.live() {
            return Err(failed(Failure::Refused));
        }
        let reply = visit
            .read(&endpoint.pin, &read, end)
            .await
            .map_err(failed)?;
        if !report.add(&reply) {
            return Err(failed(Failure::Unsupported));
        }
    }
    Ok(())
}

/// Use the one approval on the visit that can show the most.
async fn record(
    open: &[(Vec<usize>, InvestigationVisit)],
    grant: &UiaDiagnosticGrant,
    permit: CapturePermit,
    until: Instant,
    reservation: &Reservation<'_>,
) -> (Vec<report::Fact>, Vec<Failed>) {
    let failed = |source, failure| Failed {
        source,
        step: Step::Capture,
        failure,
    };
    let best = open
        .iter()
        .map(|(indices, visit)| {
            let pins: Vec<_> = indices
                .iter()
                .map(|index| grant.endpoints[*index].pin.clone())
                .collect();
            (visit.capture_fit(&pins), indices, visit, pins)
        })
        .max_by_key(|(fit, ..)| *fit);
    let Some((fit, indices, visit, pins)) = best else {
        return (Vec::new(), vec![failed(0, Failure::NotConnected)]);
    };
    if fit == CaptureFit::Nothing {
        let refused = indices.iter().map(|index| failed(*index, Failure::Refused));
        return (Vec::new(), refused.collect());
    }
    let still_allowed = || reservation.live();
    let outcome = visit
        .capture(
            &pins,
            grant.session.as_ref(),
            (permit.seconds, permit.purpose),
            until,
            &still_allowed,
        )
        .await;
    let number = |place: usize| indices.get(place).copied().unwrap_or_default();
    let failures = outcome
        .failures
        .iter()
        .map(|(place, failure)| failed(number(*place), *failure))
        .collect();
    (recorded(&outcome, number), failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn sources_behind_one_host_share_one_visit() -> TestResult {
        let mut grant = requester::tests::grant()?;
        assert_eq!(by_host(&grant), [("private-studio", vec![0, 1])]);
        grant.endpoints[1].alias = "other".into();
        assert_eq!(
            by_host(&grant),
            [("private-studio", vec![0]), ("other", vec![1])]
        );
        // The session comes first, and a phone is never asked for one.
        assert_eq!(
            grant.reads(&grant.endpoints[0]),
            [Operation::Session, Operation::Status]
        );
        assert_eq!(grant.reads(&grant.endpoints[1]), [Operation::Status]);
        Ok(())
    }

    #[test]
    fn a_slow_host_leaves_time_for_the_next_one() {
        let until = Instant::now() + Duration::from_secs(60);
        let first = share(until, 2);
        assert!(first < until - Duration::from_secs(25));
        assert!(share(until, 1) <= until);
        let past = Instant::now();
        assert!(share(past, 3) <= Instant::now());
    }
}

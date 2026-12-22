//! Background delivery of a goal or plan step that the owner handed to one
//! named node. The ledger in `peer/journal.rs` is the outbox. This file only
//! decides the next message and repeats it. A lost reply is always looked up
//! before anything is sent again.
use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use harw_job_store::{RecordLock, RecordStore, StoreError};
use harw_plan_bridge::team_contribution::{TeamError, TeamResult};
use harw_protocol::{
    internal_probe::peer_work::{Action, State, Ticket},
    uia::{AssistantInstanceId, AssistantInstanceKey, AssistantWorkOutcome},
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, DeviceId, NodeId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use super::super::{Target, with_retry};
use super::{
    Local, Operation, Side,
    authority::with_owner,
    grant::Grant,
    journal::{Entry, Journal, Ledger, belongs, owner_root, stored, unavailable},
    worker,
};
use crate::personal_uia_lifecycle::retirement::still_current;

const FIRST_PAUSE: Duration = Duration::from_secs(15);
const LAST_PAUSE: Duration = Duration::from_secs(300);
/// How often admitted work that does not start is asked for again.
const NUDGE: Duration = Duration::from_secs(600);
/// Another process may hold a lock for a moment.
const READ_ATTEMPTS: u32 = 8;
/// After so many failed reads in a row the authority counts as gone.
const MAX_FAILURES: u32 = 10;
const GRACE_SECS: i64 = 3600;

const OTHER_NODE: &str = "The approved request names another node. Nothing was sent.";
const TEXT_REVIEW: &str = "Only an analysis or review can be handed over. Use `request` and `execute` for a text review.";
const NOT_AUTHORIZED: &str = "This request is not approved here. Run `authorize --side origin` first.";

/// The next message to the recipient.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Next {
    Request,
    Reconcile,
    Cancel,
}

/// None if there is nothing to send. With `nudge` admitted work is requested
/// again, which only restarts a worker that never started.
pub(super) fn next(row: &Entry, now: Timestamp, nudge: bool) -> Option<Next> {
    let spec = row.grant.work()?;
    let status = row.status();
    if row.side != Side::Origin || row.revoked || status.terminal() {
        return None;
    }
    if row.cancel_requested {
        return Some(Next::Cancel);
    }
    // The outcome is unknown, so nothing is sent again before a lookup.
    if row.awaiting_receipt.is_some() {
        return Some(Next::Reconcile);
    }
    let open = now < spec.deadline;
    match status {
        // An unseen request did not arrive. If it still does, the recipient
        // has only one job for both.
        State::Unseen | State::Waiting => open.then_some(Next::Request),
        State::Reserved if nudge && open => Some(Next::Request),
        _ => Some(Next::Reconcile),
    }
}

/// Every check of the explicit commands applies again to each message.
async fn send(home: &Path, target: &Target, grant: &Grant, next: Next) -> Result<Value, String> {
    let command = match next {
        Next::Request => Operation::Request,
        Next::Reconcile => Operation::Reconcile,
        Next::Cancel => Operation::Cancel,
    };
    let local = Local {
        home,
        target,
        grant,
        command: &command,
    };
    local.dispatch().await
}

/// Held by the one process that delivers this request. None if another one
/// holds it.
fn delivery_lock(target: &Target, operation: &ContentDigest) -> TeamResult<Option<RecordLock>> {
    let root = owner_root(target.remote_dir(), &target.record().instance.scope)?;
    let store = RecordStore::<()>::open_existing_ambient(&root)?.ok_or(TeamError::Denied)?;
    match store.lock(&format!("deliver-{operation}")) {
        Ok(lock) => Ok(Some(lock)),
        Err(StoreError::Contended { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// What the ledger says about one request.
struct Stand {
    next: Option<Next>,
    terminal: bool,
    cancelling: bool,
    /// Something was sent, or may have been.
    begun: bool,
    /// The project directory of a hand-over.
    root: Option<PathBuf>,
}

fn stand(local: &Local<'_>) -> TeamResult<Stand> {
    with_retry(READ_ATTEMPTS, || {
        local.authorized(|_, journal, index| {
            let row = journal.entry(index)?;
            Ok(Stand {
                next: next(row, Timestamp::now(), false),
                terminal: row.status().terminal(),
                cancelling: row.cancel_requested,
                begun: row.reserved || row.receipt.is_some(),
                root: row.handover.as_ref().map(|handover| handover.root.clone()),
            })
        })
    })
}

/// Continue in the background, and say what becomes of the delivery.
fn delivery(local: &Local<'_>, work: &WorkId, stand: &Stand) -> &'static str {
    if stand.terminal {
        return "finished";
    }
    let target = local.target;
    let started = stand.next.is_some()
        && launch(
            local.home,
            target.profile_name(),
            &target.member().device,
            &target.record().instance.instance_id,
            work,
            stand.root.as_deref(),
        );
    if started { "started" } else { "not_started" }
}

/// Whether the readable ledger has no such request.
fn unknown(target: &Target, ticket: &Ticket) -> bool {
    stored(target.remote_dir(), &target.record().instance.scope).is_ok_and(|ledger| {
        ledger.is_none_or(|ledger| {
            !ledger
                .entries
                .iter()
                .any(|row| row.side == Side::Origin && row.ticket == *ticket)
        })
    })
}

/// Hand the approved goal or plan step to `to`, once. Repeating it finds the
/// same request and its receipt.
pub(super) fn hand_over(
    home: &Path,
    target: &Target,
    grant: &Grant,
    to: &NodeId,
    runtime: &Runtime,
) -> Result<Value, String> {
    if *to != grant.destination.identity.node {
        return Err(OTHER_NODE.into());
    }
    if grant.work().is_none() {
        return Err(TEXT_REVIEW.into());
    }
    let text = |error: TeamError| error.to_string();
    let ticket = grant.ticket().map_err(text)?;
    let receipt = Operation::Receipt { side: Side::Origin };
    let local = Local {
        home,
        target,
        grant,
        command: &receipt,
    };
    let before = stand(&local).map_err(|error| {
        if unknown(target, &ticket) {
            NOT_AUTHORIZED.to_owned()
        } else {
            error.to_string()
        }
    })?;
    let mut replay = before.root.is_some();
    if !replay && !before.terminal && !before.cancelling {
        let root = std::env::current_dir().map_err(|_| "The project directory is unavailable.")?;
        // The first request also needs the ready plan step or active goal.
        let fresh = !before.begun;
        let request = Operation::Request;
        let approval = Local {
            command: if fresh { &request } else { &receipt },
            ..local
        };
        let new = with_retry(READ_ATTEMPTS, || {
            approval.authorized(|owner, journal, index| {
                if fresh {
                    owner.check_new_work(journal.entry(index)?, Action::Admit)?;
                }
                let current = || owner.permits(grant, Side::Origin, fresh);
                journal.hand_over(index, &root, &current)
            })
        })
        .map_err(text)?;
        replay = !new;
    }
    let mut unanswered = None;
    if let Some(_lock) = delivery_lock(target, &ticket.operation).map_err(text)?
        && let Some(next) = stand(&local).map_err(text)?.next
        && let Err(detail) = runtime.block_on(send(home, target, grant, next))
    {
        unanswered = Some(detail);
    }
    let after = stand(&local).map_err(text)?;
    let mut view = with_retry(READ_ATTEMPTS, || local.run_local()).map_err(text)?;
    view["replay"] = json!(replay);
    view["delivery"] = json!(delivery(&local, &ticket.work_id, &after));
    if let Some(detail) = unanswered {
        view["attempt"] = json!({"answered": false, "detail": detail});
    }
    Ok(view)
}

/// Ask the recipient to stop. Its answer is the real state, which can also be
/// a completed or failed one. Without an answer the outcome stays unknown, and
/// a handed-over request is asked about in the background.
pub(super) fn cancel(
    home: &Path,
    target: &Target,
    grant: &Grant,
    runtime: &Runtime,
) -> Result<Value, String> {
    let error = match runtime.block_on(send(home, target, grant, Next::Cancel)) {
        Ok(view) => return Ok(view),
        Err(error) => error,
    };
    let receipt = Operation::Receipt { side: Side::Origin };
    let local = Local {
        home,
        target,
        grant,
        command: &receipt,
    };
    let recorded = || {
        let stand = stand(&local).ok()?;
        if !stand.cancelling || stand.root.is_none() {
            return None;
        }
        let mut view = with_retry(READ_ATTEMPTS, || local.run_local()).ok()?;
        let work = grant.ticket().ok()?.work_id;
        view["delivery"] = json!(delivery(&local, &work, &stand));
        Some(view)
    };
    recorded().ok_or(error)
}

/// When the delivery gives up. The recorded request stays as it is.
fn end(grant: &Grant, started: Timestamp) -> Timestamp {
    let after = |time: Timestamp, secs: i64| {
        time.checked_add(SignedDuration::from_secs(secs))
            .unwrap_or(Timestamp::MAX)
    };
    let least = after(started, GRACE_SECS);
    grant.work().map_or(least, |spec| {
        let run = i64::from(spec.wall_secs.get());
        after(spec.deadline, run + GRACE_SECS).max(least)
    })
}

fn read(
    home: &Path,
    target: &Target,
    work: &WorkId,
    nudge: bool,
) -> TeamResult<(Grant, Option<Next>, State)> {
    with_retry(READ_ATTEMPTS, || {
        with_owner(home, target, None, false, false, |owner, journal| {
            let row = journal.for_work(work)?;
            if row.side != Side::Origin || row.grant.work().is_none() {
                return Err(TeamError::Conflict);
            }
            owner.check(row, false)?;
            let step = next(row, Timestamp::now(), nudge);
            Ok((row.grant.clone(), step, row.status()))
        })
    })
}

/// The detached process. It repeats lookups and messages until there is an
/// outcome, and holds no lock of the ledger while it dials or waits.
pub(super) fn deliver(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: &AssistantInstanceId,
    work: &WorkId,
) -> Result<(), String> {
    let started = Timestamp::now();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(home, device, Some(instance.as_str())))?;
    if target.profile_name() != profile {
        return Err("The local gateway profile changed.".into());
    }
    let answered =
        |grant: &Grant, next: Next| runtime.block_on(send(home, &target, grant, next)).is_ok();
    let mut lock = None;
    let mut failures = 0;
    let mut seen = None;
    let mut pause = FIRST_PAUSE;
    let mut nudged = Instant::now();
    loop {
        let nudge = nudged.elapsed() >= NUDGE;
        let Ok((grant, step, status)) = read(home, &target, work, nudge) else {
            failures += 1;
            if failures >= MAX_FAILURES {
                tracing::warn!("peer_delivery.unreadable");
                return Err("The approved request is no longer available.".into());
            }
            std::thread::sleep(FIRST_PAUSE);
            continue;
        };
        failures = 0;
        let Some(step) = step else {
            return Ok(());
        };
        if lock.is_none() {
            let operation = grant.ticket().map_err(|error| error.to_string())?.operation;
            lock = delivery_lock(&target, &operation).map_err(|error| error.to_string())?;
            if lock.is_none() {
                // The holder may be in a long pause, so a stop is sent at
                // once. If there is no answer, the holder repeats it.
                if step == Next::Cancel {
                    answered(&grant, step);
                }
                return Ok(());
            }
            // An earlier holder may have changed the row since it was read.
            continue;
        }
        if Timestamp::now() >= end(&grant, started) {
            return Ok(());
        }
        if seen != Some(status) {
            seen = Some(status);
            pause = FIRST_PAUSE;
        }
        // After an error the next read decides.
        let done = answered(&grant, step);
        if step == Next::Request && status == State::Reserved {
            nudged = Instant::now();
            // A local pause of new work must not prevent the lookup.
            if !done {
                answered(&grant, Next::Reconcile);
            }
        }
        std::thread::sleep(pause);
        pause = pause.saturating_mul(2).min(LAST_PAUSE);
    }
}

/// The plan or goal is checked in `root`. Without it only a lookup and a stop
/// are possible.
fn deliver_command(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: &AssistantInstanceId,
    work: &WorkId,
    root: Option<&Path>,
) -> std::io::Result<Command> {
    let mut command = worker::peer_command("deliver", home, profile, device, instance, work)?;
    if let Some(root) = root.filter(|root| root.is_dir()) {
        command.current_dir(root);
    }
    Ok(command)
}

/// A needless start has no effect, because only one process delivers.
fn launch(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: &AssistantInstanceId,
    work: &WorkId,
    root: Option<&Path>,
) -> bool {
    let started = worker::detach(deliver_command(home, profile, device, instance, work, root));
    if !started {
        tracing::warn!("peer_delivery.not_started");
    }
    started
}

/// One request of exactly this assistant to another gateway.
fn sent<'a>(
    ledger: &'a Ledger,
    instance: &AssistantInstanceKey,
    work: &WorkId,
) -> Option<&'a Entry> {
    ledger.entries.iter().find(|row| {
        row.side == Side::Origin
            && row.ticket.work_id == *work
            && row.grant.work().is_some()
            && belongs(row, instance)
    })
}

/// Some if this request can still be stopped, and true once the other gateway
/// reported a start. Takes no lock.
pub(crate) fn stoppable(
    remote: &Path,
    instance: &AssistantInstanceKey,
    work: &WorkId,
) -> Result<Option<bool>, HostError> {
    let ledger = stored(remote, &instance.scope).map_err(unavailable)?;
    Ok(ledger
        .as_ref()
        .and_then(|ledger| sent(ledger, instance, work))
        .filter(|row| {
            row.reserved
                && row.grant.allow_origin_cancel
                && !row.revoked
                && !row.cancel_requested
                && !row.status().terminal()
        })
        .map(|row| row.status().placement().is_some()))
}

/// Record the stop and start its delivery. The caller holds the proven right.
/// This takes only the locks of the ledger. `Revoked` means that nothing was
/// written.
pub(crate) fn stop(target: &Target, epoch: NonZeroU64, work: &WorkId) -> Result<(), HostError> {
    let refused = |_: TeamError| HostError::Revoked;
    let mut journal = Journal::open(target, false).map_err(refused)?;
    let row = journal.for_work(work).map_err(refused)?;
    if row.side != Side::Origin
        || row.grant.work().is_none()
        || !belongs(row, &target.record().instance)
        || epoch < row.authorized_epoch
        || row.revoked
        || Timestamp::now() >= row.grant.expires_at
    {
        return Err(HostError::Revoked);
    }
    if row.cancel_requested || row.status().terminal() {
        return Ok(());
    }
    if !row.reserved || !row.grant.allow_origin_cancel {
        return Err(HostError::Revoked);
    }
    let device = row.owner.device.clone();
    let root = row.handover.as_ref().map(|handover| handover.root.clone());
    let index = journal.index(&row.ticket, Side::Origin).map_err(refused)?;
    journal
        .prepare(index, Action::Cancel, &|| still_current(target))
        .map_err(unavailable)?;
    drop(journal);
    launch(
        target.home(),
        target.profile_name(),
        &device,
        &target.record().instance.instance_id,
        work,
        root.as_deref(),
    );
    Ok(())
}

fn outcome(row: &Entry) -> AssistantWorkOutcome {
    match row.status() {
        State::Cancelled { .. } | State::CancelledBeforeAdmission if row.cancel_requested => {
            AssistantWorkOutcome::Cancelled
        }
        status if status.terminal() => AssistantWorkOutcome::AlreadyTerminal,
        _ if row.cancel_requested => AssistantWorkOutcome::Requested,
        _ => AssistantWorkOutcome::Unconfirmed,
    }
}

/// What became of a stop, as far as the other gateway has answered.
pub(crate) fn stop_outcome(
    remote: &Path,
    instance: &AssistantInstanceKey,
    work: &WorkId,
) -> Result<AssistantWorkOutcome, HostError> {
    let ledger = stored(remote, &instance.scope).map_err(unavailable)?;
    Ok(ledger
        .as_ref()
        .and_then(|ledger| sent(ledger, instance, work))
        .map_or(AssistantWorkOutcome::Unconfirmed, outcome))
}

/// Continue open deliveries after a restart of the gateway. An error never
/// stops the start of the host.
pub(crate) fn resume(home: &Path, profile: &str, remote: &Path, instance: &AssistantInstanceKey) {
    if std::env::var_os("HARW_INTERNAL_PROBE_CONFIG").is_none() {
        return;
    }
    let ledger = match stored(remote, &instance.scope) {
        Ok(Some(ledger)) => ledger,
        Ok(None) => return,
        Err(_) => {
            tracing::warn!("peer_delivery.ledger_unreadable");
            return;
        }
    };
    let now = Timestamp::now();
    for row in ledger.entries.iter().filter(|row| {
        belongs(row, instance)
            && (row.handover.is_some() || row.cancel_requested)
            && next(row, now, false).is_some()
    }) {
        launch(
            home,
            profile,
            &row.owner.device,
            &instance.instance_id,
            &row.ticket.work_id,
            row.handover
                .as_ref()
                .map(|handover| handover.root.as_path()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delivery_is_named_by_opaque_ids_only() -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let home = Path::new("/home/owner");
        let command = |root| -> Result<Command, Box<dyn std::error::Error>> {
            Ok(deliver_command(
                home,
                "default",
                &DeviceId::from_str("owner-device"),
                &AssistantInstanceId::parse("first")?,
                &WorkId::from_str("idem-work"),
                root,
            )?)
        };
        let started = command(Some(project.path()))?;
        let arguments = started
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
                "deliver",
                "--instance=first",
                "--work-id=idem-work",
            ]
        );
        assert_eq!(started.get_current_dir(), Some(project.path()));
        // Then only a lookup and a stop are possible.
        let gone = project.path().join("gone");
        for root in [None, Some(gone.as_path())] {
            assert_eq!(command(root)?.get_current_dir(), Some(home));
        }
        Ok(())
    }
}

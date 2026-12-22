//! Explicit bilateral read-only reviews on the authenticated Internal plane.
//! Each coordinator independently approves the same one-shot grant and holds
//! its own private, digest-checked artifact. No model or peer bus is exposed.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use clap::{Args, Subcommand, ValueEnum};
use harw_onion::OnionClient;
use harw_plan_bridge::team_contribution::{TeamError, TeamResult};
use harw_protocol::internal_probe::peer_work::{Action, Command, Receipt, State};
use harw_session_remote::{
    ConnectCancellation,
    internal_probe::{InternalProbeDialer, deliver_peer_work},
};
use harw_types::{ApprovalActor, DeviceId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    GlobalArgs, Printer, Target, TeamSelection, check_plan_step, open_team_plan, read_spec,
};

mod authority;
mod grant;
mod jobs;
mod journal;
mod receiver;
#[cfg(test)]
mod tests;
mod workbench;

#[cfg(test)]
pub(crate) use grant::{Destination, Endpoint};
pub(crate) use receiver::Receiver;
#[cfg(test)]
pub(crate) use tests::recipient_receipt_fixture;
pub(crate) use workbench::with_receipts;

use authority::{Owner, with_owner};
use grant::Grant;
use journal::{Entry, Journal};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Side {
    Origin,
    Recipient,
}

#[derive(Args, Debug)]
pub(super) struct PeerArgs {
    /// Exact joint text-review grant JSON. Use the same file for recovery.
    #[arg(long)]
    spec: PathBuf,
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Approve exactly this request and stage this local artifact on one side.
    Authorize {
        #[arg(long, value_enum)]
        side: Side,
        #[arg(long)]
        from: PathBuf,
    },
    /// Permanently withdraw the local grant. No refunds or implicit replays.
    Revoke {
        #[arg(long, value_enum)]
        side: Side,
    },
    /// Reauthorize observation and cancellation after a coordinator restart.
    Recover {
        #[arg(long, value_enum)]
        side: Side,
    },
    /// Obtain the actual recipient WorkId and lease. Does not read the file.
    /// Refused while new work is paused for the local assistant.
    Request,
    /// Perform the one approved review on the already placed attempt.
    Execute,
    /// Read the original recipient receipt without admitting or starting work.
    Reconcile,
    /// Request cancellation of the exact occurrence from the origin.
    Cancel,
    /// Independently fence this work as recipient owner, including after expiry.
    Stop,
    /// Read the local journal without network dispatch.
    Receipt {
        #[arg(long, value_enum)]
        side: Side,
    },
    /// Check only budget and settlement flags, including after withdrawal.
    Accounting {
        #[arg(long, value_enum)]
        side: Side,
    },
}

impl Operation {
    fn side(&self) -> Side {
        match self {
            Self::Authorize { side, .. }
            | Self::Revoke { side }
            | Self::Recover { side }
            | Self::Accounting { side }
            | Self::Receipt { side } => *side,
            Self::Stop => Side::Recipient,
            _ => Side::Origin,
        }
    }

    fn sends(&self) -> bool {
        matches!(
            self,
            Self::Request | Self::Execute | Self::Reconcile | Self::Cancel
        )
    }

    fn fresh(&self) -> bool {
        matches!(self, Self::Request | Self::Execute | Self::Authorize { .. })
    }
}

fn accounting(row: &Entry, binding: &journal::Binding) -> TeamResult<Value> {
    if binding != &row.owner {
        return Err(TeamError::Denied);
    }
    let terminal = row.status().terminal();
    Ok(json!({
        "side": row.side,
        "terminal": terminal,
        "held_bytes": if terminal { 0 } else { row.charged() },
        "settled_bytes": if terminal { row.charged() } else { 0 },
        "cancel_requested": row.cancel_requested,
        "awaiting_receipt": row.awaiting_receipt.is_some(),
        "revoked": row.revoked,
    }))
}

struct Local<'a> {
    home: &'a Path,
    target: &'a Target,
    grant: &'a Grant,
    command: &'a Operation,
}

impl Local<'_> {
    fn with_plan<T>(
        &self,
        starting: bool,
        action: impl FnOnce() -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.command.side() == Side::Recipient {
            return action();
        }
        let selection = TeamSelection::from(&self.grant.request);
        // Reopen for each fence. A snapshot taken before a long Tor dial is
        // insufficient to authorize a later execution or result disclosure.
        let plans = open_team_plan(self.home, self.target.profile_name(), &selection.project)
            .map_err(|_| TeamError::Denied)?;
        plans
            .with_exact_revision(&selection.plan, selection.revision, |plan| {
                check_plan_step(plan, &selection, starting)?;
                action()
            })
            .map_err(|_| TeamError::Denied)?
    }

    fn authorized<T>(
        &self,
        action: impl FnOnce(&Owner<'_>, &mut Journal, usize) -> TeamResult<T>,
    ) -> TeamResult<T> {
        let run = || {
            with_owner(
                self.home,
                self.target,
                None,
                false,
                false,
                |owner, journal| {
                    let index = journal.index(&self.grant.ticket()?, self.command.side())?;
                    let entry = journal.entry(index)?;
                    owner.check(entry, self.command.fresh())?;
                    if self.grant != &entry.grant {
                        return Err(TeamError::Conflict);
                    }
                    let result = action(owner, journal, index)?;
                    if !owner.permits(self.grant, self.command.side(), self.command.fresh()) {
                        return Err(TeamError::Denied);
                    }
                    Ok(result)
                },
            )
        };
        if self.command.fresh() {
            self.with_plan(true, run)
        } else {
            run()
        }
    }

    fn run_local(&self) -> TeamResult<Value> {
        let side = self.command.side();
        let ticket = self.grant.ticket()?;
        match self.command {
            Operation::Authorize { from, .. } => self.with_plan(true, || {
                with_owner(self.home, self.target, None, true, false, |owner, journal| {
                    let current = || owner.permits(self.grant, side, true);
                    if !current() { return Err(TeamError::Denied); }
                    journal.authorize(self.grant.clone(), side, owner.binding.clone(), from, &current)?;
                    Ok(json!({ "authorized": side, "ticket": ticket, "expires_at": self.grant.expires_at }))
                })
            }),
            Operation::Revoke { .. } | Operation::Stop | Operation::Accounting { .. } => {
                with_owner(self.home, self.target, None, false, true, |owner, journal| {
                    let index = journal.index(&ticket, side)?;
                    let row = journal.entry(index)?;
                    if row.grant != *self.grant
                        || self.target.record().instance != self.grant.party(side).instance.key
                        || owner.epoch < row.authorized_epoch
                    {
                        return Err(TeamError::Denied);
                    }
                    if matches!(self.command, Operation::Accounting { .. }) {
                        return accounting(row, &owner.binding);
                    }
                    if matches!(self.command, Operation::Revoke { .. }) {
                        journal.entry_mut(index)?.revoked = true;
                        journal.save(&|| owner.live())?;
                        return Ok(json!({ "revoked": side, "ticket": ticket }));
                    }
                    let actor = ApprovalActor::Operator { id: self.target.member().device.as_str().to_owned() };
                    let receipt = jobs::handle(journal, index, Action::Cancel, Some(actor), &|| owner.live())?;
                    // Local stop is safe after withdrawal, but grants no access
                    // to a result which may have won the race with cancellation.
                    Ok(json!({
                        "ticket": ticket,
                        "cancelled": matches!(receipt.status, State::CancelledBeforeAdmission | State::Cancelled { .. }),
                        "terminal": receipt.status.terminal(),
                    }))
                })
            }
            Operation::Recover { .. } => {
                with_owner(self.home, self.target, None, false, false, |owner, journal| {
                    let index = journal.index(&ticket, side)?;
                    let row = journal.entry_mut(index)?;
                    let current = || owner.permits(self.grant, side, false);
                    if !current() || row.revoked || row.owner != owner.binding || row.grant != *self.grant
                        || owner.epoch < row.authorized_epoch
                        || owner.epoch == self.grant.party(side).instance.coordinator.epoch
                    {
                        return Err(TeamError::Denied);
                    }
                    row.authorized_epoch = owner.epoch;
                    journal.save(&current)?;
                    Ok(json!({ "recovery_epoch": owner.epoch, "ticket": ticket, "execution": false }))
                })
            }
            Operation::Receipt { .. } => self.authorized(|owner, journal, index| {
                if side == Side::Recipient {
                    jobs::handle(journal, index, Action::Inspect, None, &|| owner.permits(self.grant, side, false))?;
                }
                self.view(journal.entry(index)?)
            }),
            _ => Err(TeamError::Denied),
        }
    }

    fn view(&self, row: &Entry) -> TeamResult<Value> {
        let render = || {
            Ok(json!({
                "side": row.side,
                "ticket": row.ticket,
                "authorized_epoch": row.authorized_epoch,
                "reserved_bytes": if row.reserved && !row.status().terminal() { row.grant.request.artifact.max_bytes.get() } else { 0 },
                "charged_bytes": row.charged(),
                "cancel_requested": row.cancel_requested,
                "awaiting_receipt": row.awaiting_receipt,
                "receipt": row.receipt,
                "stale": false,
            }))
        };
        if self.command.fresh() || row.side == Side::Recipient {
            return render();
        }
        // A superseded plan still permits accounting and a scoped stop.
        // Never publish the old findings as evidence for the new plan.
        self.with_plan(false, render).or_else(|_| {
            Ok(json!({
                "ticket": row.ticket, "stale": true,
                "terminal": row.status().terminal(), "charged_bytes": row.charged(),
                "cancel_requested": row.cancel_requested,
                "awaiting_receipt": row.awaiting_receipt.is_some(),
            }))
        })
    }

    fn prepare(&self) -> TeamResult<Command> {
        self.authorized(|owner, journal, index| {
            let row = journal.entry(index)?;
            let current = || owner.permits(self.grant, Side::Origin, self.command.fresh());
            let operation = match self.command {
                Operation::Request => Action::Admit,
                Operation::Execute => {
                    if row.cancel_requested || !row.reserved {
                        return Err(TeamError::Denied);
                    }
                    Action::Execute {
                        placement: row.status().placement().ok_or(TeamError::Denied)?,
                    }
                }
                Operation::Cancel if self.grant.allow_origin_cancel => Action::Cancel,
                Operation::Reconcile => Action::Inspect,
                _ => return Err(TeamError::Denied),
            };
            owner.check_new_work(row, operation)?;
            journal.prepare(index, operation, &current)?;
            Ok(Command {
                ticket: self.grant.ticket()?,
                operation,
            })
        })
    }

    fn check_dispatch(&self, command: &Command) -> bool {
        self.authorized(|owner, journal, index| {
            let entry = journal.entry(index)?;
            // A pause set during the dial sends nothing. One set before the
            // reply leaves the outcome unconfirmed. Reconcile recovers either
            // case without repeating the request.
            owner.check_new_work(entry, command.operation)?;
            Ok(entry.ticket == command.ticket
                && (command.operation == Action::Inspect
                    || entry.awaiting_receipt == Some(command.operation))
                && match command.operation {
                    Action::Admit => {
                        (entry.reserved && !entry.cancel_requested) || entry.status().terminal()
                    }
                    Action::Execute { placement } => {
                        entry.reserved
                            && !entry.cancel_requested
                            && entry.status().placement() == Some(placement)
                    }
                    Action::Inspect => true,
                    Action::Cancel => self.grant.allow_origin_cancel && entry.cancel_requested,
                })
        })
        .unwrap_or(false)
    }

    fn receive(&self, command: &Command, receipt: Receipt) -> TeamResult<Value> {
        if !receipt.matches(command) {
            return Err(TeamError::Conflict);
        }
        self.authorized(|owner, journal, index| {
            journal.record(index, receipt, &|| {
                owner.permits(self.grant, Side::Origin, self.command.fresh())
            })?;
            self.view(journal.entry(index)?)
        })
    }

    async fn dispatch(&self) -> Result<Value, String> {
        let route = crate::session_listener::open_peer_route(
            self.home,
            self.target.profile_name(),
            &self.target.member().device,
            &self.grant.source,
            &self.grant.destination,
        )
        .await?;
        let command = self.prepare().map_err(|error| error.to_string())?;
        let onion = OnionClient::launch(&route.client).map_err(|_| UNCERTAIN)?;
        let receipt = deliver_peer_work(
            &InternalProbeDialer::Onion(&onion),
            &route.target,
            &route.local,
            &command,
            Duration::from_secs(90),
            &ConnectCancellation::new(),
            || route.current() && self.check_dispatch(&command),
        )
        .await
        .map_err(|_| UNCERTAIN)?;
        if !route.current() {
            return Err(UNCERTAIN.into());
        }
        self.receive(&command, receipt)
            .map_err(|_| UNCERTAIN.to_owned())
    }
}

const UNCERTAIN: &str =
    "Peer outcome unconfirmed. Keep the reservation and reconcile the same specification.";

pub(super) fn execute(
    global: &GlobalArgs,
    home: &Path,
    profile: &str,
    device: &DeviceId,
    args: PeerArgs,
) -> Result<(), String> {
    let grant: Grant = read_spec(&args.spec)?;
    grant.validate().map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let instance = &grant.party(args.command.side()).instance.key.instance_id;
    let target = runtime.block_on(Target::open(home, device, Some(instance.as_str())))?;
    if target.profile_name() != profile {
        return Err("The local gateway profile changed.".into());
    }
    let local = Local {
        home,
        target: &target,
        grant: &grant,
        command: &args.command,
    };
    let output = if args.command.sends() {
        runtime.block_on(local.dispatch())?
    } else {
        local.run_local().map_err(|error| error.to_string())?
    };
    let text = serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, output)
}

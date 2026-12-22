//! Explicit bilateral read-only work on the authenticated Internal plane.
//! Each coordinator independently approves the same one-shot grant and holds
//! its own private, digest-checked artifacts. No peer bus is exposed.
//!
//! A text review only counts lines and never calls a model. For an analysis or
//! review the recipient's own model reads the approved brief and artifacts in
//! one call without tools. The recipient may also decline it or let it wait.
//! Its result is untrusted text for the owner and starts nothing. With
//! `hand-over` one approved goal or plan step is delivered in the background
//! until there is an outcome.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use clap::{Args, Subcommand, ValueEnum};
use harw_onion::OnionClient;
use harw_plan::{FileGoalStore, GoalId};
use harw_plan_bridge::team_contribution::{ContributionResult, TeamError, TeamResult};
use harw_protocol::{
    internal_probe::peer_work::{Action, Command, Receipt, State},
    uia::AssistantInstanceId,
};
use harw_session_host::uia_grants::UNTIL_REVOKED;
use harw_session_remote::{
    ConnectCancellation,
    internal_probe::{InternalProbeDialer, deliver_peer_work},
};
use harw_types::{ApprovalActor, DeviceId, NodeId, WorkId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    GlobalArgs, Printer, Target, TeamSelection, check_plan_step, open_team_plan, plan_location,
    read_spec,
};

mod accept;
mod authority;
mod grant;
mod jobs;
mod journal;
#[path = "outbox.rs"]
mod outbox;
mod receiver;
#[cfg(test)]
mod tests;
mod work;
mod workbench;
mod worker;

pub(crate) use accept::Accept;
#[cfg(test)]
pub(crate) use grant::{Destination, Endpoint};
pub(crate) use outbox::{resume, stop, stop_outcome, stoppable};
pub(crate) use receiver::Receiver;
#[cfg(test)]
pub(crate) use tests::recipient_receipt_fixture;
pub(crate) use workbench::{PeerWork, recorded, with_receipts};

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
    /// Exact joint grant JSON. Use the same file for recovery.
    #[arg(long)]
    spec: Option<PathBuf>,
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Approve exactly this request and stage its local artifacts on one side.
    ///
    /// A grant for an analysis or review without `expires_at` lasts until it
    /// is revoked, also across restarts.
    Authorize {
        #[arg(long, value_enum)]
        side: Side,
        /// One file for each artifact. Repeat it in the order of the request,
        /// with the primary artifact first.
        #[arg(long, required = true)]
        from: Vec<PathBuf>,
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
    /// Hand this approved goal or plan step to the named node, once.
    ///
    /// Repeating the command returns the same receipt and never starts the
    /// work twice. Delivery and lookup continue in the background, also after
    /// a restart. The recipient can decline the work or let it wait.
    HandOver {
        /// The node that the approved request names. No other one is used.
        #[arg(long)]
        to: String,
    },
    /// Ask the recipient to admit the work. Does not read any file here.
    /// Refused while new work is paused for the local assistant.
    ///
    /// The recipient of an analysis or review answers that it is reserved,
    /// declined or waiting, and starts reserved work itself. Repeat the request
    /// while it waits. A text review is placed and then needs `execute`.
    Request,
    /// Perform the one approved text review on the already placed attempt.
    /// An analysis or review has no such step.
    Execute,
    /// Read the original recipient receipt without admitting or starting work.
    Reconcile,
    /// Request cancellation of the exact occurrence from the origin.
    /// The answer is the real state on the recipient, which may have finished
    /// before. Handed-over work is asked about until there is an answer.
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
    /// Perform one admitted analysis or review. Started by the gateway.
    #[command(hide = true)]
    Work {
        #[arg(long)]
        instance: String,
        #[arg(long)]
        work_id: String,
    },
    /// Deliver one handed-over request. Started by `hand-over` and the gateway.
    #[command(hide = true)]
    Deliver {
        #[arg(long)]
        instance: String,
        #[arg(long)]
        work_id: String,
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
            Self::Stop | Self::Work { .. } => Side::Recipient,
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

/// The use of an analysis or review. Null as a whole or in `tokens` means that
/// it is not known, which is distinct from zero.
fn use_value(row: &Entry) -> Value {
    row.used().map_or(
        Value::Null,
        |used| json!({"tokens": used.tokens, "wall_secs": used.wall_secs}),
    )
}

fn accounting(row: &Entry, binding: &journal::Binding) -> TeamResult<Value> {
    if binding != &row.owner {
        return Err(TeamError::Denied);
    }
    let terminal = row.status().terminal();
    let mut value = json!({
        "side": row.side,
        "terminal": terminal,
        "held_bytes": if terminal { 0 } else { row.charged() },
        "settled_bytes": if terminal { row.charged() } else { 0 },
        "cancel_requested": row.cancel_requested,
        "awaiting_receipt": row.awaiting_receipt.is_some(),
        "revoked": row.revoked,
    });
    if row.grant.work().is_some() {
        value["reserved_tokens"] = json!(row.reserved_tokens());
        value["used"] = use_value(row);
    }
    Ok(value)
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
        if let Some(goal) = &self.grant.goal {
            return self.with_goal(goal, starting, action);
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

    /// As [`Self::with_plan`], for a goal of the current project. The shared
    /// lock of the goal is held through `action`.
    fn with_goal<T>(
        &self,
        goal: &GoalId,
        starting: bool,
        action: impl FnOnce() -> TeamResult<T>,
    ) -> TeamResult<T> {
        let cwd = std::env::current_dir().map_err(|_| TeamError::Denied)?;
        // Only for its checks of the project, its trust and its storage.
        plan_location(
            self.home,
            self.target.profile_name(),
            &cwd,
            &self.grant.request.project,
        )
        .map_err(|_| TeamError::Denied)?;
        let project =
            harw_home::project::discover_project(&cwd, &[]).map_err(|_| TeamError::Denied)?;
        let root = harw_home::project::ProjectHome::at(&project)
            .goals_dir()
            .join(crate::DEFAULT_GOAL_SPACE);
        FileGoalStore::with_selected_snapshot(&root, goal.as_str(), |current| {
            self.grant.check_goal(current, starting)?;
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
                with_owner(
                    self.home,
                    self.target,
                    None,
                    true,
                    false,
                    |owner, journal| {
                        let current = || owner.permits(self.grant, side, true);
                        if !current() {
                            return Err(TeamError::Denied);
                        }
                        journal.authorize(
                            self.grant.clone(),
                            side,
                            owner.binding.clone(),
                            from,
                            &current,
                        )?;
                        let until_revoked = self.grant.expires_at == UNTIL_REVOKED;
                        Ok(json!({
                            "authorized": side, "ticket": ticket,
                            "expires_at": (!until_revoked).then_some(self.grant.expires_at),
                            "until_revoked": until_revoked,
                        }))
                    },
                )
            }),
            Operation::Revoke { .. } | Operation::Stop | Operation::Accounting { .. } => {
                with_owner(
                    self.home,
                    self.target,
                    None,
                    false,
                    true,
                    |owner, journal| {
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
                        let actor = ApprovalActor::Operator {
                            id: self.target.member().device.as_str().to_owned(),
                        };
                        let receipt =
                            jobs::handle(journal, index, Action::Cancel, Some(actor), &|| {
                                owner.live()
                            })?;
                        // Local stop is safe after withdrawal, but grants no access
                        // to a result which may have won the race with cancellation.
                        Ok(json!({
                            "ticket": ticket,
                            "cancelled": matches!(receipt.status, State::CancelledBeforeAdmission | State::Cancelled { .. }),
                            "terminal": receipt.status.terminal(),
                        }))
                    },
                )
            }
            Operation::Recover { .. } => with_owner(
                self.home,
                self.target,
                None,
                false,
                false,
                |owner, journal| {
                    let index = journal.index(&ticket, side)?;
                    let row = journal.entry_mut(index)?;
                    let current = || owner.permits(self.grant, side, false);
                    if !current()
                        || row.revoked
                        || row.owner != owner.binding
                        || row.grant != *self.grant
                        || owner.epoch < row.authorized_epoch
                        || owner.epoch == self.grant.party(side).instance.coordinator.epoch
                    {
                        return Err(TeamError::Denied);
                    }
                    row.authorized_epoch = owner.epoch;
                    journal.save(&current)?;
                    Ok(
                        json!({ "recovery_epoch": owner.epoch, "ticket": ticket, "execution": false }),
                    )
                },
            ),
            Operation::Receipt { .. } => self.authorized(|owner, journal, index| {
                let output = if side == Side::Recipient {
                    jobs::handle(journal, index, Action::Inspect, None, &|| {
                        owner.permits(self.grant, side, false)
                    })?
                    .output
                } else {
                    None
                };
                self.view(journal, index, output)
            }),
            _ => Err(TeamError::Denied),
        }
    }

    /// `output` is the result in the recipient's own job. The origin reads the
    /// one that it stored.
    fn view(
        &self,
        journal: &Journal,
        index: usize,
        output: Option<Box<ContributionResult>>,
    ) -> TeamResult<Value> {
        let row = journal.entry(index)?;
        let output = match row.side {
            Side::Origin => journal.result(index)?.map(Box::new),
            Side::Recipient => output,
        };
        let render = || {
            let mut value = json!({
                "side": row.side,
                "ticket": row.ticket,
                "authorized_epoch": row.authorized_epoch,
                "reserved_bytes": if row.reserved && !row.status().terminal() { row.grant.allowance() } else { 0 },
                "charged_bytes": row.charged(),
                "cancel_requested": row.cancel_requested,
                "awaiting_receipt": row.awaiting_receipt,
                "receipt": row.receipt,
                "stale": false,
            });
            if row.grant.work().is_some() {
                value["used"] = use_value(row);
                if let Some(output) = &output {
                    value["untrusted_result"] = json!(output);
                }
            }
            Ok(value)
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
                    if row.cancel_requested || !row.reserved || self.grant.work().is_some() {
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
            self.grant.command(operation)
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
            self.view(journal, index, None)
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
    if let Operation::Work { instance, work_id } | Operation::Deliver { instance, work_id } =
        &args.command
    {
        let instance =
            AssistantInstanceId::parse(instance).map_err(|_| "Invalid assistant instance.")?;
        let work = WorkId::try_from_str(work_id).map_err(|_| "Invalid work ID.")?;
        return if matches!(args.command, Operation::Work { .. }) {
            worker::run(home, profile, device, &instance, &work)
        } else {
            outbox::deliver(home, profile, device, &instance, &work)
        };
    }
    let spec = args
        .spec
        .as_deref()
        .ok_or("Peer commands require the grant as --spec.")?;
    let grant: Grant = read_spec(spec)?;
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
    let output = match &args.command {
        Operation::HandOver { to } => {
            let to = NodeId::try_from_str(to.as_str()).map_err(|_| "Invalid node ID.")?;
            outbox::hand_over(home, &target, &grant, &to, &runtime)?
        }
        Operation::Cancel => outbox::cancel(home, &target, &grant, &runtime)?,
        command if command.sends() => runtime.block_on(local.dispatch())?,
        _ => local.run_local().map_err(|error| error.to_string())?,
    };
    let text = serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, output)
}

//! One task for several assistants, their answers next to each other and the
//! draft of a critique.
//!
//! An answer belongs to a task by the stored request itself, so nothing else is
//! recorded. Every answer stays visible with its author and state, also one
//! that failed or was cancelled. No answer is preferred, and no result is
//! handed to another assistant here: a critique needs its own owner grant,
//! which is only drafted as a file.

use std::{
    fs::{File, OpenOptions},
    io::Write as _,
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use harw_plan_bridge::team_contribution::{
    ApprovedArtifact, ContributionRequest, ContributionResult, ContributionSpec,
    ContributionStatus, MAX_WORK_TOKENS, MAX_WORK_WALL_SECS, PeerReadGrant, TeamContributionRow,
    TeamLedgerView, TeamPeer, WorkTerms,
};
use harw_protocol::uia::{
    ASSISTANT_COOPERATION_PAGE, ASSISTANT_TASK_RECIPIENTS, AssistantCheckOutcome,
    AssistantComparedTask, AssistantComparisonRow, AssistantContribution,
    AssistantContributionKind as Kind, AssistantContributionState as State,
    AssistantCooperationChange as Change, AssistantCooperationGrant, AssistantInstanceId,
    AssistantInstanceRef, AssistantResultComparison, CoordinatorRef,
};
use harw_session_host::{HostError, record::RecordStore, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, DeviceId};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    TeamOperation, WORK_PAUSED,
    groups::{
        Decision, Owner, Parts, Rows, Use, confirmed, digest, invalid, message, open_target, print,
        requested_all,
    },
    perform, read_spec, with_team_epoch,
};
use crate::cli::GlobalArgs;

/// Leaves room for the rest of the reply in one review message of 64 KiB.
const MAX_COMPARISON_BYTES: usize = 52 * 1024;

const NO_ANSWER: &str = "There is no analysis or review with this handle.";
const NO_GRANT: &str = "A grant of this task changed, is gone or is used by other work. Read the grants again. Nothing was started.";
const NOT_ASSIGNABLE: &str = "The task cannot be assigned. Every grant must be current and unused, come from the same assistant and name exactly these artifacts. Every assistant must be a member of the team, and all parts together must fit its limits. Nothing was started.";
const INCOMPLETE: &str = "The task was not accepted for every assistant. Read the answers before you confirm it again. Accepted parts are never repeated.";

#[derive(Args, Debug)]
pub(super) struct CompareArgs {
    /// Any current assistant of the owner. Needed only if there are several.
    #[arg(long, global = true)]
    instance: Option<String>,
    #[command(subcommand)]
    command: CompareCommand,
}

#[derive(Subcommand, Debug)]
enum CompareCommand {
    /// Show every answer to the task of one contribution, with the criteria on
    /// which the assistants differ.
    Show {
        /// Handle of any one of the contributions.
        #[arg(long)]
        contribution: String,
    },
    /// Give one task to two or more assistants. Without a confirmation this
    /// only shows the review. Run this in the project of the plan, like
    /// `contribute`.
    Assign {
        /// Exact JSON of an `assign_task` change.
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Write the result of one contribution and the draft of a grant for its
    /// critique into two new private files. This grants and shares nothing.
    Critique(CritiqueArgs),
}

#[derive(Args, Debug)]
struct CritiqueArgs {
    /// Handle of the finished contribution.
    #[arg(long)]
    contribution: String,
    /// Assistant that would write the critique.
    #[arg(long)]
    recipient: String,
    #[arg(long)]
    max_tokens: NonZeroU64,
    #[arg(long)]
    wall_secs: NonZeroU32,
    #[arg(long)]
    expires_at: Timestamp,
    /// New file for the exact result.
    #[arg(long)]
    result: PathBuf,
    /// New file for the draft of the grant.
    #[arg(long)]
    grant: PathBuf,
}

/// Whether both requests ask the same thing of two assistants. A repeated
/// request ID alone never joins different texts.
fn same_task(a: &ContributionRequest, b: &ContributionRequest) -> bool {
    let (Some(first), Some(second)) = (&a.work, &b.work) else {
        return false;
    };
    a.issuer.instance.key == b.issuer.instance.key
        && first.request_id == second.request_id
        && first.kind == second.kind
        && first.brief == second.brief
        && first.criteria == second.criteria
        // Neither request repeats a digest.
        && a.artifacts().count() == b.artifacts().count()
        && a.artifacts()
            .all(|artifact| b.artifacts().any(|other| other.digest == artifact.digest))
}

/// One outcome for each criterion in the order of the task.
fn outcomes(
    spec: &ContributionSpec,
    result: &ContributionResult,
) -> Option<Vec<AssistantCheckOutcome>> {
    let found = spec.criteria.iter().map(|criterion| {
        let mut checks = result.checks.iter();
        checks
            .find(|check| check.criterion == *criterion)
            .map(|check| check.outcome)
    });
    found
        .collect::<Option<Vec<_>>>()
        .filter(|found| found.len() == result.checks.len())
}

/// Every answer to the task of this contribution. Only the typed fields of the
/// results are part of it. A text that does not fit is marked and stays
/// readable in the receipt.
pub(super) fn comparison(
    rows: &Rows,
    contribution: &str,
) -> Result<AssistantResultComparison, HostError> {
    let asked = rows.uses.get(contribution).ok_or(HostError::NotFound)?;
    let team = rows.origins.get(contribution).ok_or(HostError::NotFound)?;
    let spec = asked
        .request
        .work
        .as_deref()
        .filter(|spec| spec.kind != Kind::VerifyArtifact)
        .ok_or(HostError::NotFound)?;
    let mut answers: Vec<(&AssistantContribution, &Use)> = rows
        .contributions
        .iter()
        .filter(|row| rows.origins.get(&row.id) == Some(team))
        .filter_map(|row| Some((row, rows.uses.get(&row.id)?)))
        .filter(|(_, used)| same_task(&asked.request, &used.request))
        .collect();
    answers.sort_by(|(a, _), (b, _)| {
        let author = a.recipient.as_str().cmp(b.recipient.as_str());
        author.then_with(|| a.id.cmp(&b.id))
    });
    let limited = answers.len() > ASSISTANT_TASK_RECIPIENTS;
    if limited {
        // The order stays, because the one that was asked for comes later.
        let own = answers
            .iter()
            .skip(ASSISTANT_TASK_RECIPIENTS)
            .find(|(row, _)| row.id == contribution)
            .copied();
        answers.truncate(ASSISTANT_TASK_RECIPIENTS);
        if let Some(own) = own {
            answers.pop();
            answers.push(own);
        }
    }
    let first = answers.first().ok_or(HostError::NotFound)?.0;
    let task = AssistantComparedTask {
        issuer: first.issuer.clone(),
        group: first.group.clone(),
        kind: spec.kind,
        brief: spec.brief.clone(),
        criteria: spec.criteria.clone(),
    };
    let critiques = critiques(rows, &answers, &task.issuer);
    let results: Vec<_> = answers
        .iter()
        .map(|(row, used)| {
            let result = used.output.as_ref().filter(|_| row.state == State::Completed)?;
            Some((result, outcomes(spec, result)?))
        })
        .collect();
    let mut found = AssistantResultComparison {
        task,
        rows: answers
            .iter()
            .zip(&results)
            .map(|((row, used), result)| AssistantComparisonRow {
                contribution: (*row).clone(),
                outcomes: result
                    .as_ref()
                    .map(|(_, outcomes)| outcomes.clone())
                    .unwrap_or_default(),
                output: None,
                omitted: false,
                tokens: used.tokens,
                wall_secs: used.wall_secs,
            })
            .collect(),
        critiques,
        limited,
    };
    let mut size = encoded(&found)?;
    for (row, result) in found.rows.iter_mut().zip(results) {
        let Some((result, _)) = result else {
            continue;
        };
        let added = encoded(result)?.saturating_add(r#""output":,"#.len());
        let total = size.saturating_add(added);
        if total <= MAX_COMPARISON_BYTES {
            size = total;
            row.output = Some(result.clone());
        } else {
            row.omitted = true;
        }
    }
    Ok(found)
}

fn encoded(value: &impl serde::Serialize) -> Result<usize, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|_| invalid())
}

/// Existing and unused review grants that share one of these results with an
/// assistant other than its author.
fn critiques(
    rows: &Rows,
    answers: &[(&AssistantContribution, &Use)],
    issuer: &AssistantInstanceId,
) -> Vec<AssistantCooperationGrant> {
    let shares = |grant: &AssistantCooperationGrant| {
        answers.iter().any(|(row, _)| {
            row.recipient != grant.recipient
                && row
                    .result
                    .is_some_and(|result| grant.artifacts.iter().any(|item| item.digest == result))
        })
    };
    rows.grants
        .iter()
        .filter(|grant| {
            grant.kind == Kind::Review
                && grant.group.is_some()
                && !grant.revoked
                && grant.expires_at > rows.checked_at
                && grant.issuer == *issuer
                && !rows.slots.contains_key(&grant.id)
                && shares(grant)
        })
        .take(ASSISTANT_COOPERATION_PAGE)
        .cloned()
        .collect()
}

pub(super) fn execute(
    global: &GlobalArgs,
    home: &Path,
    profile: &str,
    device: &DeviceId,
    args: CompareArgs,
) -> Result<(), String> {
    let instance = args.instance.as_deref();
    match args.command {
        CompareCommand::Show { contribution } => {
            let output = with_owner(home, profile, device, instance, |owner| {
                show(owner, &contribution)
            })?;
            print(global, output)
        }
        CompareCommand::Assign { spec, confirm } => {
            let change: Change = read_spec(&spec)?;
            if !matches!(change, Change::AssignTask { .. }) || change.validate().is_err() {
                return Err("The specification is not a valid task for several assistants.".into());
            }
            let (output, parts) = with_owner(home, profile, device, instance, |owner| {
                assign(owner, &change, confirm.as_deref())
            })?;
            let Some(parts) = parts else {
                return print(global, output);
            };
            // No lock is held here, because every submission takes its own.
            let (answers, complete) = submit_all(parts, |request| {
                perform(
                    home,
                    profile,
                    device,
                    TeamOperation::Contribute(request, None),
                    None,
                )
            });
            let state = if complete { "applied" } else { "partial" };
            print(
                global,
                json!({ "state": state, "recipients": answers, "rights_granted": false }),
            )?;
            complete.then_some(()).ok_or_else(|| INCOMPLETE.to_owned())
        }
        CompareCommand::Critique(args) => {
            let recipient =
                AssistantInstanceId::parse(&args.recipient).map_err(|_| "Invalid recipient.")?;
            let (grant, result) = with_owner(home, profile, device, instance, |owner| {
                critique(owner, &args, &recipient)
            })?;
            let draft = serde_json::to_vec_pretty(&grant).map_err(|error| error.to_string())?;
            write_new(&[(&args.result, &result), (&args.grant, &draft)])?;
            print(
                global,
                json!({
                    "state": "drafted",
                    "recipient": recipient,
                    "result": {"file": args.result, "digest": grant.artifact.digest, "bytes": result.len()},
                    "grant": {"file": args.grant, "content": grant},
                    "rights_granted": false,
                    "next": "Nothing is granted or shared yet. Check both files, then run `grant` with the grant and `publish` with the grant and the result. The critique can be requested after that.",
                }),
            )
        }
    }
}

/// The local owner at the current epoch, as for the shared plan.
fn with_owner<T>(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: Option<&str>,
    operation: impl FnOnce(&Owner<'_>) -> Result<T, HostError>,
) -> Result<T, String> {
    let target = open_target(home, profile, device, instance)?;
    target
        .with_current_catalog(|_, record| {
            let records = RecordStore::new(&target.remote_dir().join("host"));
            let epoch = records.durable_epoch()?;
            with_team_epoch(target.remote_dir(), &records, epoch, false, || {
                operation(&Owner::local(home, &target, record, epoch)?)
            })
        })
        .map_err(message)
}

fn denied(text: &str) -> HostError {
    HostError::Denied(text.into())
}

fn show(owner: &Owner<'_>, contribution: &str) -> Result<Value, HostError> {
    let rows = owner.rows(&owner.book()?, Timestamp::now(), false)?;
    let found = comparison(&rows, contribution).map_err(|error| match error {
        HostError::NotFound => denied(NO_ANSWER),
        other => other,
    })?;
    Ok(described(&found))
}

fn described(found: &AssistantResultComparison) -> Value {
    let criteria = |wanted: &dyn Fn(usize) -> bool| -> Vec<&String> {
        let named = found.task.criteria.iter().enumerate();
        named
            .filter(|(index, _)| wanted(*index))
            .map(|(_, criterion)| criterion)
            .collect()
    };
    json!({
        "task": found.task,
        "answers": found.rows,
        // One assistant says met and another one says not met.
        "disagreements": criteria(&|index| found.disagreement(index)),
        "unresolved": criteria(&|index| found.unresolved(index)),
        "without_result": found.missing(),
        "more_answers_exist": found.limited,
        "critique_grants": found.critiques,
        "note": "Every answer is an unverified statement of its author.",
    })
}

/// One part of a task on its way to the ledger.
struct Part {
    recipient: AssistantInstanceId,
    /// Accepted by an earlier call.
    stored: bool,
    request: ContributionRequest,
}

/// The parts in the order of the task.
fn ordered(change: &Change, parts: Parts) -> Vec<Part> {
    let Change::AssignTask { recipients, .. } = change else {
        return Vec::new();
    };
    let part = |request: ContributionRequest, stored| Part {
        recipient: request.recipient.instance.key.instance_id.clone(),
        stored,
        request,
    };
    let stored = parts.stored.into_iter().map(|request| part(request, true));
    let open = parts.open.into_iter().map(|open| part(open.request, false));
    let mut rows: Vec<Part> = stored.chain(open).collect();
    rows.sort_by_key(|row| recipients.iter().position(|to| to.recipient == row.recipient));
    rows
}

/// The review of a task, or its parts once the owner confirmed exactly this.
/// Their sum is compared with the limits of the team here, before any part is
/// submitted. Every submission checks its own part again.
fn assign(
    owner: &Owner<'_>,
    change: &Change,
    confirm: Option<&str>,
) -> Result<(Value, Option<Vec<Part>>), HostError> {
    let Change::AssignTask {
        group,
        recipients,
        task,
        ..
    } = change
    else {
        return Err(HostError::Revoked);
    };
    let now = Timestamp::now();
    let book = owner.book()?;
    let views = owner.views(now)?;
    // The first grant names the issuer, and every other one has to match it.
    let issuer = views
        .iter()
        .filter(|view| view.team_id == *group)
        .flat_map(|view| &view.grants)
        .find(|row| recipients.first().is_some_and(|to| row.id.to_string() == to.grant))
        .map(|row| &row.grant.issuer.instance.key.instance_id)
        .ok_or_else(|| denied(NO_GRANT))?;
    let parts = requested_all(&book, &views, change, issuer, now).map_err(|decision| {
        denied(match decision {
            Decision::Conflict(_) => NO_GRANT,
            _ => NOT_ASSIGNABLE,
        })
    })?;
    let parts = ordered(change, parts);
    let requests: Vec<_> = parts.iter().map(|part| (part.stored, &part.request)).collect();
    let review = digest(&(
        "harw.team.task.review/v1",
        owner.scope,
        owner.epoch,
        change,
        requests,
    ))?;
    if confirmed(confirm, review)? {
        return Ok((Value::Null, Some(parts)));
    }
    let rows: Vec<Value> = recipients
        .iter()
        .zip(&parts)
        .map(|(to, part)| {
            json!({
                "recipient": to.recipient,
                "state": if part.stored { "stored" } else { "open" },
                "grant": to.grant,
                "max_tokens": to.max_tokens,
                "wall_secs": to.wall_secs,
                "deadline": to.deadline,
            })
        })
        .collect();
    let total = recipients.iter().try_fold((0_u64, 0_u64), |sum, to| {
        Some((
            sum.0.checked_add(to.max_tokens.get())?,
            sum.1.checked_add(u64::from(to.wall_secs.get()))?,
        ))
    });
    let output = json!({
        "state": "preview",
        "group": group,
        "issuer": issuer,
        "task": task,
        "recipients": rows,
        "total": total.map(|(tokens, wall)| json!({"max_tokens": tokens, "wall_secs": wall})),
        // Every named assistant and its model provider receives these.
        "shared": task.artifacts,
        "rights_granted": false,
        "confirmation": review,
    });
    Ok((output, None))
}

/// Submit each open part once and stop at the first one that is not accepted.
/// Nothing is tried again. True if every part is accepted.
fn submit_all(
    parts: Vec<Part>,
    mut submit: impl FnMut(ContributionRequest) -> Result<Value, String>,
) -> (Vec<Value>, bool) {
    let mut stopped = false;
    let answers = parts
        .into_iter()
        .map(|part| {
            let recipient = part.recipient;
            if stopped {
                return json!({"recipient": recipient, "state": "not_submitted"});
            }
            let accepted = if part.stored { "stored" } else { "admitted" };
            match submit(part.request) {
                Ok(output) => json!({
                    "recipient": recipient,
                    "state": accepted,
                    "status": output["status"],
                    "work_id": output["work_id"],
                    "worker": output["worker"],
                }),
                // Stored work stays accepted. Repeating its request could only
                // have started a missing worker.
                Err(error) if part.stored => json!({
                    "recipient": recipient, "state": accepted, "error": error,
                }),
                Err(error) => {
                    stopped = true;
                    let state = if error == WORK_PAUSED {
                        "not_submitted"
                    } else {
                        "unconfirmed"
                    };
                    json!({"recipient": recipient, "state": state, "error": error})
                }
            }
        })
        .collect();
    (answers, !stopped)
}

/// The draft of a grant for the critique and the exact result it names. The
/// result is compared with the stored digest, and nothing is stored.
fn critique(
    owner: &Owner<'_>,
    args: &CritiqueArgs,
    recipient: &AssistantInstanceId,
) -> Result<(PeerReadGrant, Vec<u8>), HostError> {
    let now = Timestamp::now();
    if args.expires_at <= now {
        return Err(denied("The end of the grant must be ahead."));
    }
    if args.max_tokens.get() > MAX_WORK_TOKENS || args.wall_secs.get() > MAX_WORK_WALL_SECS {
        return Err(HostError::Denied(format!(
            "One critique has at most {MAX_WORK_TOKENS} tokens and {MAX_WORK_WALL_SECS} seconds."
        )));
    }
    let views = owner.views(now)?;
    let (view, row) = views
        .iter()
        .find_map(|view| {
            let mut rows = view.contributions.iter();
            let row = rows.find(|row| row.id.to_string() == args.contribution)?;
            Some((view, row))
        })
        .ok_or_else(|| denied(NO_ANSWER))?;
    let issuer = &row.receipt.request.issuer.instance.key.instance_id;
    let records = owner
        .assistants([issuer, recipient].into_iter())?
        .filter(|records| records.iter().all(PersonalUiaRecord::is_active));
    let Some([issuer, critic]) = records.as_deref() else {
        return Err(denied(
            "The recipient and the assistant that asked for the work must be active assistants of this profile.",
        ));
    };
    let peer = |record: &PersonalUiaRecord| TeamPeer {
        instance: AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch: owner.epoch,
            },
        },
        config_revision: record.config_revision,
    };
    let terms = WorkTerms {
        kind: Kind::Review,
        artifacts: Vec::new(),
        max_tokens: args.max_tokens,
        wall_secs: args.wall_secs,
    };
    draft(view, row, peer(issuer), peer(critic), terms, args.expires_at).map_err(denied)
}

fn draft(
    view: &TeamLedgerView,
    row: &TeamContributionRow,
    issuer: TeamPeer,
    recipient: TeamPeer,
    terms: WorkTerms,
    expires_at: Timestamp,
) -> Result<(PeerReadGrant, Vec<u8>), &'static str> {
    let request = &row.receipt.request;
    let (ContributionStatus::Verified { evidence }, Some(result)) =
        (row.receipt.status, row.output.as_deref())
    else {
        return Err("Only a finished analysis or review has a result to critique.");
    };
    let critic = &recipient.instance.key;
    if *critic == request.recipient.instance.key {
        return Err("An assistant cannot critique its own result.");
    }
    if *critic == request.issuer.instance.key {
        return Err("The assistant that asks for a critique cannot write it.");
    }
    let bytes = serde_json::to_vec(result).map_err(|_| "The stored result is unreadable.")?;
    let size = u32::try_from(bytes.len()).ok().and_then(NonZeroU32::new);
    let max_bytes = size
        .filter(|size| size.get() == evidence.bytes && ContentDigest::of(&bytes) == evidence.digest)
        .ok_or("The stored result does not match its digest.")?;
    // All grants of a ledger have its present plan revision and byte limit.
    let current = &view
        .grants
        .first()
        .ok_or("The team has no grant at the present plan revision.")?
        .grant;
    let grants = view
        .grants
        .iter()
        .map(|row| (&row.grant.step, row.grant.occurrence));
    let used = view.contributions.iter().map(|row| {
        let request = &row.receipt.request;
        (&request.step, request.occurrence)
    });
    let occurrence = grants
        .chain(used)
        .filter(|(step, _)| **step == request.step)
        .map(|(_, occurrence)| occurrence)
        .max()
        .unwrap_or(NonZeroU64::MIN)
        .checked_add(1)
        .ok_or("The plan step has no free occurrence.")?;
    let grant = PeerReadGrant {
        team_id: view.team_id.clone(),
        project: current.project.clone(),
        plan_id: current.plan_id.clone(),
        plan_revision: current.plan_revision,
        step: request.step.clone(),
        contribution_revision: request.contribution_revision,
        occurrence,
        issuer,
        recipient,
        artifact: ApprovedArtifact {
            digest: evidence.digest,
            max_bytes,
        },
        revision: NonZeroU64::MIN,
        expires_at,
        team_bytes: current.team_bytes,
        revoked: false,
        work: Some(terms),
    };
    Ok((grant, bytes))
}

/// Create all files or none. An existing file or link is never touched.
fn write_new(files: &[(&PathBuf, &Vec<u8>)]) -> Result<(), String> {
    let mut created: Vec<(&Path, File)> = Vec::with_capacity(files.len());
    let written = (|| {
        for (path, _) in files {
            let mut options = OpenOptions::new();
            let file = options
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            created.push((path.as_path(), file));
        }
        for ((_, file), (_, bytes)) in created.iter_mut().zip(files) {
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        Ok::<(), std::io::Error>(())
    })();
    written.map_err(|error| {
        for (path, _) in &created {
            // Only files that this call created itself.
            let _ = std::fs::remove_file(path);
        }
        format!("The files were not written. Both must be new: {error}")
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use clap::Parser as _;
    use harw_plan_bridge::team_contribution::ArtifactRead;
    use harw_protocol::uia::AssistantSharedItem;

    use super::{
        super::groups::tests::{
            TestResult, ask, at, book, build, grant_row, requested_row, review_by, view,
        },
        *,
    };

    /// A finished answer of this assistant, with its result.
    fn answered(
        recipient: &str,
        occurrence: u64,
        outcome: &str,
        finding: &str,
    ) -> TestResult<TeamContributionRow> {
        let grant = review_by(recipient, occurrence)?;
        let output: ContributionResult = serde_json::from_value(json!({
            "findings": vec![finding; 16],
            "checks": [{"criterion": "Times fit", "outcome": outcome}],
        }))?;
        let bytes = serde_json::to_vec(&output)?;
        let evidence = ArtifactRead {
            digest: ContentDigest::of(&bytes),
            bytes: u32::try_from(bytes.len())?,
        };
        let change = ask(&grant, json!({}))?;
        let mut row = requested_row(&grant, &change, ContributionStatus::Verified { evidence })?;
        row.output = Some(Box::new(output));
        row.tokens = None;
        Ok(row)
    }

    fn authors(found: &AssistantResultComparison) -> Vec<&str> {
        let rows = found.rows.iter();
        rows.map(|row| row.contribution.recipient.as_str())
            .collect()
    }

    #[test]
    fn answers_to_one_task_stay_together_and_apart_from_others() -> TestResult {
        let met = answered("two", 1, "met", "Both arrive at noon.")?;
        let not_met = answered("three", 2, "not_met", "The train is late.")?;
        let failing = review_by("four", 3)?;
        let failed = requested_row(
            &failing,
            // Another budget is still the same task.
            &ask(&failing, json!({"max_tokens": 100}))?,
            ContributionStatus::Failed,
        )?;
        let stopped = review_by("five", 4)?;
        let cancelled = requested_row(
            &stopped,
            &ask(&stopped, json!({}))?,
            ContributionStatus::Cancelled { started: true },
        )?;
        // The same request ID with another text or other criteria.
        let mut foreign = Vec::new();
        for (occurrence, other) in [
            (5, json!({"brief": "Something else"})),
            (6, json!({"criteria": ["Costs fit"]})),
        ] {
            let grant = review_by("six", occurrence)?;
            foreign.push(requested_row(
                &grant,
                &ask(&grant, other)?,
                ContributionStatus::Failed,
            )?);
        }
        let id = failed.id.to_string();
        let mut rows = vec![met, not_met, failed, cancelled];
        rows.extend(foreign);
        let rows = build(&book()?, &[view("travel", vec![], rows)])?;
        let found = comparison(&rows, &id)?;
        assert_eq!(authors(&found), ["five", "four", "three", "two"]);
        let states: Vec<_> = found.rows.iter().map(|row| row.contribution.state).collect();
        assert_eq!(
            states,
            [
                State::Cancelled,
                State::Failed,
                State::Completed,
                State::Completed
            ]
        );
        assert_eq!(found.missing(), 2);
        assert!(found.disagreement(0) && !found.unresolved(0) && !found.limited);
        assert_eq!(found.rows[3].tokens, None);
        assert!(found.rows[0].output.is_none() && !found.rows[0].omitted);
        let shown = described(&found);
        assert_eq!(shown["disagreements"], json!(["Times fit"]));
        assert_eq!(shown["unresolved"], json!([]));

        assert!(matches!(
            comparison(&rows, &"12".repeat(32)),
            Err(HostError::NotFound)
        ));
        Ok(())
    }

    #[test]
    fn long_results_are_marked_and_the_asked_answer_is_kept() -> TestResult {
        let long = "a".repeat(1024);
        let mut rows = (1..=10)
            .map(|index| answered(&format!("member-{index:02}"), index, "met", &long))
            .collect::<TestResult<Vec<_>>>()?;
        let asked = rows[9].id.to_string();
        let found = comparison(
            &build(&book()?, &[view("travel", vec![], rows.clone())])?,
            &asked,
        )?;
        assert!(found.limited && found.rows.len() == ASSISTANT_TASK_RECIPIENTS);
        assert_eq!(found.rows[7].contribution.id, asked);
        assert!(encoded(&found)? <= MAX_COMPARISON_BYTES);
        assert!(found.rows[0].output.is_some() && found.rows[7].omitted);
        assert_eq!(found.missing(), 0);
        for row in &found.rows {
            assert_eq!(row.outcomes, [AssistantCheckOutcome::Met]);
            assert!(row.omitted != row.output.is_some());
        }
        rows.truncate(8);
        let id = rows[0].id.to_string();
        let found = comparison(&build(&book()?, &[view("travel", vec![], rows)])?, &id)?;
        assert!(!found.limited && found.rows.len() == 8);
        Ok(())
    }

    #[test]
    fn only_open_review_grants_for_a_shown_result_are_offered() -> TestResult {
        let done = answered("two", 1, "met", "Both arrive at noon.")?;
        let ContributionStatus::Verified { evidence } = done.receipt.status else {
            return Err("result".into());
        };
        let shares = |recipient: &str, occurrence, expires_at| -> TestResult<PeerReadGrant> {
            let mut grant = review_by(recipient, occurrence)?;
            grant.artifact.digest = evidence.digest;
            grant.expires_at = at(expires_at)?;
            Ok(grant)
        };
        let open = shares("three", 2, 500)?;
        let mut revoked = shares("three", 3, 500)?;
        revoked.revoked = true;
        let used = shares("three", 4, 500)?;
        let request = Change::RequestContribution {
            request_id: "critique".into(),
            group: "travel".into(),
            grant: grant_row(used.clone())?.id.to_string(),
            grant_revision: used.revision,
            recipient: used.recipient.instance.key.instance_id.clone(),
            kind: Kind::Review,
            spec: serde_json::from_value(json!({
                "brief": "Judge the result",
                "artifacts": used.artifacts().map(|artifact| artifact.digest).collect::<Vec<_>>(),
                "max_tokens": 400, "wall_secs": 100, "deadline": at(400)?,
            }))?,
        };
        let taken = requested_row(&used, &request, ContributionStatus::Pending)?;
        let expected = grant_row(open.clone())?.id.to_string();
        let grants = [
            open,
            revoked,
            used,
            shares("three", 5, 100)?,
            // The author itself, and a grant for something else.
            shares("two", 6, 500)?,
            review_by("three", 7)?,
        ]
        .into_iter()
        .map(grant_row)
        .collect::<TestResult<Vec<_>>>()?;
        let id = done.id.to_string();
        let rows = build(&book()?, &[view("travel", grants, vec![done, taken])])?;
        let found = comparison(&rows, &id)?;
        let offered: Vec<_> = found.critiques.iter().map(|grant| &grant.id).collect();
        assert_eq!(offered, [&expected]);
        let shared: Vec<&AssistantSharedItem> = found.critiques[0].artifacts.iter().collect();
        assert!(shared.iter().any(|item| item.digest == evidence.digest));
        assert_eq!(authors(&found), ["two"]);
        Ok(())
    }

    #[test]
    fn a_critique_is_drafted_for_the_exact_result_of_another_assistant() -> TestResult {
        let done = answered("two", 1, "met", "Both arrive at noon.")?;
        let grants = vec![
            grant_row(review_by("two", 1)?)?,
            grant_row(review_by("three", 4)?)?,
        ];
        let team = view("travel", grants, vec![done.clone()]);
        let issuer = done.receipt.request.issuer.clone();
        let critic = review_by("three", 1)?.recipient;
        let drafted = |row: &TeamContributionRow, critic: &TeamPeer| -> TestResult<_> {
            let terms = review_by("three", 1)?.work.ok_or("terms")?;
            let end = at(900)?;
            Ok(draft(
                &team,
                row,
                issuer.clone(),
                critic.clone(),
                WorkTerms {
                    artifacts: vec![],
                    ..terms
                },
                end,
            ))
        };
        let (grant, bytes) = drafted(&done, &critic)??;
        assert_eq!(grant.artifact.digest, ContentDigest::of(&bytes));
        assert_eq!(usize::try_from(grant.artifact.max_bytes.get())?, bytes.len());
        assert_eq!((grant.occurrence.get(), grant.revision.get()), (5, 1));
        assert!(!grant.revoked && grant.artifacts().count() == 1);
        assert_eq!(grant.team_bytes, team.grants[0].grant.team_bytes);

        let author = done.receipt.request.recipient.clone();
        assert!(drafted(&done, &author)?.is_err());
        assert!(drafted(&done, &issuer)?.is_err());
        let mut open = done.clone();
        open.receipt.status = ContributionStatus::Pending;
        assert!(drafted(&open, &critic)?.is_err());
        let mut changed = done.clone();
        let output = changed.output.as_mut().ok_or("output")?;
        output.limitations.push("Added later".into());
        assert!(drafted(&changed, &critic)?.is_err());
        Ok(())
    }

    #[test]
    fn a_task_stops_at_the_first_part_that_is_not_accepted() -> TestResult {
        let part = |recipient: &str, stored| -> TestResult<Part> {
            let grant = review_by(recipient, 1)?;
            Ok(Part {
                recipient: grant.recipient.instance.key.instance_id.clone(),
                stored,
                request: ContributionRequest::for_grant(&grant, None),
            })
        };
        let parts = || {
            [("two", true), ("three", false), ("four", false), ("five", false)]
                .into_iter()
                .map(|(recipient, stored)| part(recipient, stored))
                .collect::<TestResult<Vec<_>>>()
        };
        for (error, state) in [("lost", "unconfirmed"), (WORK_PAUSED, "not_submitted")] {
            let mut calls = 0;
            let (answers, complete) = submit_all(parts()?, |request| {
                calls += 1;
                match request.recipient.instance.key.instance_id.as_str() {
                    "four" => Err(error.into()),
                    _ => Ok(json!({"status": {"state": "admitted"}, "work_id": "work:1"})),
                }
            });
            let states: Vec<_> = answers.iter().map(|row| row["state"].clone()).collect();
            assert_eq!(states, ["stored", "admitted", state, "not_submitted"]);
            assert_eq!((calls, complete), (3, false));
        }
        let (answers, complete) = submit_all(vec![part("two", true)?], |_| Err("lost".into()));
        assert_eq!(answers[0]["state"], "stored");
        assert!(complete);
        Ok(())
    }

    #[test]
    fn draft_files_are_new_and_private() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (result, grant) = (temp.path().join("result"), temp.path().join("grant"));
        std::fs::write(&grant, "kept")?;
        let (text, draft) = (b"text".to_vec(), b"draft".to_vec());
        assert!(write_new(&[(&result, &text), (&grant, &draft)]).is_err());
        assert!(!result.exists());
        assert_eq!(std::fs::read(&grant)?, b"kept");
        std::fs::remove_file(&grant)?;
        write_new(&[(&result, &text), (&grant, &draft)])?;
        for (path, content) in [(&result, &text), (&grant, &draft)] {
            assert_eq!(std::fs::read(path)?, *content);
            assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        }
        Ok(())
    }

    #[test]
    fn compare_commands_need_their_exact_arguments() -> TestResult {
        use crate::cli::Cli;

        let accepted = |rest: &[&str]| {
            let base = ["harw", "uia", "team", "--device", "phone", "compare"];
            Cli::try_parse_from(base.iter().chain(rest)).is_ok()
        };
        let critique = [
            "critique",
            "--contribution",
            "ab",
            "--recipient",
            "three",
            "--max-tokens",
            "4000",
            "--wall-secs",
            "60",
            "--expires-at",
            "2030-01-01T00:00:00Z",
            "--result",
            "result.json",
            "--grant",
            "grant.json",
        ];
        for command in [
            &["show", "--contribution", "ab"][..],
            &["show", "--contribution", "ab", "--instance", "one"],
            &["--instance", "one", "show", "--contribution", "ab"],
            &["assign", "--spec", "task.json"],
            &["assign", "--spec", "task.json", "--confirm", "code"],
            &critique,
        ] {
            assert!(accepted(command), "{command:?}");
        }
        for command in [
            &["show"][..],
            &["assign", "--confirm", "code"],
            &critique[..13],
            &["critique", "--contribution", "ab"],
        ] {
            assert!(!accepted(command), "{command:?}");
        }
        Ok(())
    }
}

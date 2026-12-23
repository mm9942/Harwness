//! Local Owner admission for a read-only cycle tied to a confirmed Personal UIA turn.

use std::{
    io::Read,
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use harw_authority::{WorkspaceBinding, WorkspaceRegistration, WorkspaceRegistry};
use harw_fsutil::{OpenMode, open_nofollow};
use harw_memory::routing::federation::{RecordSelector, WorkRecordRef};
use harw_plan::PlanNodeKind;
use harw_plan_bridge::{
    ReadOnlyCycleSpec,
    cycle_job::IntentCycleJobInput,
    trigger_cycle::{
        PersonalTriggerCycles, TriggerCycleApprovalRef, TriggerCycleAuthority, TriggerCycleError,
        TriggerCycleRequest, TriggerCycleResult, TriggerCycleReview,
        TriggerJobObservationAuthority,
    },
};
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantDecisionRecord, AssistantInstanceRef,
    AssistantJobStatusRequest, AssistantOwnerWorkReference, AssistantResultDecision,
    AssistantResultDecisionChange, AssistantResultReference, AssistantResultTarget, CoordinatorRef,
    MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES,
};
use harw_session_host::{
    HostError, PersonalUiaReceiptRequest,
    membership::VerifiedUserMembership,
    read_persistent_uia_completed_receipt,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord, PolicyScope},
};
use harw_session_store::{
    ApprovalRecord, ApprovalStore, JobStore, SessionStoreError, TranscriptStore,
    TriggerAdmissionStore, TriggerFence, TriggerKey, TriggerSchedule, trigger::TriggerJobStatus,
};
use harw_types::{
    ApprovalActor, ContentDigest, DeviceId, IngressSurface, ItemId, PermissionTier, Principal,
    PrincipalKind, ReviewDecision, SystemClock, TenantId, ToolCallId, WorkId,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::Target,
    personal_uia_memory::{MAX_WORK_RECORD_BYTES, WorkAuthority, review_work_records, with_term},
    personal_uia_policy::project_id,
    personal_uia_provision::{INVALID_CONFIRMATION, open_private},
    personal_uia_result::{Decidable, Decided, Decisions, decidable, decide},
    runtime_jobs::{JobEntry, job_sandbox},
};

pub(crate) mod device;
pub(crate) mod execution;
pub(crate) mod launch;
mod pending;

const MAX_SPEC_BYTES: u64 = 128 * 1024;
const DEVICE_APPROVAL_PREFIX: &str = "cycle-device-";
const WORK_PAUSED: &str = "Neue Arbeit ist für diese Personal UIA pausiert.";
const INVALID_DECISION: &str =
    "Eine Rückfrage braucht eine Notiz. Eine Notiz ist lesbarer Text mit höchstens 1024 Bytes.";
const NO_RESULT: &str = "Für diese Arbeit gibt es kein verifiziertes Ergebnis.";

#[derive(Args, Debug)]
pub struct UiaCycleArgs {
    /// Originating personal chat device currently enrolled with the local issuer.
    #[arg(long)]
    device: String,
    /// Exact Personal UIA instance, required when the profile has multiple instances.
    #[arg(long)]
    instance: Option<String>,
    #[command(subcommand)]
    command: CycleCommand,
}

#[derive(Args, Debug)]
struct CycleReviewArgs {
    /// Explicitly exported reference to the originating completed Personal UIA turn.
    #[arg(long)]
    source: PathBuf,
    /// Closed JSON document containing the exact work the local Owner reviews.
    #[arg(long)]
    spec: PathBuf,
    /// Confirmation returned by a preview of this command and these exact inputs.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Subcommand, Debug)]
enum CycleCommand {
    /// Review or authorize and admit one detached read-only Intent Cycle.
    Submit(CycleReviewArgs),
    /// Approve one read-only cycle for later explicit admission by the originating
    /// Owner device with DelegateTasks. Preparation creates no trigger, job or ticket.
    PrepareForDevice(CycleReviewArgs),
    /// Recover the status of an existing occurrence without admitting work.
    Recover {
        #[arg(long)]
        trigger: String,
        #[arg(long)]
        work: String,
    },
    /// Inspect a committed handoff interrupted before the JobStore write.
    RecoverPending(pending::RecoverPendingArgs),
    /// Start the exact pristine Ready job, superseding an unused ticket if necessary.
    /// An existing claim or attempt prevents relaunch.
    Launch {
        #[arg(long)]
        trigger: String,
        #[arg(long)]
        work: String,
    },
    /// Export the exact status selector for a client with ObserveActivity.
    Export {
        #[arg(long)]
        trigger: String,
        #[arg(long)]
        work: String,
    },
    /// Show one verified result, its content and the Owner's decisions on it.
    Result {
        /// Trigger of a personal cycle. Without it, the work is a contribution
        /// received from another assistant of the same Owner.
        #[arg(long)]
        trigger: Option<String>,
        #[arg(long)]
        work: String,
    },
    /// Preview or save a decision on one exact verified result. It starts,
    /// merges, publishes and grants nothing, and it sends no message.
    Decide {
        /// Trigger of a personal cycle. Without it, the work is a contribution
        /// received from another assistant of the same Owner.
        #[arg(long)]
        trigger: Option<String>,
        #[arg(long)]
        work: String,
        #[arg(long, value_enum)]
        decision: DecisionChoice,
        /// Required for a clarification, at most 1024 bytes.
        #[arg(long)]
        note: Option<String>,
        /// Confirmation returned by a preview of this command and these exact inputs.
        #[arg(long)]
        confirm: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DecisionChoice {
    Accepted,
    Rejected,
    ClarificationRequested,
}

impl From<DecisionChoice> for AssistantResultDecision {
    fn from(choice: DecisionChoice) -> Self {
        match choice {
            DecisionChoice::Accepted => Self::Accepted,
            DecisionChoice::Rejected => Self::Rejected,
            DecisionChoice::ClarificationRequested => Self::ClarificationRequested,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CycleSpec {
    trigger_id: WorkId,
    workspace: PathBuf,
    due_at: Timestamp,
    expires_at: Timestamp,
    token_budget: NonZeroU64,
    cycle: ReadOnlyCycleSpec,
    /// Records released for background work that the model of this cycle may
    /// read. Omitting them preserves the approval bytes of older documents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    memories: Vec<RecordSelector>,
}

/// What a review and a status show of the named records, never their text.
fn memory_rows(records: &[WorkRecordRef]) -> Vec<Value> {
    records
        .iter()
        .map(|record| {
            let row = json!({
                "space": record.space,
                "fact": record.fact,
                "revision": record.revision,
            });
            with_term(row, Some(record.expires_at))
        })
        .collect()
}

/// The records that a cycle was allowed to use. Without any there is no
/// field, and null means that its launch binding cannot be read.
fn note_memories(output: &mut Value, jobs: &JobStore, work: &WorkId) {
    match execution::retained_memories(jobs, work) {
        Ok(records) if records.is_empty() => {}
        Ok(records) => output["memories"] = json!(memory_rows(&records)),
        Err(_) => output["memories"] = Value::Null,
    }
}

pub(crate) fn run(global: &GlobalArgs, args: UiaCycleArgs) -> Result<(), String> {
    let output = run_json_with_launcher(global, args, launch::start)?;
    let text = serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, output)
}

#[cfg(test)]
pub(crate) fn run_json(global: &GlobalArgs, args: UiaCycleArgs) -> Result<Value, String> {
    run_json_with_launcher(global, args, |_, _, _, _, _, _| {
        Ok(launch::LaunchOutcome::NotRequested)
    })
}

fn run_json_with_launcher(
    global: &GlobalArgs,
    args: UiaCycleArgs,
    launch_job: impl Fn(
        &Path,
        &Target,
        &JobStore,
        &WorkId,
        &WorkId,
        bool,
    ) -> Result<launch::LaunchOutcome, HostError>,
) -> Result<Value, String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    if global
        .profile
        .as_deref()
        .is_some_and(|profile| profile != harw_home::active_profile_name(&home))
    {
        return Err("Personal-UIA-Arbeit verwendet das vom Gateway ausgewählte Profil.".into());
    }
    let device = DeviceId::try_from_str(&args.device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(&home, &device, args.instance.as_deref()))?;
    let profile =
        harw_home::profile_dir(&home, target.profile_name()).map_err(|error| error.to_string())?;
    let jobs = JobStore::new(&profile);
    require_local_writer(&target).map_err(|error| error.to_string())?;
    let records = RecordStore::new(&target.remote_dir().join("host"));
    let exporting = matches!(&args.command, CycleCommand::Export { .. });

    let prepare_for_device = matches!(&args.command, CycleCommand::PrepareForDevice(_));
    let output = match args.command {
        CycleCommand::Submit(input) | CycleCommand::PrepareForDevice(input) => {
            target
                .record()
                .require_active()
                .map_err(|error| error.to_string())?;
            let instance_dir = target.instance_dir();
            let approvals = ApprovalStore::new(&instance_dir);
            let triggers = TriggerAdmissionStore::new(&instance_dir);
            let cycles = PersonalTriggerCycles::new(&approvals, &triggers, &jobs);
            let source = read_source(&input.source)?;
            let spec = read_spec(&input.spec)?;
            let (mut output, launch) = target
                .with_current_catalog(|catalog, record| {
                    let epoch = records.durable_epoch()?;
                    records
                        .with_current_epoch(epoch.get(), || {
                            require_local_writer(&target)?;
                            validate_source(&source, record, epoch, &spec.cycle.objective)?;
                            let transcripts_root = instance_dir.join("transcripts");
                            let _private = open_private(&transcripts_root)?;
                            let receipt = read_persistent_uia_completed_receipt(
                                catalog,
                                record,
                                &TranscriptStore::new(&transcripts_root),
                                target.member(),
                                PersonalUiaReceiptRequest {
                                    client_request_id: &source.client_request_id,
                                    user_message: &source.user_message,
                                    assistant_message: &source.assistant_message,
                                    text_digest: source.text_digest,
                                },
                            )?;
                            let key = trigger_key(record, spec.trigger_id.clone())?;
                            let workspace = resolve_workspace(&home, &key.tenant, &spec.workspace)?;
                            let project_root = workspace.canonical_root();
                            let trust_digest =
                                harw_home::trust::project_digest(workspace.canonical_root())
                                    .map_err(|error| HostError::Denied(error.to_string()))?;
                            let directory = workspace.canonical_root().metadata()?;
                            let private = open_private(&instance_dir)?;
                            // A record is released for the assistant's own model
                            // only, so its work never uses another worker route.
                            let worker = if spec.memories.is_empty() {
                                crate::personal_uia_chat_settings::worker_route(&private, record)?
                            } else {
                                None
                            };
                            let execution = execution::Binding::prepare(
                                &home, &target, record, epoch, receipt.witness_digest(),
                                trust_digest.clone(), (directory.dev(), directory.ino()),
                                worker,
                            )?;
                            let execution = if spec.memories.is_empty() {
                                execution
                            } else {
                                let authority = WorkAuthority {
                                    home: &home,
                                    target: &target,
                                    directory: &private,
                                    catalog: record,
                                    send: (
                                        execution.original_grant(),
                                        execution.original_grant_expiry(),
                                    ),
                                };
                                let records = review_work_records(
                                    &authority,
                                    &spec.memories,
                                    MAX_WORK_RECORD_BYTES,
                                )?;
                                execution.with_memories(records)?
                            };
                            let (execution, device_approval) = if prepare_for_device {
                                let grant = target.current_delegate_grant()?;
                                if grant.revision != execution.original_grant()
                                    || grant.expires_at != execution.original_grant_expiry()
                                {
                                    return Err(HostError::Revoked);
                                }
                                let approval =
                                    device_approval_id(&source, target.member(), grant.revision)?;
                                (execution.for_device(&approval)?, Some(approval))
                            } else {
                                (execution, None)
                            };
                            let binding_source = execution.source()?;
                            let origin = local_owner();
                            let fence = TriggerFence {
                                owner_epoch: epoch.get(),
                                grant_revision: execution.original_grant().get(),
                                trigger_revision: 1,
                            };
                            let request = if let Some(approval) = device_approval {
                                approval
                            } else {
                                let approval_id = digest(&(
                                    "harw.personal-uia.cycle-approval/v1",
                                    &key,
                                    binding_source,
                                    &spec,
                                    fence,
                                    origin.id(),
                                    &workspace.reference(),
                                ))?;
                                ItemId::try_from_str(format!("cycle-{approval_id}"))
                                    .map_err(|_| unavailable())?
                            };
                            let review = TriggerCycleReview::prepare(
                                TriggerCycleRequest {
                                    key,
                                    fence,
                                    source: binding_source,
                                    source_revision: record.config_revision,
                                    due_at: spec.due_at,
                                    expires_at: spec.expires_at,
                                    approval: TriggerCycleApprovalRef {
                                        session: record.canonical_session.clone(),
                                        call: ToolCallId::try_from_str(request.as_str())
                                            .map_err(|_| unavailable())?,
                                        request,
                                    },
                                    spec: spec.cycle,
                                    token_budget: spec.token_budget,
                                },
                                &workspace,
                                &origin,
                            )
                            .map_err(as_host_error)?;
                            let work = review.schedule().occurrence_id().ok_or_else(unavailable)?;
                            let selector = selector(
                                record,
                                epoch,
                                review.schedule().key.trigger.clone(),
                                work.clone(),
                            )?;
                            let (token, confirmed_at) =
                                review_confirmation(&triggers, &review, input.confirm.as_deref())?;
                            let Some(now) = confirmed_at else {
                                let mut preview = json!({
                                    "state": "preview",
                                    "review": review.approval_payload(),
                                    "model_route": execution.review_route(),
                                    "destination_commitment": execution.review_destination(),
                                    "work_id": work,
                                    "confirmation": token,
                                });
                                if !execution.memories().is_empty() {
                                    preview["memories"] = json!({
                                        "records": memory_rows(execution.memories()),
                                        "readers": record.canonical_session,
                                        "processor": execution.review_route(),
                                    });
                                }
                                if prepare_for_device {
                                    preview["action"] = json!("prepare_for_device");
                                    preview["device"] = json!(target.member().device);
                                    preview["approval_digest"] = json!(review.schedule().approval);
                                }
                                // A preview stays readable. An unknown state is null and
                                // refuses the later admission just like a pause.
                                let paused = catalog.work_intake(record).ok().map(|now| now.paused);
                                if paused != Some(false) {
                                    preview["new_work_paused"] = json!(paused);
                                }
                                if require_policy(catalog, record, Some(project_root)).is_err() {
                                    let readable = catalog.policy(record).is_ok();
                                    preview["policy_blocks"] = json!(readable.then_some(true));
                                }
                                return Ok((preview, None));
                            };
                            revalidate_workspace(
                                &home,
                                &workspace,
                                &trust_digest,
                                (directory.dev(), directory.ino()),
                            )?;
                            let expiry = execution.original_grant_expiry();
                            let revision = execution.original_grant();
                            let admit = || catalog.with_exact_records(&[record], || {
                                if prepare_for_device || record.profile_policy.is_some() {
                                    execution.current_config(&home, &target)?;
                                }
                                if Timestamp::now() >= expiry {
                                    return Err(HostError::Revoked);
                                }
                                let is_new = match jobs.get(&work) {
                                    Ok(_) => false,
                                    Err(SessionStoreError::JobNotFound { .. }) => true,
                                    Err(error) => return Err(error.into()),
                                };
                                // Repeating the confirmation of an admitted job still
                                // returns its status while new work is paused.
                                if is_new {
                                    require_new_work(catalog, record, project_root)?;
                                    execution.require_memories(&home, &target)?;
                                }
                                if prepare_for_device {
                                    if !is_new || triggers.get(&review.schedule().key)
                                        .map_err(as_host_error)?.is_some()
                                    {
                                        return Err(HostError::Revoked);
                                    }
                                    prepare_device_approval(
                                        &approvals, &review, execution, &jobs, &work, now,
                                    )?;
                                    return Ok((json!({
                                        "state": "prepared_for_device",
                                        "work_id": work,
                                        "approval_digest": review.schedule().approval,
                                        "launch": launch::LaunchOutcome::NotRequested,
                                    }), None));
                                }
                                // A local preview may predate a device reservation of this
                                // WorkId. Reject a conflicting binding before issuing a
                                // second approval. The binding itself admits no work.
                                execution.persist(&jobs, review.schedule(), &work)?;
                                approve_once(&approvals, &review, now)?;
                                let authority = OwnerAdmission {
                                    workspace: &workspace,
                                    principal: &origin,
                                    now: Timestamp::now(),
                                    review: &review,
                                };
                                let admitted =
                                    cycles.submit(&authority, &review).map_err(as_host_error)?;
                                if admitted.work_id() != &selector.work_id || !admitted.admitted() {
                                    return Err(unavailable());
                                }
                                let launch = is_new.then(|| (selector.trigger_id.clone(), work.clone()));
                                Ok((json!({"state": "admitted", "activity": selector, "launch": launch::LaunchOutcome::NotRequested}), launch))
                            });
                            if prepare_for_device {
                                target.with_current_delegate_grant(epoch, revision, expiry, admit)
                            } else {
                                target.with_current_work_grant(epoch, revision, expiry, admit)
                            }
                        })
                        .ok_or_else(unavailable)?
                })
                .map_err(|error| error.to_string())?;
            if let Some((trigger, work)) = launch {
                let requested = launch_job(&home, &target, &jobs, &trigger, &work, false)
                    .unwrap_or(launch::LaunchOutcome::Uncertain);
                output["launch"] = json!(requested);
            }
            output
        }
        CycleCommand::Launch { trigger, work } => {
            let trigger = WorkId::try_from_str(trigger).map_err(|_| "Ungültige Trigger-ID.")?;
            let work = WorkId::try_from_str(work).map_err(|_| "Ungültige Work-ID.")?;
            // An explicit start is new work. A running worker is not affected.
            target
                .with_current_catalog(|catalog, record| {
                    catalog.with_exact_records(&[record], || {
                        // `launch_job` checks the exact project of the job.
                        require_intake(catalog, record)?;
                        require_policy(catalog, record, None)
                    })
                })
                .map_err(|error| error.to_string())?;
            let state = launch_job(&home, &target, &jobs, &trigger, &work, true)
                .map_err(|error| error.to_string())?;
            json!({"trigger_id": trigger, "work_id": work, "launch": state})
        }
        CycleCommand::RecoverPending(args) => pending::run(&home, &target, &records, &jobs, args)
            .map_err(|error| error.to_string())?,
        CycleCommand::Recover { trigger, work } | CycleCommand::Export { trigger, work } => {
            let trigger = WorkId::try_from_str(trigger).map_err(|_| "Ungültige Trigger-ID.")?;
            let work = WorkId::try_from_str(work).map_err(|_| "Ungültige Work-ID.")?;
            observe_cycle(&home, &target, &records, &jobs, trigger, work, exporting)
                .map_err(|error| error.to_string())?
        }
        CycleCommand::Result { trigger, work } => {
            let selected = result_target(trigger, work)?;
            show_result(&target, &records, &jobs, &selected).map_err(|error| error.to_string())?
        }
        CycleCommand::Decide {
            trigger,
            work,
            decision,
            note,
            confirm,
        } => {
            let selected = result_target(trigger, work)?;
            let decision = (decision.into(), note);
            decide_result(
                &target,
                &records,
                &jobs,
                selected,
                decision,
                confirm.as_deref(),
            )
            .map_err(|error| error.to_string())?
        }
    };
    Ok(output)
}

fn review_confirmation(
    triggers: &TriggerAdmissionStore,
    review: &TriggerCycleReview,
    confirmation: Option<&str>,
) -> Result<(ContentDigest, Option<Timestamp>), HostError> {
    if triggers
        .get(&review.schedule().key)
        .map_err(as_host_error)?
        .as_ref()
        .is_some_and(|existing| existing != review.schedule())
    {
        return Err(HostError::Busy(INVALID_CONFIRMATION.into()));
    }
    let token = digest(&(
        "harw.personal-uia.cycle-confirm/v1",
        review.approval_payload(),
    ))?;
    let Some(confirmed) = confirmation else {
        return Ok((token, None));
    };
    if confirmed != token.to_string() {
        return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
    }
    let now = Timestamp::now();
    if now < review.request().due_at || now >= review.request().expires_at {
        return Err(HostError::Denied(
            "Personal-UIA-Freigabe ist noch nicht oder nicht mehr gültig.".into(),
        ));
    }
    Ok((token, Some(now)))
}

fn observe_cycle(
    home: &Path,
    target: &Target,
    records: &RecordStore,
    jobs: &JobStore,
    trigger: WorkId,
    work: WorkId,
    exporting: bool,
) -> Result<Value, HostError> {
    let instance_dir = target.instance_dir();
    let approvals = ApprovalStore::new(&instance_dir);
    let triggers = TriggerAdmissionStore::new(&instance_dir);
    let cycles = PersonalTriggerCycles::new(&approvals, &triggers, jobs);
    target.with_current_catalog(|catalog, record| {
        let epoch = records.durable_epoch()?;
        records
            .with_stable_epoch(epoch.get(), || {
                catalog.with_exact_records(&[record], || {
                    require_local_writer(target)?;
                    let selector = selector(record, epoch, trigger, work)?;
                    let key = trigger_key(record, selector.trigger_id.clone())?;
                    let owned = recover_owner_status(
                        home,
                        &cycles,
                        &triggers,
                        jobs,
                        &key,
                        &selector.work_id,
                    )?;
                    if exporting {
                        serde_json::to_value(selector).map_err(as_host_error)
                    } else {
                        let result = crate::personal_uia_result::verified(jobs, &owned)?;
                        let mut output =
                            json!({"activity": selector, "status": owned, "result": result});
                        if result.is_some() {
                            let selected = AssistantResultTarget::Cycle {
                                trigger: selector.trigger_id.clone(),
                                work: selector.work_id.clone(),
                            };
                            let (_, decision, _) = current_result(target, jobs, record, &selected)?;
                            output["decision"] = json!(decision);
                        }
                        note_memories(&mut output, jobs, &selector.work_id);
                        // Null means that the launch record cannot be read.
                        match launch::start_withdrawn(jobs, &selector.work_id) {
                            Ok(true) => {
                                output["launch"] = json!(launch::LaunchOutcome::SourceWithdrawn);
                            }
                            Ok(false) => {}
                            Err(_) => output["launch"] = Value::Null,
                        }
                        Ok(output)
                    }
                })
            })
            .ok_or_else(unavailable)?
    })
}

/// Without a trigger, the work is a contribution of another assistant.
fn result_target(trigger: Option<String>, work: String) -> Result<AssistantResultTarget, String> {
    let work = WorkId::try_from_str(work).map_err(|_| "Ungültige Work-ID.")?;
    Ok(match trigger {
        Some(trigger) => AssistantResultTarget::Cycle {
            trigger: WorkId::try_from_str(trigger).map_err(|_| "Ungültige Trigger-ID.")?,
            work,
        },
        None => AssistantResultTarget::Contribution { work },
    })
}

/// The exact result with the decision on it and every other one.
fn current_result(
    target: &Target,
    jobs: &JobStore,
    record: &PersonalUiaRecord,
    selected: &AssistantResultTarget,
) -> Result<
    (
        Decidable,
        Option<AssistantDecisionRecord>,
        Vec<AssistantDecisionRecord>,
    ),
    HostError,
> {
    let found = decidable(
        target.remote_dir(),
        &target.instance_dir(),
        jobs,
        record,
        selected,
    )?
    .ok_or_else(|| HostError::Denied(NO_RESULT.into()))?;
    let (current, history) = Decisions::read(jobs, record, selected)?.view(&found.reference)?;
    Ok((found, current, history))
}

/// The guards of `observe_cycle`. A decision admits no work, so a pause of
/// new work does not prevent it.
fn with_result_owner<T>(
    target: &Target,
    records: &RecordStore,
    operation: impl FnOnce(&PersonalUiaRecord) -> Result<T, HostError>,
) -> Result<T, HostError> {
    target.with_current_catalog(|catalog, record| {
        let epoch = records.durable_epoch()?;
        records
            .with_stable_epoch(epoch.get(), || {
                catalog.with_exact_records(&[record], || {
                    require_local_writer(target)?;
                    operation(record)
                })
            })
            .ok_or_else(unavailable)?
    })
}

fn show_result(
    target: &Target,
    records: &RecordStore,
    jobs: &JobStore,
    selected: &AssistantResultTarget,
) -> Result<Value, HostError> {
    with_result_owner(target, records, |record| {
        let (found, current, history) = current_result(target, jobs, record, selected)?;
        let mut output = json!({
            "target": found.target,
            "result": found.reference,
            "content": found.content,
            "requires_owner_acceptance": current.is_none(),
            "decision": current,
            "history": history,
        });
        if let AssistantResultTarget::Cycle { work, .. } = selected {
            note_memories(&mut output, jobs, work);
        }
        Ok(output)
    })
}

fn decision_confirmation(
    record: &PersonalUiaRecord,
    change: &AssistantResultDecisionChange,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.result-decision-confirm/v1",
        &record.instance,
        change,
    ))
}

fn decide_result(
    target: &Target,
    records: &RecordStore,
    jobs: &JobStore,
    selected: AssistantResultTarget,
    (decision, note): (AssistantResultDecision, Option<String>),
    confirmation: Option<&str>,
) -> Result<Value, HostError> {
    let change = |result: AssistantResultReference, expected| AssistantResultDecisionChange {
        target: selected.clone(),
        result,
        expected,
        decision,
        note: note.clone(),
    };
    // The limits of the note hold before any result is read.
    let sample = AssistantResultReference {
        digest: ContentDigest::of(&[]),
        revision: NonZeroU64::MIN,
    };
    change(sample, 0)
        .validate()
        .map_err(|_| HostError::Denied(INVALID_DECISION.into()))?;
    with_result_owner(target, records, |record| {
        let decisions = Decisions::read(jobs, record, &selected)?;
        let confirmed = |change: &AssistantResultDecisionChange, given: &str| {
            decision_confirmation(record, change).map(|token| given == token.to_string())
        };
        // A repeated confirmation returns the receipt that it created, even
        // if the result has changed since.
        let repeated = match (confirmation, decisions.latest()) {
            (Some(given), Some(latest)) => {
                let repeated = change(latest.result.clone(), latest.revision.get() - 1);
                confirmed(&repeated, given)?.then_some(repeated)
            }
            _ => None,
        };
        let change = match repeated {
            Some(repeated) => repeated,
            None => {
                let (found, ..) = current_result(target, jobs, record, &selected)?;
                let change = change(found.reference, decisions.revision());
                let Some(given) = confirmation else {
                    return Ok(json!({
                        "state": "preview",
                        "target": found.target,
                        "result": change.result,
                        "content": found.content,
                        "confirmation": decision_confirmation(record, &change)?,
                        "change": change,
                    }));
                };
                if !confirmed(&change, given)? {
                    return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
                }
                change
            }
        };
        let decided = decide(
            target.remote_dir(),
            &target.instance_dir(),
            jobs,
            record,
            &change,
            &|| true,
        )?;
        let Decided::Applied {
            record: decided,
            current_revision,
            replay,
        } = decided
        else {
            return Err(HostError::Busy(INVALID_CONFIRMATION.into()));
        };
        let mut output = json!({
            "state": "applied",
            "record": decided,
            "current_revision": current_revision,
            "replay": replay,
        });
        if let (AssistantResultDecision::ClarificationRequested, Some(note)) =
            (decided.decision, &decided.note)
        {
            // Only a draft. The Owner sends it in the chat, or does not.
            output["message_draft"] =
                json!(format!("Rückfrage zu einem deiner Ergebnisse:\n{note}"));
        }
        Ok(output)
    })
}

#[cfg(test)]
mod integration_tests;

pub(crate) fn require_local_writer(target: &Target) -> Result<(), HostError> {
    match target.remote_dir().join("private-writer-v1").symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(HostError::Denied(
            "Personal-UIA-Arbeit benötigt ein eindeutig freigegebenes lokales Gateway-Zustandsverzeichnis.".into(),
        )),
    }
}

/// The caller holds the catalog lock over this exact record. An unreadable
/// state refuses new work.
fn require_new_work(
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    project_root: &Path,
) -> Result<(), HostError> {
    require_intake(catalog, record)?;
    require_policy(catalog, record, Some(project_root))
}

fn require_intake(
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
) -> Result<(), HostError> {
    if catalog.work_intake(record)?.paused {
        return Err(HostError::Denied(WORK_PAUSED.into()));
    }
    Ok(())
}

/// The assistant policy, also with its project and session lists if the
/// project is known. A cycle carries no topic, so the topic list has no say.
fn require_policy(
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    project_root: Option<&Path>,
) -> Result<(), HostError> {
    let Some(root) = project_root else {
        return catalog.require_background(record, AssistantBackgroundMode::ApprovedWork);
    };
    let project = project_id(root);
    catalog.require_work_in(
        record,
        PolicyScope {
            project: Some(&project),
            session: Some(&record.canonical_session),
        },
    )
}

pub(crate) fn resolve_workspace(
    home: &Path,
    tenant: &TenantId,
    root: &Path,
) -> Result<WorkspaceBinding, HostError> {
    if !root.is_absolute()
        || root.canonicalize()?.as_path() != root
        || harw_home::trust::project_trust_status(home, root).map_err(as_host_error)?
            != harw_home::trust::TrustStatus::Trusted
    {
        return Err(HostError::Denied(
            "Der exakte Projektpfad benötigt eine aktuelle lokale Harw-Vertrauensfreigabe.".into(),
        ));
    }
    // The reason can name the folder, so it is never passed on.
    crate::runtime_entry::refuse_isolated(home, root, "Hintergrundarbeit").map_err(|_| {
        HostError::Denied(
            "Hintergrundarbeit ist in einem Projekt mit eigenem oder nicht prüfbarem Gedächtnis nicht verfügbar.".into(),
        )
    })?;
    let sandbox = job_sandbox(
        JobEntry::PlanNode {
            kind: PlanNodeKind::Explore,
            may_write: false,
        },
        root,
    )
    .map_err(HostError::Denied)?;
    let workspace = sandbox.workspace().workspace().clone();
    let registry = WorkspaceRegistry::build(
        root,
        [WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: PathBuf::from("."),
        }],
    )
    .map_err(as_host_error)?;
    let binding = registry
        .resolve(tenant, &workspace)
        .map_err(as_host_error)?;
    if binding.canonical_root() != sandbox.workspace().canonical_root() {
        return Err(unavailable());
    }
    Ok(binding)
}

fn revalidate_workspace(
    home: &Path,
    workspace: &WorkspaceBinding,
    expected_digest: &str,
    expected_directory: (u64, u64),
) -> Result<(), HostError> {
    let current = resolve_workspace(home, workspace.tenant(), workspace.canonical_root())?;
    let root = current.canonical_root();
    let metadata = root.metadata()?;
    if &current != workspace
        || (metadata.dev(), metadata.ino()) != expected_directory
        || harw_home::trust::project_digest(root).map_err(as_host_error)? != expected_digest
    {
        return Err(HostError::Revoked);
    }
    Ok(())
}

fn read_spec(path: &Path) -> Result<CycleSpec, String> {
    let bytes = read_document(path, MAX_SPEC_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

pub(crate) fn read_source(path: &Path) -> Result<AssistantOwnerWorkReference, String> {
    let bytes = read_document(path, MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES as u64)?;
    AssistantOwnerWorkReference::decode_document(&bytes).map_err(|error| error.to_string())
}

fn read_document(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let file = open_nofollow(path, OpenMode::read_only()).map_err(|error| error.to_string())?;
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("Personal-UIA-Import benötigt eine reguläre Datei.".into());
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > max_bytes {
        return Err("Personal-UIA-Datei ist zu groß.".into());
    }
    Ok(bytes)
}

fn validate_source(
    source: &AssistantOwnerWorkReference,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    objective: &str,
) -> Result<(), HostError> {
    if source.instance != instance(record, epoch)
        || source.config_revision != record.config_revision
        || source.text_digest != ContentDigest::of(objective.as_bytes())
    {
        return Err(unavailable());
    }
    Ok(())
}

pub(crate) fn trigger_key(
    record: &PersonalUiaRecord,
    trigger: WorkId,
) -> Result<TriggerKey, HostError> {
    Ok(TriggerKey {
        tenant: record.instance.scope.tenant.clone(),
        instance: WorkId::try_from_str(record.instance.instance_id.as_str())
            .map_err(|_| unavailable())?,
        trigger,
    })
}

fn selector(
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    trigger_id: WorkId,
    work_id: WorkId,
) -> Result<AssistantJobStatusRequest, HostError> {
    let selector = AssistantJobStatusRequest {
        instance: instance(record, epoch),
        config_revision: record.config_revision,
        trigger_id,
        work_id,
    };
    selector.validate().map_err(|_| unavailable())?;
    Ok(selector)
}

fn instance(record: &PersonalUiaRecord, epoch: NonZeroU64) -> AssistantInstanceRef {
    AssistantInstanceRef {
        key: record.instance.clone(),
        coordinator: CoordinatorRef {
            node: record.coordinator_node.clone(),
            key_fingerprint: record.coordinator_key,
            epoch,
        },
    }
}

// One immutable device approval per completed send and exact enrollment.
// The review payload independently binds the full workload. A changed spec
// must collide here rather than selecting a second approval for this receipt.
fn device_approval_id(
    source: &AssistantOwnerWorkReference,
    member: &VerifiedUserMembership,
    grant_revision: NonZeroU64,
) -> Result<ItemId, HostError> {
    source.validate().map_err(|_| unavailable())?;
    if source.instance.key.scope.user_id != member.user_id
        || source.instance.key.scope.tenant != member.tenant
        || member.issued_revision == 0
    {
        return Err(HostError::Revoked);
    }
    let id = digest(&(
        "harw.personal-uia.cycle-device-approval/v1",
        source,
        &member.user_id,
        &member.tenant,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        grant_revision,
        local_owner().id(),
    ))?;
    ItemId::try_from_str(format!("{DEVICE_APPROVAL_PREFIX}{id}")).map_err(|_| unavailable())
}

fn require_device_approval(
    approvals: &ApprovalStore,
    review: &TriggerCycleReview,
) -> Result<(), HostError> {
    let request = review.request();
    let reference = &request.approval;
    let resolution = approvals
        .resolution(&reference.session, &reference.request)?
        .ok_or(HostError::Revoked)?;
    let now = Timestamp::now();
    if !reference
        .request
        .as_str()
        .starts_with(DEVICE_APPROVAL_PREFIX)
        || reference.call.as_str() != reference.request.as_str()
        || resolution.call_id != reference.call
        || resolution.tenant.as_ref() != Some(&request.key.tenant)
        || review.operator() != local_owner().id()
        || !matches!(&resolution.actor, ApprovalActor::Operator { id } if id == review.operator())
        || resolution.decision != ReviewDecision::ApprovedOnce
        || resolution.resolved_at < request.due_at
        || resolution.resolved_at > now
        || now >= request.expires_at
        || approvals
            .payload(&reference.session, &reference.request)?
            .as_ref()
            != Some(review.approval_payload())
    {
        return Err(HostError::Revoked);
    }
    Ok(())
}

fn prepare_device_approval(
    approvals: &ApprovalStore,
    review: &TriggerCycleReview,
    execution: execution::Binding,
    jobs: &JobStore,
    work: &WorkId,
    now: Timestamp,
) -> Result<(), HostError> {
    let reference = &review.request().approval;
    if approvals
        .resolution(&reference.session, &reference.request)?
        .is_some()
    {
        require_device_approval(approvals, review)?;
    } else if approvals
        .payload(&reference.session, &reference.request)?
        .is_some_and(|existing| &existing != review.approval_payload())
    {
        return Err(HostError::Revoked);
    }
    // A WorkId does not commit to the source or workload. Reserve its exact
    // immutable binding before issuing a decision. A binding alone never
    // authorizes admission, even after an interrupted preparation.
    execution.persist(jobs, review.schedule(), work)?;
    approve_once(approvals, review, now)?;
    require_device_approval(approvals, review)
}

fn approve_once(
    approvals: &ApprovalStore,
    review: &TriggerCycleReview,
    now: Timestamp,
) -> Result<(), HostError> {
    let reference = &review.request().approval;
    let actor = ApprovalActor::Operator {
        id: review.operator().to_owned(),
    };
    if approvals
        .resolution(&reference.session, &reference.request)?
        .is_some()
    {
        // The bridge independently checks exact actor, decision and payload
        // before any durable effect. A resolved review is never overwritten.
        return Ok(());
    }
    let record = ApprovalRecord {
        request: reference.request.clone(),
        session: reference.session.clone(),
        call_id: reference.call.clone(),
        actor: actor.clone(),
        issued_at: now,
        tenant: Some(review.schedule().key.tenant.clone()),
    };
    match approvals.issue_with_payload(&record, review.approval_payload()) {
        Ok(()) | Err(SessionStoreError::ApprovalAlreadyExists { .. }) => {}
        Err(error) => return Err(error.into()),
    }
    let pending = approvals.pending(&reference.session, &reference.request)?;
    if pending.call_id != reference.call
        || pending.actor != actor
        || pending.tenant != record.tenant
        || approvals
            .payload(&reference.session, &reference.request)?
            .as_ref()
            != Some(review.approval_payload())
    {
        return Err(HostError::Revoked);
    }
    approvals.resolve(
        &reference.session,
        &reference.request,
        ReviewDecision::ApprovedOnce,
        None,
        &actor,
        &SystemClock,
    )?;
    Ok(())
}

struct OwnerAdmission<'a> {
    workspace: &'a WorkspaceBinding,
    principal: &'a Principal,
    now: Timestamp,
    review: &'a TriggerCycleReview,
}

impl TriggerCycleAuthority for OwnerAdmission<'_> {
    fn with_current<T>(
        &self,
        review: &TriggerCycleReview,
        operation: impl FnOnce(&WorkspaceBinding, &Principal, Timestamp) -> TriggerCycleResult<T>,
    ) -> TriggerCycleResult<T> {
        if review.approval_payload() != self.review.approval_payload()
            || review.schedule() != self.review.schedule()
        {
            return Err(TriggerCycleError::Authority);
        }
        operation(self.workspace, self.principal, self.now)
    }
}

struct OwnerObservation<'a> {
    schedule: &'a TriggerSchedule,
    workspace: &'a WorkspaceBinding,
    principal: &'a Principal,
}

impl TriggerJobObservationAuthority for OwnerObservation<'_> {
    fn with_current_job_observation<T>(
        &self,
        key: &TriggerKey,
        work_id: &WorkId,
        operation: impl FnOnce(&TriggerSchedule, &WorkspaceBinding, &Principal) -> TriggerCycleResult<T>,
    ) -> TriggerCycleResult<T> {
        if &self.schedule.key != key || self.schedule.occurrence_id().as_ref() != Some(work_id) {
            return Err(TriggerCycleError::Authority);
        }
        operation(self.schedule, self.workspace, self.principal)
    }
}

pub(crate) fn recover_owner_status(
    home: &Path,
    cycles: &PersonalTriggerCycles<'_>,
    triggers: &TriggerAdmissionStore,
    jobs: &JobStore,
    key: &TriggerKey,
    work_id: &WorkId,
) -> Result<TriggerJobStatus, HostError> {
    let schedule = triggers
        .get(key)
        .map_err(as_host_error)?
        .ok_or(HostError::NotFound)?;
    if schedule.occurrence_id().as_ref() != Some(work_id) {
        return Err(HostError::NotFound);
    }
    let job = jobs.get(work_id)?;
    let input = IntentCycleJobInput::from_job(&job)?;
    let origin = local_owner();
    if job.scope.tenant() != &key.tenant
        || !matches!(job.scope.submitter(), ApprovalActor::Operator { id } if id == origin.id())
    {
        return Err(HostError::NotFound);
    }
    let directory = input.workspace_root.as_deref().ok_or_else(unavailable)?;
    let workspace = resolve_workspace(home, &key.tenant, directory)?;
    let authority = OwnerObservation {
        schedule: &schedule,
        workspace: &workspace,
        principal: &origin,
    };
    cycles
        .status(&authority, key, work_id)
        .map_err(as_host_error)?
        .ok_or(HostError::NotFound)
}

fn local_owner() -> Principal {
    let uid = rustix::process::geteuid().as_raw();
    Principal::trusted_ingress(
        PrincipalKind::Human,
        format!("uid:{uid}"),
        IngressSurface::Cli,
        PermissionTier::Owner,
    )
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    Ok(ContentDigest::of(
        &serde_json::to_vec(value).map_err(as_host_error)?,
    ))
}

fn as_host_error(error: impl std::fmt::Display) -> HostError {
    HostError::Denied(error.to_string())
}

fn unavailable() -> HostError {
    HostError::Denied("Keine aktuelle, exakt zugeordnete Personal-UIA-Arbeitsfreigabe.".into())
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs};

    use clap::Parser as _;
    use harw_node_listener::{DeviceRecord, DeviceRegistry};
    use harw_protocol::uia::{AssistantCapability, AssistantCycleStartState};
    use harw_session_store::JobListQuery;
    use jiff::SignedDuration;

    use super::{
        integration_tests::{
            ORIGIN, OwnerFixture, cycle_spec, owner_fixture, write_completed_turn,
        },
        *,
    };
    use crate::cli::{Cli, Command, UiaAction};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn uia(home: &Path, action: &[&str]) -> Result<Value, String> {
        let home = home.to_str().ok_or("fixture home is not UTF-8")?;
        let arguments = ["harw", "--home", home, "uia"]
            .into_iter()
            .chain(action.iter().copied());
        let cli = Cli::try_parse_from(arguments).map_err(|error| error.to_string())?;
        match cli.command {
            Some(Command::Uia {
                action: UiaAction::CyclePersonal(args),
            }) => run_json(&cli.global, args),
            Some(Command::Uia {
                action: UiaAction::Lifecycle(args),
            }) => crate::personal_uia_lifecycle::run_json(&cli.global, args),
            _ => Err("wrong fixture command".into()),
        }
    }

    fn token(preview: &Value) -> TestResult<&str> {
        assert_eq!(preview["state"], "preview");
        preview["confirmation"]
            .as_str()
            .ok_or_else(|| "missing confirmation".into())
    }

    #[test]
    fn paused_new_work_refuses_admission_and_keeps_admitted_work_visible() -> TestResult {
        let root = tempfile::tempdir()?;
        let owner = owner_fixture(root.path())?;
        let (home, record) = (owner.home.as_path(), &owner.record);
        let name = record.instance.instance_id.as_str();
        let records = RecordStore::new(&owner.remote.join("host"));
        let epoch = NonZeroU64::new(records.next_epoch()?).ok_or("missing epoch")?;
        let device = DeviceId::try_from_str(ORIGIN)?;
        let target = owner
            .authhub
            .block_on(Target::open(home, &device, Some(name)))?;
        let now = Timestamp::now();
        let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
        target.apply_fixture_grant(
            expiry,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
                AssistantCapability::ObserveActivity,
            ],
        )?;
        let source = write_completed_turn(
            &target.instance_dir(),
            record,
            instance(record, epoch),
            target.member(),
        )?;
        let document = root.path().join("receipt.json");
        fs::write(&document, source.encode_document()?)?;
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("README.md"), "# Fixture\n\n## Usage\n")?;
        harw_home::trust::trust_project(home, &workspace)?;
        let spec = cycle_spec(&workspace, now, expiry)?;
        let trigger = spec["trigger_id"].as_str().ok_or("missing trigger")?;
        let spec_path = root.path().join("cycle.json");
        fs::write(&spec_path, serde_json::to_vec(&spec)?)?;

        let document = document.to_str().ok_or("source")?;
        let spec_file = spec_path.to_str().ok_or("spec")?;
        let cycle = |action: &[&str]| {
            let selected = ["cycle-personal", "--device", ORIGIN, "--instance", name];
            uia(home, &[&selected[..], action].concat())
        };
        let submit = ["submit", "--source", document, "--spec", spec_file];
        let lifecycle = |operation: &str, confirm: Option<&str>| {
            let mut action = vec![
                "lifecycle",
                operation,
                "--device",
                ORIGIN,
                "--instance",
                name,
            ];
            if let Some(token) = confirm {
                action.extend_from_slice(&["--confirm", token]);
            }
            uia(home, &action)
        };
        let change = |operation: &str| -> TestResult<Value> {
            let preview = lifecycle(operation, None)?;
            Ok(lifecycle(operation, Some(token(&preview)?))?)
        };

        let preview = cycle(&submit)?;
        assert!(preview.get("new_work_paused").is_none());
        assert!(preview.get("memories").is_none());
        let confirm = [&submit[..], &["--confirm", token(&preview)?]].concat();
        let work = preview["work_id"].as_str().ok_or("missing WorkId")?;
        let work_id = WorkId::try_from_str(work)?;

        let first_pause = lifecycle("pause-work", None)?;
        assert_eq!(first_pause["work_paused"], false);
        assert_eq!(first_pause["work_revision"], 0);
        assert_eq!(first_pause["next_work_revision"], 1);
        assert!(lifecycle("resume-work", None).is_err());
        let paused = lifecycle("pause-work", Some(token(&first_pause)?))?;
        assert_eq!(paused["state"], "applied");
        assert_eq!(paused["work_paused"], true);
        assert_eq!(paused["work_revision"], 1);
        assert_eq!(paused["revision"], json!(record.config_revision));
        assert_eq!(paused["lifecycle"]["state"], "active");

        // The refusal precedes every approval, binding, trigger and job write.
        let held = cycle(&submit)?;
        assert_eq!(held["new_work_paused"], true);
        assert_eq!(held["confirmation"], preview["confirmation"]);
        assert!(cycle(&confirm).unwrap_err().contains(WORK_PAUSED));
        let jobs = JobStore::new(&owner.profile);
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        let triggers = TriggerAdmissionStore::new(&target.instance_dir());
        let key = trigger_key(record, WorkId::try_from_str(trigger)?)?;
        assert!(triggers.get(&key)?.is_none());
        assert!(execution::Prepared::read(&jobs, &work_id).is_err());
        let request: TriggerCycleRequest =
            serde_json::from_value(preview["review"]["request"].clone())?;
        let approvals = ApprovalStore::new(&target.instance_dir());
        assert!(
            approvals
                .payload(&request.approval.session, &request.approval.request)?
                .is_none()
        );

        assert_eq!(change("resume-work")?["work_revision"], 2);
        assert!(
            lifecycle("pause-work", Some(token(&first_pause)?))
                .unwrap_err()
                .contains(INVALID_CONFIRMATION)
        );
        let admitted = cycle(&confirm)?;
        assert_eq!(admitted["state"], "admitted");

        // Admitted work remains observable, and its confirmation can be repeated.
        assert_eq!(change("pause-work")?["work_revision"], 3);
        assert_eq!(cycle(&confirm)?, admitted);
        let selected = ["--trigger", trigger, "--work", work];
        let recovered = cycle(&[&["recover"][..], &selected].concat())?;
        assert_eq!(recovered["status"]["state"], "ready");
        assert!(recovered.get("memories").is_none());
        let exported = cycle(&[&["export"][..], &selected].concat())?;
        assert_eq!(exported, admitted["activity"]);
        let launch = [&["launch"][..], &selected].concat();
        assert!(cycle(&launch).unwrap_err().contains(WORK_PAUSED));
        change("resume-work")?;
        assert_eq!(cycle(&launch)?["launch"], "not_requested");
        assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
        Ok(())
    }

    #[test]
    fn an_older_cycle_document_keeps_its_exact_bytes() -> TestResult {
        let now = Timestamp::now();
        let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
        let mut document = cycle_spec(Path::new("/workspace"), now, expiry)?;
        let older: CycleSpec = serde_json::from_value(document.clone())?;
        assert!(older.memories.is_empty());
        assert!(!serde_json::to_string(&older)?.contains("memories"));
        document["memories"] = json!([{"space": "garden", "fact": "water"}]);
        let named: CycleSpec = serde_json::from_value(document.clone())?;
        assert_eq!(named.memories.len(), 1);
        assert_ne!(digest(&older)?, digest(&named)?);
        document["memories"][0]["text"] = json!("no field for this");
        assert!(serde_json::from_value::<CycleSpec>(document).is_err());
        Ok(())
    }

    const CANARY: &str = "Tomatoes want water twice a week.";
    const LATER: &str = "Tomatoes want water every morning.";
    const WATER: [&str; 4] = ["--space", "garden", "--fact", "water"];
    const BINDINGS: &str = "personal-intent-cycles";
    const CHAT: &[AssistantCapability] = &[
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
        AssistantCapability::ObserveActivity,
    ];
    const DELEGATE: &[AssistantCapability] = &[
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
        AssistantCapability::ObserveActivity,
        AssistantCapability::DelegateTasks,
    ];

    /// Only the synthetic originating Owner opts in to remote approval.
    fn opt_in(remote: &Path, device: &DeviceId) -> TestResult {
        let mut devices = DeviceRegistry::new(remote).records()?;
        devices
            .iter_mut()
            .find(|row| &row.device == device)
            .ok_or("missing fixture Owner")?
            .approve_optin = true;
        let text = devices
            .iter()
            .map(DeviceRecord::render)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            remote.join(harw_node_listener::identity::REGISTRY_FILE),
            format!("{text}\n"),
        )?;
        Ok(())
    }

    fn work_id(preview: &Value) -> TestResult<WorkId> {
        let work = preview["work_id"].as_str().ok_or("missing WorkId")?;
        Ok(WorkId::try_from_str(work)?)
    }

    /// One saved record and a cycle document that names it. Nothing is
    /// released yet.
    struct Garden {
        owner: OwnerFixture,
        target: Target,
        document: PathBuf,
        spec: PathBuf,
        workspace: PathBuf,
        trigger: String,
        root: tempfile::TempDir,
    }

    impl Garden {
        fn open(capabilities: &'static [AssistantCapability]) -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            let owner = owner_fixture(root.path())?;
            let (home, record) = (owner.home.as_path(), &owner.record);
            let records = RecordStore::new(&owner.remote.join("host"));
            let epoch = NonZeroU64::new(records.next_epoch()?).ok_or("missing epoch")?;
            let device = DeviceId::try_from_str(ORIGIN)?;
            if capabilities.contains(&AssistantCapability::DelegateTasks) {
                opt_in(&owner.remote, &device)?;
            }
            let name = record.instance.instance_id.as_str();
            let target = owner
                .authhub
                .block_on(Target::open(home, &device, Some(name)))?;
            let now = Timestamp::now();
            let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
            target.apply_fixture_grant(expiry, capabilities)?;
            let source = write_completed_turn(
                &target.instance_dir(),
                record,
                instance(record, epoch),
                target.member(),
            )?;
            let document = root.path().join("receipt.json");
            fs::write(&document, source.encode_document()?)?;
            let workspace = root.path().join("workspace");
            fs::create_dir(&workspace)?;
            fs::write(workspace.join("README.md"), "# Fixture\n\n## Usage\n")?;
            harw_home::trust::trust_project(home, &workspace)?;
            let mut cycle = cycle_spec(&workspace, now, expiry)?;
            let trigger = cycle["trigger_id"].as_str().ok_or("missing trigger")?;
            let trigger = trigger.to_owned();
            cycle["memories"] = json!([{"space": "garden", "fact": "water"}]);
            let spec = root.path().join("cycle.json");
            fs::write(&spec, serde_json::to_vec(&cycle)?)?;

            let garden = Self {
                owner,
                target,
                document,
                spec,
                workspace,
                trigger,
                root,
            };
            garden.memory("create", &["create", "--space", "garden"], "")?;
            let select = [
                "select",
                "--read",
                "garden",
                "--write",
                "garden",
                "--expected-revision",
                "0",
            ];
            garden.memory("select", &select, "")?;
            let writing = ["grant", "--right", "write", "--space", "garden"];
            garden.memory("allow-write", &writing, "")?;
            garden.write("first", "0", CANARY)?;
            Ok(garden)
        }

        fn name(&self) -> &str {
            self.owner.record.instance.instance_id.as_str()
        }

        /// The real command of the owner, reviewed and then confirmed.
        fn memory(&self, id: &str, action: &[&str], body: &str) -> TestResult {
            let base = [
                "harw",
                "--home",
                self.owner.home.to_str().ok_or("fixture home")?,
                "uia",
                "memory",
                "--device",
                ORIGIN,
                "--instance",
                self.name(),
                "spaces",
                "--mutation-id",
                id,
            ];
            let run = |confirm: &[&str]| -> TestResult<Value> {
                let cli = Cli::try_parse_from([&base[..], action, confirm].concat())?;
                let Some(Command::Uia {
                    action: UiaAction::Memory(args),
                }) = cli.command
                else {
                    return Err("wrong memory command".into());
                };
                Ok(crate::personal_uia_memory::memory_command_fixture(
                    &cli.global,
                    args,
                    self.root.path(),
                    body.as_bytes(),
                )?)
            };
            let review = run(&[])?;
            let applied = run(&["--confirm", token(&review)?])?;
            assert_eq!(applied["state"], "applied");
            Ok(())
        }

        fn write(&self, id: &str, revision: &str, body: &str) -> TestResult {
            let action = ["write", "--expected-revision", revision];
            self.memory(id, &[&action[..], &WATER].concat(), body)
        }

        fn release(&self, id: &str) -> TestResult {
            let read = [&["grant", "--right", "read"][..], &WATER].concat();
            self.memory(&format!("read-{id}"), &read, "")?;
            let acknowledged = ["--allow-canonical-readership", "--allow-background"];
            let work = [&["grant", "--right", "work"][..], &WATER, &acknowledged].concat();
            self.memory(&format!("work-{id}"), &work, "")
        }

        fn revoke(&self) -> TestResult {
            let work = [&["revoke", "--right", "work"][..], &WATER].concat();
            self.memory("revoke-work", &work, "")
        }

        fn cycle(&self, action: &[&str]) -> Result<Value, String> {
            let selected = [
                "cycle-personal",
                "--device",
                ORIGIN,
                "--instance",
                self.name(),
            ];
            uia(&self.owner.home, &[&selected[..], action].concat())
        }

        /// Preview or confirm the cycle document with `submit` or
        /// `prepare-for-device`.
        fn review(&self, command: &str, confirm: Option<&str>) -> Result<Value, String> {
            let mut action = vec![
                command,
                "--source",
                self.document.to_str().ok_or("source")?,
                "--spec",
                self.spec.to_str().ok_or("spec")?,
            ];
            if let Some(token) = confirm {
                action.extend_from_slice(&["--confirm", token]);
            }
            self.cycle(&action)
        }

        fn recover(&self, work: &WorkId) -> Result<Value, String> {
            let selected = ["--trigger", self.trigger.as_str(), "--work", work.as_str()];
            self.cycle(&[&["recover"][..], &selected].concat())
        }

        fn jobs(&self) -> JobStore {
            JobStore::new(&self.owner.profile)
        }

        /// The retained preparation as it is on disk.
        fn stored(&self, work: &WorkId) -> TestResult<(harw_job_store::RecordStore<()>, Value)> {
            let store =
                harw_job_store::RecordStore::<()>::open_existing_ambient(self.jobs().root())?
                    .ok_or("missing preparation")?;
            let wire = store
                .read_sidecar(BINDINGS, work.as_str())?
                .ok_or("missing binding")?;
            Ok((store, serde_json::from_slice(&wire)?))
        }

        fn confirmed_state(
            &self,
            work: &WorkId,
            binding: &execution::Binding,
        ) -> Result<AssistantCycleStartState, HostError> {
            let jobs = self.jobs();
            self.target.with_current_work_directory(|_, _| {
                device::confirmed_state(&self.owner.home, &self.target, &jobs, work, binding)
            })
        }
    }

    #[test]
    fn a_review_names_released_records_without_their_text() -> TestResult {
        let garden = Garden::open(CHAT)?;
        let submit = |confirm: Option<&str>| garden.review("submit", confirm);

        // Naming a record gives no right to it.
        assert!(submit(None).is_err());
        garden.release("first")?;
        let preview = submit(None)?;
        let shown = &preview["memories"];
        assert_eq!(shown["records"].as_array().map(Vec::len), Some(1));
        assert_eq!(shown["records"][0]["space"], "garden");
        assert_eq!(shown["records"][0]["fact"], "water");
        assert_eq!(shown["records"][0]["revision"], 1);
        assert_eq!(
            shown["readers"],
            json!(garden.owner.record.canonical_session)
        );
        assert_eq!(shown["processor"], preview["model_route"]);
        assert!(!preview.to_string().contains(CANARY));

        // Another revision needs another review, even once it is released.
        let confirm = Some(token(&preview)?);
        garden.write("second", "1", LATER)?;
        assert!(submit(confirm).is_err());
        garden.release("second")?;
        assert!(submit(confirm).unwrap_err().contains(INVALID_CONFIRMATION));
        let jobs = garden.jobs();
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());

        let preview = submit(None)?;
        assert_eq!(preview["memories"]["records"][0]["revision"], 2);
        let confirm = Some(token(&preview)?);
        let admitted = submit(confirm)?;
        assert_eq!(admitted["state"], "admitted");
        assert_eq!(submit(confirm)?, admitted);
        let recovered = garden.recover(&work_id(&preview)?)?;
        assert_eq!(recovered["memories"], preview["memories"]["records"]);
        assert!(!recovered.to_string().contains(LATER));
        assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
        Ok(())
    }

    #[test]
    fn a_new_device_start_needs_its_records_until_the_admission() -> TestResult {
        let garden = Garden::open(DELEGATE)?;
        garden.release("first")?;
        let preview = garden.review("prepare-for-device", None)?;
        assert_eq!(preview["memories"]["records"][0]["revision"], 1);
        let prepared = garden.review("prepare-for-device", Some(token(&preview)?))?;
        assert_eq!(prepared["state"], "prepared_for_device");
        let work = work_id(&preview)?;
        let (_, stored) = garden.stored(&work)?;
        let binding: execution::Binding = serde_json::from_value(stored["binding"].clone())?;
        assert_eq!(binding.memories().len(), 1);
        assert!(matches!(
            garden.confirmed_state(&work, &binding),
            Ok(AssistantCycleStartState::Admitted)
        ));

        garden.revoke()?;
        let Err(error) = garden.confirmed_state(&work, &binding) else {
            return Err("a withdrawn record was accepted".into());
        };
        assert!(execution::source_withdrawn(&error));
        let jobs = garden.jobs();
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        Ok(())
    }

    #[test]
    fn a_pending_handoff_with_records_stays_visible_after_a_withdrawal() -> TestResult {
        let garden = Garden::open(DELEGATE)?;
        garden.release("first")?;
        let preview = garden.review("prepare-for-device", None)?;
        garden.review("prepare-for-device", Some(token(&preview)?))?;

        // Commit the outbox only, as if the gateway stopped before the job.
        let payload = &preview["review"];
        let request: TriggerCycleRequest = serde_json::from_value(payload["request"].clone())?;
        let approval = request.approval.request.clone();
        let workspace =
            resolve_workspace(&garden.owner.home, &request.key.tenant, &garden.workspace)?;
        let owner = local_owner();
        let review = TriggerCycleReview::prepare(request, &workspace, &owner)?;
        assert_eq!(review.approval_payload(), payload);
        let schedule = review.schedule();
        let work = work_id(&preview)?;
        let now = Timestamp::now();
        let input = IntentCycleJobInput {
            schema_version: harw_plan_bridge::cycle_job::INTENT_CYCLE_INPUT_SCHEMA_VERSION,
            cycle_id: work.to_string(),
            intent_id: format!("intent-{work}"),
            spec: review.request().spec.clone(),
            requested_by: owner.id().to_owned(),
            tenant: Some(schedule.key.tenant.clone()),
            workspace_root: Some(workspace.canonical_root().to_path_buf()),
            learning_root: None,
            personal_execution: Some(schedule.source),
        };
        let job = harw_plan_bridge::cycle_job::build_ready_cycle_job(
            &workspace,
            work.clone(),
            &input,
            Some(review.request().token_budget.get()),
            now,
            review.request().due_at,
        )?;
        let triggers = TriggerAdmissionStore::new(&garden.target.instance_dir());
        triggers.create_or_verify(schedule)?;
        assert!(!triggers.commit_due(schedule, &job, now)?.admitted());

        let document = garden.document.to_str().ok_or("source")?;
        let pending = || {
            garden.cycle(&[
                "recover-pending",
                "--trigger",
                garden.trigger.as_str(),
                "--work",
                work.as_str(),
                "--approval-id",
                approval.as_str(),
                "--source",
                document,
            ])
        };
        assert_eq!(pending()?["state"], "pending_admission");
        // It only observes, so a withdrawal does not hide the handoff.
        garden.revoke()?;
        assert_eq!(pending()?["state"], "pending_admission");

        // Without its records the preparation is not the approved one.
        let (store, mut stored) = garden.stored(&work)?;
        let binding = stored["binding"].as_object_mut().ok_or("no binding")?;
        assert!(binding.remove("memories").is_some());
        store.write_sidecar(BINDINGS, work.as_str(), &serde_json::to_vec(&stored)?)?;
        assert!(pending().is_err());
        let jobs = garden.jobs();
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        Ok(())
    }

    #[test]
    fn a_queued_job_reports_its_withdrawn_record_and_stays_unclaimed() -> TestResult {
        let garden = Garden::open(CHAT)?;
        garden.release("first")?;
        let preview = garden.review("submit", None)?;
        garden.review("submit", Some(token(&preview)?))?;
        let work = work_id(&preview)?;
        let trigger = WorkId::try_from_str(garden.trigger.as_str())?;
        let jobs = garden.jobs();
        let job = jobs.get(&work)?;
        let ticket = Cell::new(None);
        let start = |explicit: bool| {
            launch::start_with_spawner(
                &garden.owner.home,
                &garden.target,
                &jobs,
                &trigger,
                &work,
                explicit,
                |_, _, _, _, value| {
                    ticket.set(Some(value));
                    Ok(())
                },
            )
        };
        assert!(matches!(start(false), Ok(launch::LaunchOutcome::Requested)));
        let issued = ticket.take().ok_or("no ticket")?;
        assert!(garden.recover(&work)?.get("launch").is_none());

        garden.revoke()?;
        let home = garden.owner.home.canonicalize()?;
        let cwd = garden.workspace.canonicalize()?;
        let run = || launch::run_detached_in_scope(home.clone(), cwd.clone(), work.clone(), issued);
        let reported = || -> TestResult {
            assert_eq!(jobs.get(&work)?, job);
            let recovered = garden.recover(&work)?;
            assert_eq!(recovered["status"]["state"], "ready");
            assert_eq!(recovered["launch"], "source_withdrawn");
            Ok(())
        };
        assert!(run().is_err());
        reported()?;

        // Only an explicit start checks again, and it issues no ticket.
        assert!(matches!(
            start(false),
            Ok(launch::LaunchOutcome::AlreadyRecorded)
        ));
        assert!(matches!(
            start(true),
            Ok(launch::LaunchOutcome::SourceWithdrawn)
        ));
        assert!(ticket.take().is_none());
        assert!(run().is_err());
        reported()?;

        // A repeated confirmation from a device still finds the admitted job.
        let (_, stored) = garden.stored(&work)?;
        let binding: execution::Binding = serde_json::from_value(stored["binding"].clone())?;
        assert!(matches!(
            garden.confirmed_state(&work, &binding),
            Ok(AssistantCycleStartState::AlreadyAdmitted)
        ));
        Ok(())
    }

    #[test]
    fn a_decision_names_its_result_and_needs_a_note_for_a_clarification() -> TestResult {
        let selected = [
            "harw",
            "uia",
            "cycle-personal",
            "--device",
            "original-device",
        ];
        let parse = |action: &[&str]| Cli::try_parse_from(selected.iter().chain(action).copied());
        assert!(parse(&["result", "--work", "received"]).is_ok());
        assert!(parse(&["result", "--trigger", "daily", "--work", "run"]).is_ok());
        assert!(parse(&["result", "--trigger", "daily"]).is_err());
        let decide = ["decide", "--work", "run", "--decision"];
        for decision in ["accepted", "rejected", "clarification-requested"] {
            assert!(parse(&[&decide[..], &[decision]].concat()).is_ok());
        }
        assert!(parse(&[&decide[..], &["merged"]].concat()).is_err());
        assert!(parse(&decide[..3]).is_err());

        let root = tempfile::tempdir()?;
        let owner = owner_fixture(root.path())?;
        RecordStore::new(&owner.remote.join("host")).next_epoch()?;
        let name = owner.record.instance.instance_id.as_str();
        let run = |action: &[&str]| {
            let selected = ["cycle-personal", "--device", ORIGIN, "--instance", name];
            uia(&owner.home, &[&selected[..], action].concat())
        };
        let ask = [&decide[..], &["clarification-requested"]].concat();
        let long = "a".repeat(1025);
        for note in [None, Some(" "), Some(long.as_str())] {
            let action = [&ask[..], &note.map_or(vec![], |note| vec!["--note", note])].concat();
            assert!(run(&action).unwrap_err().contains(INVALID_DECISION));
        }
        // Without a verified result there is nothing to confirm.
        let accept = [&decide[..], &["accepted"]].concat();
        for action in [
            vec!["result", "--work", "run"],
            accept.clone(),
            [&accept[..], &["--confirm", "wrong"]].concat(),
            [&ask[..], &["--note", "Which line?"]].concat(),
        ] {
            assert!(run(&action).unwrap_err().contains(NO_RESULT));
        }
        assert!(!owner.profile.join("jobs").exists());
        Ok(())
    }

    #[test]
    fn pending_recovery_approval_id_is_independent_of_the_session_approval_mode() {
        let invocation = [
            "harw",
            "--approval",
            "ask",
            "uia",
            "cycle-personal",
            "--device",
            "original-device",
            "recover-pending",
            "--trigger",
            "trigger",
            "--work",
            "work",
            "--source",
            "receipt.json",
        ];
        let missing = crate::cli::Cli::try_parse_from(invocation).unwrap_err();
        assert_eq!(
            missing.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(missing.to_string().contains("--approval-id"));
        assert!(
            crate::cli::Cli::try_parse_from(
                invocation
                    .into_iter()
                    .chain(["--approval-id", "original-request"]),
            )
            .is_ok()
        );
    }

    #[test]
    fn owner_cycle_requires_an_explicit_source_for_admission() {
        let invocation = [
            "harw",
            "uia",
            "cycle-personal",
            "--device",
            "original-device",
            "submit",
            "--spec",
            "owner-review.json",
        ];
        let error = crate::cli::Cli::try_parse_from(invocation).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(error.to_string().contains("--source"));
        assert!(
            crate::cli::Cli::try_parse_from(
                invocation.into_iter().chain(["--source", "receipt.json"]),
            )
            .is_ok()
        );
        assert!(
            crate::cli::Cli::try_parse_from([
                "harw",
                "uia",
                "cycle-personal",
                "--device",
                "original-device",
                "recover",
                "--trigger",
                "known-trigger",
                "--work",
                "known-work",
            ])
            .is_ok()
        );
    }

    #[test]
    fn a_project_with_its_own_memory_gives_no_workspace() -> TestResult {
        use crate::runtime_entry::memory_fixture::World;

        let world = World::new()?;
        let open = world.folder("open")?;
        let closed = world.isolated("canary-closed")?;
        for folder in [&open, &closed] {
            fs::write(folder.join("README.md"), "# Fixture\n")?;
            harw_home::trust::trust_project(&world.home, folder)?;
            assert_eq!(
                harw_home::trust::project_trust_status(&world.home, folder)?,
                harw_home::trust::TrustStatus::Trusted
            );
        }
        let tenant = TenantId::try_from_str("fixture")?;
        for damaged in [false, true] {
            if damaged {
                world.damage_registry()?;
            }
            resolve_workspace(&world.home, &tenant, &open)?;
            let Err(HostError::Denied(text)) = resolve_workspace(&world.home, &tenant, &closed)
            else {
                return Err("the project was not refused".into());
            };
            assert!(text.contains("Gedächtnis") && !text.contains("canary"));
        }
        Ok(())
    }
}

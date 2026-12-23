//! Explicit local Owner inspection of a handoff interrupted before admission.

use std::{
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use clap::Args;
use harw_plan_bridge::trigger_cycle::{
    PersonalTriggerCycles, TriggerCycleRequest, TriggerCycleReview,
};
use harw_protocol::uia::AssistantOwnerWorkReference;
use harw_session_host::{
    HostError, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_session_store::{
    ApprovalStore, JobStore, TranscriptStore, TriggerAdmissionStore, TriggerKey,
};
use harw_types::{ItemId, WorkId};
use serde_json::{Value, json};

use super::{
    OwnerObservation, as_host_error, execution, local_owner, read_source, require_local_writer,
    resolve_workspace, trigger_key, validate_source,
};
use crate::personal_uia_grant::Target;

#[derive(Args, Debug)]
pub(super) struct RecoverPendingArgs {
    #[arg(long)]
    trigger: String,
    #[arg(long)]
    work: String,
    /// Original approval request ID from the local review preview.
    #[arg(long)]
    approval_id: String,
    /// Original completed Personal UIA turn reference, with its original epoch.
    #[arg(long)]
    source: PathBuf,
}

pub(super) fn run(
    home: &Path,
    target: &Target,
    records: &RecordStore,
    jobs: &JobStore,
    args: RecoverPendingArgs,
) -> Result<Value, HostError> {
    let trigger = WorkId::try_from_str(args.trigger).map_err(|_| HostError::NotFound)?;
    let work = WorkId::try_from_str(args.work).map_err(|_| HostError::NotFound)?;
    let approval = ItemId::try_from_str(args.approval_id).map_err(|_| HostError::NotFound)?;
    let source = read_source(&args.source).map_err(|_| HostError::NotFound)?;
    target
        .with_current_catalog(|catalog, record| {
            let current_epoch = records.durable_epoch()?;
            let grant = target.current_send_grant()?;
            // Observation uses today's authorization. The recovery result retains
            // the original epoch and payload and never authorizes a worker.
            target.with_current_work_grant(current_epoch, grant.revision, grant.expires_at, || {
                records
                    .with_stable_epoch(current_epoch.get(), || {
                        catalog.with_exact_records(&[record], || {
                            require_local_writer(target)?;
                            let key = trigger_key(record, trigger.clone())?;
                            let selected = PendingWork {
                                key: &key,
                                work: &work,
                                approval: &approval,
                                source: &source,
                            };
                            inspect(home, target, catalog, record, current_epoch, jobs, selected)
                        })
                    })
                    .ok_or(HostError::NotFound)?
            })
        })
        .map_err(|_| HostError::NotFound)
}

struct PendingWork<'a> {
    key: &'a TriggerKey,
    work: &'a WorkId,
    approval: &'a ItemId,
    source: &'a AssistantOwnerWorkReference,
}

fn inspect(
    home: &Path,
    target: &Target,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    current_epoch: NonZeroU64,
    jobs: &JobStore,
    selected: PendingWork<'_>,
) -> Result<Value, HostError> {
    let directory = target.instance_dir();
    let approvals = ApprovalStore::new(&directory);
    let triggers = TriggerAdmissionStore::new(&directory);
    let schedule = triggers
        .get(selected.key)
        .map_err(as_host_error)?
        .ok_or(HostError::NotFound)?;
    let original_epoch = selected.source.instance.coordinator.epoch;
    if schedule.occurrence_id().as_ref() != Some(selected.work)
        || original_epoch > current_epoch
        || schedule.fence.owner_epoch != original_epoch.get()
    {
        return Err(HostError::NotFound);
    }
    let payload = approvals
        .payload(&record.canonical_session, selected.approval)?
        .ok_or(HostError::NotFound)?;
    let request: TriggerCycleRequest =
        serde_json::from_value(payload.get("request").ok_or(HostError::NotFound)?.clone())
            .map_err(as_host_error)?;
    if &request.key != selected.key
        || request.approval.session != record.canonical_session
        || &request.approval.request != selected.approval
    {
        return Err(HostError::NotFound);
    }
    validate_source(
        selected.source,
        record,
        original_epoch,
        &request.spec.objective,
    )?;
    let path = payload
        .get("canonical_root")
        .and_then(Value::as_str)
        .ok_or(HostError::NotFound)?;
    let workspace = resolve_workspace(home, &selected.key.tenant, Path::new(path))?;
    let owner = local_owner();
    let review = TriggerCycleReview::prepare(request, &workspace, &owner).map_err(as_host_error)?;
    if review.schedule() != &schedule || review.approval_payload() != &payload {
        return Err(HostError::NotFound);
    }
    let prepared = execution::Prepared::read(jobs, selected.work)?;
    if !prepared.is_for_trigger(&selected.key.trigger) || prepared.source() != schedule.source {
        return Err(HostError::NotFound);
    }
    let receipt = read_persistent_uia_completed_receipt(
        catalog,
        record,
        &TranscriptStore::new(&directory.join("transcripts")),
        target.member(),
        PersonalUiaReceiptRequest {
            client_request_id: &selected.source.client_request_id,
            user_message: &selected.source.user_message,
            assistant_message: &selected.source.assistant_message,
            text_digest: selected.source.text_digest,
        },
    )?;
    let trust_digest =
        harw_home::trust::project_digest(workspace.canonical_root()).map_err(as_host_error)?;
    let metadata = workspace.canonical_root().metadata()?;
    let original = execution::Binding::prepare(
        home,
        target,
        record,
        original_epoch,
        receipt.witness_digest(),
        trust_digest,
        (metadata.dev(), metadata.ino()),
        // The frozen route of the approved job, never the current setting.
        Some(prepared.route().clone()),
    )?
    // Only an observation, so it also works after a withdrawal of a record.
    .with_memories(prepared.memories().to_vec())?;
    let original = if selected
        .approval
        .as_str()
        .starts_with(super::DEVICE_APPROVAL_PREFIX)
    {
        let approval =
            super::device_approval_id(selected.source, target.member(), original.original_grant())?;
        if &approval != selected.approval {
            return Err(HostError::NotFound);
        }
        original.for_device(&approval)?
    } else {
        original
    };
    if original.source()? != schedule.source {
        return Err(HostError::NotFound);
    }
    let authority = OwnerObservation {
        schedule: &schedule,
        workspace: &workspace,
        principal: &owner,
    };
    let pending = PersonalTriggerCycles::new(&approvals, &triggers, jobs)
        .pending_admission(&authority, selected.work, &review)
        .map_err(as_host_error)?
        .ok_or(HostError::NotFound)?;
    Ok(
        json!({"state": "pending_admission", "trigger_id": selected.key.trigger, "pending": pending}),
    )
}

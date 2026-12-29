//! The fenced JobStore completion is the sole commit. The private, single
//! writer outbox is held under dreams/.run.lock and contains no lease secret.
//! Only the projection is retried. Recovery never reissues model requests
//! or completes an abandoned job from an untrusted file.
use super::*;
use harw_knowledge::store::write_atomic;
use harw_types::ContentDigest;

#[derive(serde::Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    data: DreamReportData,
    owner: ContentDigest,
    tokens: u64,
}

fn path(store: &KnowledgeStore) -> PathBuf {
    store.root().join("dreams").join(".publication.json")
}

fn load(store: &KnowledgeStore) -> Result<Option<Pending>, String> {
    match std::fs::read(path(store)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn clear(store: &KnowledgeStore) -> Result<(), String> {
    // Retire using the same synced rename as staging, including directory sync.
    write_atomic(&path(store), "null").map_err(|e| e.to_string())
}

fn owner(store: &KnowledgeStore, jobs: &JobStore, row: &StoredJob) -> Result<ContentDigest, String> {
    ContentDigest::of_domain_stream("harw.dream.owner.v1", |w| {
        serde_json::to_writer(w, &(
            store.root(), store.write_origin(), jobs.root(), &row.scope, &row.job.id,
            row.submitted_at, &row.input, &row.job.budget,
        ))
    }).map_err(|e| e.to_string())
}

fn digest(data: &DreamReportData) -> Result<ContentDigest, String> {
    ContentDigest::of_domain_stream("harw.dream.report.v1", |writer| {
        serde_json::to_writer(writer, data)
    }).map_err(|e| e.to_string())
}

impl Pending {
    pub(super) fn outcome(&self, row: &StoredJob) -> Result<JobOutcome, String> {
        Ok(JobOutcome::Succeeded {
            result: serde_json::json!({
                "report_id": markdown_report(&self.data).artifact_id().as_str(),
                "report_digest": digest(&self.data)?,
                "owner": self.owner,
                "epoch": 1,
                "admission_revision": 0,
                "completion_revision": 1,
                "suggestions": self.data.suggestions.len(),
                "structured": true,
                "tokens_estimate": self.tokens,
                "trigger": row.input["trigger"],
            }),
        })
    }

    fn check_identity(&self, store: &KnowledgeStore, jobs: &JobStore, row: &StoredJob) -> Result<(), String> {
        if self.data.original() != self.data
            || row.job.id.as_str() != self.data.work_id
            || row.job.kind != JobKind::Dream
            || row.submitted_at != self.data.created_at
            || row.scope != JobScope::new(
                TenantId::from_str(DREAM_JOB_TENANT),
                WorkspaceId::from_str(DREAM_JOB_WORKSPACE),
                ApprovalActor::Operator { id: DREAM_JOB_HOLDER.to_owned() },
            )
            || row.input["kind"] != "dream"
            || row.input["work_id"] != self.data.work_id
            || !matches!(row.input["trigger"].as_str(), Some("manual" | "schedule" | "idle"))
            || serde_json::from_value::<ContentDigest>(row.input["input_digest"].clone()).is_err()
            || self.owner != owner(store, jobs, row)?
        {
            return Err("Traumbericht gehört nicht zu diesem Auftrag".into());
        }
        Ok(())
    }

    fn check_commit(&self, store: &KnowledgeStore, jobs: &JobStore, row: &StoredJob) -> Result<(), String> {
        self.check_identity(store, jobs, row)?;
        let expected = self.outcome(row)?;
        if row.job.state != JobState::Completed || row.revision != 1 || row.lease_epoch != 1
            || row.cancellation.is_some() || row.lease.is_some()
            || !row.completion.as_ref().is_some_and(|c| c.outcome == expected
                && c.completed_at == row.job.updated_at)
        {
            return Err("Traumbericht ohne passenden endgültigen Ledger-Beleg".into());
        }
        Ok(())
    }
}

pub(super) fn stage(
    store: &KnowledgeStore, ledger: &LedgerJob<'_>, outcome: &DreamRunOutcome,
) -> Result<Pending, String> {
    let pending = Pending {
        data: outcome.data.clone(),
        owner: owner(store, ledger.jobs, &ledger.admitted)?,
        tokens: outcome.tokens_estimate,
    };
    pending.check_identity(store, ledger.jobs, &ledger.admitted)?;
    if digest(&pending.data)? != outcome.report_digest || !outcome.structured {
        return Err("Unvollständiger Traumnachweis".into());
    }
    let encoded = serde_json::to_string(&pending).map_err(|e| e.to_string())?;
    ledger.with_current(|| -> Result<(), String> {
        write_atomic(&path(store), &encoded).map_err(|e| e.to_string())?;
        if load(store)?.as_ref() != Some(&pending) {
            return Err("Traum-Outbox konnte nicht bestätigt werden".into());
        }
        Ok(())
    })??;
    Ok(pending)
}

pub(super) fn publish(
    store: &KnowledgeStore, jobs: &JobStore, pending: &Pending,
) -> Result<(), String> {
    let row = jobs.get(&WorkId::from_str(&pending.data.work_id)).map_err(|e| e.to_string())?;
    pending.check_commit(store, jobs, &row)?;
    store.project_committed_dream(&markdown_report(&pending.data), &pending.data)
        .map_err(|e| e.to_string())?;
    let stored = harw_knowledge::dream::read_report_data(
        store, &pending.data.report_date(), &pending.data.work_id,
    ).map_err(|e| e.to_string())?;
    if stored.as_ref().map(DreamReportData::original).as_ref() != Some(&pending.data) {
        return Err("Traumbericht stimmt nicht mit dem Ledger überein".into());
    }
    Ok(())
}

pub(super) fn recover(request: &DreamRunRequest<'_>) -> Result<(), String> {
    let store = request.knowledge;
    let Some(pending) = load(store)? else { return Ok(()) };
    let jobs = request.jobs.ok_or("Traum-Outbox benötigt ihr ursprüngliches Ledger")?;
    let id = &pending.data.work_id;
    let row = jobs.get(&WorkId::from_str(id)).map_err(|e| e.to_string())?;
    pending.check_identity(store, jobs, &row)?;
    let trigger = row.input["trigger"].as_str().ok_or("Traumauslöser fehlt")?;
    let state = harw_knowledge::dream::read_scheduler_state(store).map_err(|e| e.to_string())?;
    let current = match state.running {
        Some(marker) => marker.work_id == *id && marker.started_at == pending.data.created_at
            && marker.trigger == trigger,
        None => state.last_work_id.as_ref() == Some(id)
            && state.last_run_at == Some(pending.data.created_at)
            && state.last_trigger.as_deref() == Some(trigger),
    };
    if !current {
        return Err("Traum-Outbox gehört zu einem anderen Lauf".into());
    }
    let committed = match row.job.state {
        JobState::Completed => {
            publish(store, jobs, &pending)?;
            true
        }
        // There is only one in-process Dream attempt, protected by .run.lock.
        // An interrupted Running job is left for the lease reconciler.
        JobState::Running | JobState::Failed | JobState::Cancelled => false,
        _ => return Err("Unbekannter Traumabschluss".into()),
    };
    update_scheduler_state(store, |state| {
        state.running = None;
        state.last_work_id = Some(id.clone());
        state.last_trigger = Some(trigger.to_owned());
        state.last_run_at = Some(pending.data.created_at);
        if committed {
            state.last_status = Some(DreamRunStatus::Succeeded);
            state.last_report_id = Some(markdown_report(&pending.data).artifact_id().as_str().to_owned());
            state.last_error = None;
        } else {
            state.last_status = Some(DreamRunStatus::Failed);
            state.last_report_id = None;
            state.last_error = Some("Abbruch vor bestätigtem Ledger-Abschluss".into());
        }
    }).map_err(|e| e.to_string())?;
    clear(store)
}

/// Called immediately before review effects. Never discover an owner by
/// following a path from the report or outbox.
pub(crate) fn verify_review(
    store: &KnowledgeStore, jobs: &JobStore, data: &DreamReportData,
) -> Result<(), String> {
    let row = jobs.get(&WorkId::from_str(&data.work_id)).map_err(|e| e.to_string())?;
    let Some(JobOutcome::Succeeded { result }) = row.completion.as_ref().map(|c| &c.outcome) else {
        return Err("Kein bestätigter Traumabschluss".into());
    };
    let pending = Pending {
        data: data.original(),
        owner: owner(store, jobs, &row)?,
        tokens: result["tokens_estimate"].as_u64().ok_or("Traumnachweis fehlt")?,
    };
    pending.check_commit(store, jobs, &row)?;
    store.check_dream_markdown(&markdown_report(&pending.data)).map_err(|e| e.to_string())
}

pub(crate) fn verify_launch(
    store: &KnowledgeStore, jobs: &JobStore, outcome: &DreamRunOutcome,
) -> Result<(), String> {
    let data = &outcome.data;
    if !outcome.in_ledger || !outcome.structured
        || outcome.work_id != data.work_id
        || outcome.report_id != markdown_report(data).artifact_id().as_str()
        || outcome.report_path != store.dream_path(&data.report_date(), &data.work_id)
        || outcome.report_digest != digest(data)?
        || data.original() != *data
    {
        return Err("Traum-Starter lieferte keinen gebundenen Bericht".into());
    }
    let row = jobs.get(&WorkId::from_str(&data.work_id)).map_err(|e| e.to_string())?;
    let expected = Pending {
        data: data.clone(),
        owner: owner(store, jobs, &row)?,
        tokens: outcome.tokens_estimate,
    };
    expected.check_commit(store, jobs, &row)?;
    let stored = harw_knowledge::dream::read_report_data(store, &data.report_date(), &data.work_id)
        .map_err(|e| e.to_string())?;
    if stored.as_ref().map(DreamReportData::original).as_ref() != Some(data) {
        return Err("Traum-Seitendatei nicht bestätigt".into());
    }
    store.check_dream_markdown(&markdown_report(data)).map_err(|e| e.to_string())
}

//! Reconcile a checkpointed private review before consulting a separately
//! installed protected checkout owner. A pause answer
//! is never an instruction to apply the files. A manifest is a locator and
//! evidence about a previous attempt, not a restored lease or a grant.

use super::*;
use harw_authority::{Permission, PermissionRequest, SandboxSpec};

/// Stable across an ordinary lease rollover, unlike owner_binding. The job
/// input pins the approved plan/goal revisions, not a mutable progress row.
/// The live launcher and lease must be verified separately on every use.
pub(super) fn scope_binding(
    store: &JobStore, token: &LeaseToken, narrowed: &SandboxSpec, root: &File,
    launch: ContentDigest, definition: ContentDigest,
) -> Result<ContentDigest, String> {
    let row = store.get(&token.work_id).map_err(|e| e.to_string())?;
    if row.job.id != token.work_id || row.lease_epoch != token.epoch
        || row.completion.is_some() || row.cancellation.is_some()
        || !row.lease.as_ref().is_some_and(|lease|
            lease.matches_token(token) && !lease.is_expired(Timestamp::now()))
        || !narrowed.permissions().contains(Permission::WriteWorkspace)
        || !narrowed.permissions().contains(Permission::ReadWorkspace)
        || narrowed.write_scope().is_workspace()
    {
        return Err("unavailable candidate scope".into());
    }
    same_dir(root, &pinned_dir(narrowed.workspace().canonical_root())?)?;
    let metadata = root.metadata().map_err(io_error)?;
    let bytes = serde_json::to_vec(&(
        "harw.review.scope/v1", row.job.id, row.scope, row.input, launch, definition,
        narrowed.workspace(), narrowed.write_scope(), metadata.dev(), metadata.ino(),
    )).map_err(|error| error.to_string())?;
    Ok(ContentDigest::of(&bytes))
}

fn locator(worker: &WorkerState) -> Option<&str> {
    let result = worker.last_result.as_ref()?;
    match &result.outcome {
        WorkerOutcome::Blocked { reason } if reason.starts_with(PREFIX) => Some(reason),
        // A previous implementation could downgrade a pause to Partial on
        // ordinary resume. Never treat a remaining review as completion.
        WorkerOutcome::Partial if result.summary.starts_with(PREFIX) => Some(&result.summary),
        _ => None,
    }
}

pub(in super::super) fn pending(state: &WorkDriverState) -> bool {
    state.workers.iter().any(|worker| locator(worker).is_some())
}

#[cfg(target_os = "linux")]
fn read_manifest(store: &File, receipt: ContentDigest) -> Result<(Manifest, Vec<u8>), String> {
    let name = format!("{receipt}.json");
    let file = source_file(store, Path::new(&name))?;
    harw_fsutil::ensure_private_regular(&file).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST as u64 + 1).read_to_end(&mut bytes).map_err(io_error)?;
    if bytes.len() > MAX_MANIFEST || ContentDigest::of(&bytes) != receipt {
        return Err("staged receipt mismatch".into());
    }
    verify_private(store, &name, &bytes)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| "invalid manifest")?;
    if manifest.schema_version != 4 || manifest.publication != BLOCKED
        || manifest.owner.is_none() || manifest.invocation.is_empty()
        || !(1..=MAX_REPLACEMENTS).contains(&manifest.replacements)
        || serde_json::to_vec(&manifest).map_err(|_| "invalid manifest")? != bytes
    {
        return Err("unrecognized review binding".into());
    }
    Ok((manifest, bytes))
}

#[cfg(target_os = "linux")]
struct Resume {
    store: Arc<JobStore>,
    token: LeaseToken,
    parent: SandboxSpec,
    role: String,
    definition: ContentDigest,
    launch: ContentDigest,
}

#[cfg(target_os = "linux")]
impl Resume {
    fn inspect(&self, worker: &WorkerState, reason: &str) -> Result<checkout::Edition, String> {
        // Only a parsed, canonical digest is ever interpolated into a path.
        let receipt: ContentDigest = reason.strip_prefix(PREFIX)
            .and_then(|value| value.split_once(".json."))
            .and_then(|(id, _)| id.parse().ok()).ok_or("invalid review receipt")?;
        let paths = &worker.scope.owned_paths;
        let targets = target_map(paths)?;
        let narrowed = restrict_collection_worker_paths(&self.parent, paths)?;
        let view = narrowed.restrict(&PermissionRequest::from_permissions([Permission::ReadWorkspace]));
        let source_root = view.workspace().canonical_root().to_path_buf();
        let artifact_root = self.store.root().join("coding-candidates");
        if artifact_root.starts_with(&source_root) || source_root.starts_with(&artifact_root) {
            return Err("review roots overlap".into());
        }
        let root = pinned_dir(&source_root)?;
        let store = pinned_dir(&artifact_root)?;
        harw_fsutil::ensure_owned_directory(&store).map_err(io_error)?;
        let (manifest, bytes) = read_manifest(&store, receipt)?;
        if manifest.parent_work_id != self.token.work_id.as_str()
            || manifest.parent_epoch == 0 || manifest.parent_epoch >= self.token.epoch
            || manifest.worker_id != worker.worker_id || manifest.role != self.role
            || manifest.worker_definition != Some(self.definition) || manifest.launch != Some(self.launch)
            || manifest.targets != targets || manifest.candidates.len() > targets.len()
            || manifest.review_scope != Some(scope_binding(
                &self.store, &self.token, &narrowed, &root, self.launch, self.definition,
            )?)
        {
            return Err("review does not match the live job, worker or grant".into());
        }
        let state = CandidateState {
            root, source_root, store: None, manifest, artifact_root, latest: Some(receipt),
        };
        let attempted = checkout::attempted(&store, receipt)?;
        if !attempted {
            state.verify_sources(&view)?;
        }
        let changed: Vec<_> = state.manifest.candidates.iter()
            .filter(|(_, file)| file.digest != file.preimage).collect();
        if changed.is_empty() || changed.len() > state.manifest.replacements {
            return Err("invalid review changes".into());
        }
        let name = format!("review-{receipt}");
        let edition = harw_fsutil::open_dir_at(store.as_fd(), Path::new(&name)).map_err(io_error)?;
        let effect = verify_edition(&edition, &bytes, &changed)?;
        let detail = edition_message(receipt, changed.len(), effect);
        if reason != pause_message(receipt, &detail)
            || !harw_fsutil::same_file_at(store.as_fd(), Path::new(&name), &edition).map_err(io_error)?
        {
            return Err("checkpoint and private review differ".into());
        }
        same_dir(&store, &pinned_dir(&state.artifact_root)?)?;
        if !attempted {
            state.verify_sources(&view)?;
        }
        Ok(checkout::Edition { receipt, effect, state, view, store })
    }
}

#[cfg(target_os = "linux")]
pub(in super::super) async fn recover(
    spawner: &JobTurnSpawner<'_>, checkpoint: &WorkDriverState,
) -> Result<String, String> {
    if !spawner.admits_candidate_writer(&spawner.personal_worker.name)
        || checkpoint.work_id != spawner.parent_token.work_id
        || spawner.parent_token.work_id != spawner.parent_work_id
        || !spawner.ledger.sink.as_ref().is_some_and(|sink|
            Arc::ptr_eq(&sink.store, &spawner.job_store) && sink.token == spawner.parent_token)
    {
        return Err("missing original worker".into());
    }
    let parent = spawner.collection_ceiling.clone().ok_or("missing ceiling")?;
    if parent.workspace().canonical_root() != spawner.runtime_root.cwd {
        return Err("review workspace changed".into());
    }
    let store = Arc::clone(&spawner.job_store);
    let token = spawner.parent_token.clone();
    let role = spawner.personal_worker.name.clone();
    let definition = spawner.personal_worker.definition;
    let current = Arc::clone(&spawner.review_current);
    let control = Arc::clone(&spawner.control);
    let deadline = spawner.deadline;
    let checkpoint = checkpoint.clone();
    let checkout = spawner.checkout.clone();
    let checkout_review = spawner.checkout_review.clone();
    let (caller, live) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        let guard = store.hold_live_lease(&token).map_err(|e| e.to_string())?;
        let launch = current()?;
        let resume = Resume { store: Arc::clone(&store), token, parent, role, definition, launch };
        let check = || -> Result<(), String> {
            if caller.is_closed() || current()? != launch || *control.cancellation().borrow()
                || tokio::time::Instant::now() >= deadline
            {
                return Err("review stopped or superseded".into());
            }
            guard.still_live().map_err(|e| e.to_string())
        };
        check()?;
        // Already holding the job lock. Do not reacquire it via read_claimed.
        let bytes = store.read_work_driver_state(&checkpoint.work_id)
            .map_err(|e| e.to_string())?.ok_or("missing checkpoint")?;
        let saved: WorkDriverState = serde_json::from_slice(&bytes).map_err(|_| "bad checkpoint")?;
        if saved != checkpoint { return Err("review checkpoint changed".to_owned()); }
        // This authorizes only the read-only resume. A note, even one
        // spelling out a command, is not a patch-specific decision.
        let row = store.get(&checkpoint.work_id).map_err(|e| e.to_string())?;
        let release = store.get_approval(&checkpoint.work_id)
            .map_err(|e| e.to_string())?.ok_or("missing pause release")?;
        if release.work_id != checkpoint.work_id || &release.approved_by != row.scope.submitter()
            || !matches!(release.approved_by, ApprovalActor::Operator { .. })
            || release.unblocked_lease_epoch != resume.token.epoch.checked_sub(1)
            || release.approved_at < saved.updated_at || release.revision >= row.revision
            || row.lease.as_ref().is_none_or(|lease| lease.acquired_at < release.approved_at)
        {
            return Err("pause release belongs to another review".to_owned());
        }
        let mut receipts = BTreeSet::new();
        let mut selected = None;
        for worker in &checkpoint.workers {
            if let Some(reason) = locator(worker) {
                check()?;
                let edition = resume.inspect(worker, reason)?;
                if !receipts.insert(edition.receipt) {
                    return Err("repeated review receipt".to_owned());
                }
                match edition.previous(&resume.token)? {
                    checkout::Previous::Fresh => {}
                    checkout::Previous::Committed(result) => {
                        check()?;
                        return Ok(format!("Confirmed existing checkout receipt {result}. No replay. Independent verification required."));
                    }
                    checkout::Previous::Interrupted { preimage_verified } => {
                        check()?;
                        let observation = if preimage_verified {
                            "Original file identity and contents rechecked."
                        } else {
                            "Original file identity or contents unverified."
                        };
                        return Ok(format!(
                            "Unconfirmed checkout attempt for review {}. {observation} Manual reconciliation required. No replay.",
                            edition.receipt,
                        ));
                    }
                }
                // Never partially publish a wave, or infer approval of a
                // neighbouring target from a single approved replacement.
                if checkpoint.workers.len() == 1 {
                    selected = Some(edition);
                }
            }
        }
        check()?;
        if let (Some(review), Some(edition)) = (&checkout_review, selected.as_ref()) {
            if checkout.is_some() {
                return Err("ambiguous checkout owner".into());
            }
            let patch = checkout::Patch::for_review(&row, edition)?;
            check()?;
            let result = crate::job_worker::checkout_owner::offer(review, &patch, &store)?;
            check()?;
            return Ok(result);
        }
        if let (Some(mount), Some(edition)) = (&checkout, selected) {
            let committed = edition.publish(mount, &store, &resume.token, &control, &check)?;
            check()?;
            return Ok(format!("Checkout replacement verified. Receipt {committed}. Independent verification required before completion."));
        }
        let first = receipts.first().ok_or("missing receipt")?;
        Ok(format!(
            "Rechecked {} private review(s), including coding-candidates/{first}.json. Publication {BLOCKED}. No checkout changes applied.",
            receipts.len(),
        ))
    }).await.map_err(|error| error.to_string())?;
    drop(live);
    result
}

#[cfg(not(target_os = "linux"))]
pub(in super::super) async fn recover(
    _: &JobTurnSpawner<'_>, _: &WorkDriverState,
) -> Result<String, String> {
    Err("isolated review recovery unavailable".into())
}

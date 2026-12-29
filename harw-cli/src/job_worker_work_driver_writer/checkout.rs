//! Linux, one reviewed replacement. No installer is inferred from a job,
//! operator note, file mode, advisory lock or ordinary filesystem tools.
//! The private journal reserves a receipt before any checkout staging.
//! A stranded intent requires manual reconciliation, never another write.

use super::*;
use harw_authority::{Permission, SandboxSpec};
use harw_protocol::{ApprovalKind, ApprovalRequest};
use harw_session_store::{ApprovalStore, approval::HostedJobReview};
use harw_types::{ApprovalId, ItemId, Principal, ReviewDecision, RiskLevel, SystemClock, ToolCallId};
use tokio::sync::watch;

pub(crate) type Mount = (Arc<Registration>, watch::Receiver<bool>);

/// Only a trusted checkout supervisor may register this capability. It must
/// exclude external writers, mount/name changes and revocation for the entire
/// callback, including readback. A process-local mutex does not suffice.
pub(crate) trait CheckoutOwner: Send + Sync {
    fn under_exclusive_custody(
        &self, work: &WorkId, receipt: ContentDigest, patch: &Patch<'_>,
        apply: Box<dyn for<'a> FnOnce(Custody<'a>) + '_>,
    );
}

/// Borrowed from the owning hosted turn while its authority and filesystem
/// guards are held. Neither the broker view nor a plan can issue these.
pub(crate) struct Custody<'a> {
    pub(crate) root: &'a File,
    pub(crate) grant_revision: u64,
    pub(crate) policy: ContentDigest,
    pub(crate) context: &'a ToolExecutionContext,
    pub(crate) call: &'a ToolCallId,
    pub(crate) request: &'a ItemId,
    pub(crate) actor: &'a Principal,
    pub(crate) reviewer: &'a Principal,
    pub(crate) approvals: &'a ApprovalStore,
    pub(crate) ticket: &'a crate::job_worker::checkout_owner::PatchTicket,
    pub(crate) live: &'a dyn Fn() -> bool,
}

impl Custody<'_> {
    fn review<'a>(
        &'a self, row: &'a harw_job_runtime::StoredJob, payload: &'a serde_json::Value,
    ) -> HostedJobReview<'a> {
        HostedJobReview {
            session: self.context.session_id(), request: self.request, call: self.call,
            payload, scope: &row.scope, reviewer: row.scope.submitter(),
            actor: self.actor, reviewer_principal: self.reviewer,
        }
    }
}

/// The hosted request can be issued without minting custody or gaining write
/// authority. Only the authenticated service can provide the principals.
pub(crate) struct ReviewContext<'a> {
    pub(crate) grant_revision: u64,
    pub(crate) policy: ContentDigest,
    pub(crate) context: &'a ToolExecutionContext,
    pub(crate) call: &'a ToolCallId,
    pub(crate) request: &'a ItemId,
    pub(crate) actor: &'a Principal,
    pub(crate) reviewer: &'a Principal,
}

impl<'a> From<&Custody<'a>> for ReviewContext<'a> {
    fn from(owner: &Custody<'a>) -> Self {
        Self {
            grant_revision: owner.grant_revision, policy: owner.policy,
            context: owner.context, call: owner.call, request: owner.request,
            actor: owner.actor, reviewer: owner.reviewer,
        }
    }
}

struct VerifiedDecision {
    digest: ContentDigest,
    payload: serde_json::Value,
}

pub(crate) struct Registration {
    pub(crate) store: Arc<JobStore>,
    pub(crate) work: WorkId,
    pub(crate) receipt: ContentDigest,
    pub(crate) owner: Arc<dyn CheckoutOwner>,
}

pub(super) struct Edition {
    pub(super) receipt: ContentDigest,
    pub(super) effect: ContentDigest,
    pub(super) state: CandidateState,
    pub(super) view: SandboxSpec,
    pub(super) store: File,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    receipt: ContentDigest,
    effect: ContentDigest,
    work: WorkId,
    epoch: u64,
    attempt: ContentDigest,
    decision: ContentDigest,
    policy: ContentDigest,
    grant_revision: u64,
}

fn names(receipt: ContentDigest) -> (String, String) {
    (format!("checkout-{receipt}.intent"), format!("checkout-{receipt}.committed"))
}

fn present(store: &File, name: &str) -> Result<bool, String> {
    Ok(harw_fsutil::entry_type_at(store.as_fd(), Path::new(name)).map_err(io_error)?.is_some())
}

fn single(state: &CandidateState) -> Result<&Candidate, String> {
    let manifest = &state.manifest;
    let candidate = manifest.candidates.get("target-0000").ok_or("missing target")?;
    let path = Path::new(&candidate.path);
    if manifest.targets.len() != 1 || manifest.candidates.len() != 1
        || manifest.targets.get("target-0000") != Some(&candidate.path)
        || candidate.digest == candidate.preimage
        || candidate.digest != ContentDigest::of(candidate.content.as_bytes())
        || candidate.content.len() > MAX_FILE_BYTES
        || candidate.source_uid != rustix::process::geteuid().as_raw()
        || candidate.source_mode & 0o7133 != 0 || candidate.source_mode & 0o600 != 0o600
        || path.components().any(|part| !matches!(part,
            std::path::Component::Normal(name) if !name.to_string_lossy().starts_with('.')))
    {
        return Err("unsupported checkout replacement".into());
    }
    harw_plan_bridge::source_collection::validate_source_path(&candidate.path)?;
    Ok(candidate)
}

fn parent(state: &CandidateState, path: &Path) -> Result<File, String> {
    let relative = path.parent().ok_or("missing target directory")?;
    let folder = if relative.as_os_str().is_empty() {
        state.root.try_clone().map_err(io_error)?
    } else {
        source_file(&state.root, relative)?
    };
    harw_fsutil::ensure_owned_directory(&folder).map_err(io_error)?;
    Ok(folder)
}

/// Borrowed only for the exact recovered patch. The host can construct the
/// wire request here but must never wait for a human under the job lock.
/// Return without invoking apply when no authorized decision is available.
pub(crate) struct Patch<'a> {
    row: &'a harw_job_runtime::StoredJob,
    edition: &'a Edition,
    publication_epoch: u64,
}

fn review_parties(
    submitter: &ApprovalActor, actor: &Principal, reviewer: &Principal,
    session: &SessionId, invocation: &str,
) -> Result<(), String> {
    let ApprovalActor::Operator { id } = submitter else {
        return Err("checkout requires an operator".into());
    };
    if id.trim().is_empty() || reviewer.kind() != harw_types::PrincipalKind::Human
        || reviewer.tier() < harw_types::PermissionTier::Operator || reviewer.id() != id
        || actor.kind() != harw_types::PrincipalKind::Model || actor.approval_actor().is_some()
        || actor.id().trim().is_empty() || actor.id() == id
        || actor.id() == invocation || reviewer.id() == invocation || session.as_str() == invocation
        || SessionId::try_from_str(invocation).is_err()
    {
        return Err("checkout requires a distinct hosted reviewer and staging worker".into());
    }
    Ok(())
}

fn next_publication_epoch(source: u64, current: u64) -> Result<u64, String> {
    if source == 0 || current <= source {
        return Err("unverified source epoch".into());
    }
    current.checked_add(1).ok_or_else(|| "checkout epoch exhausted".into())
}

impl<'a> Patch<'a> {
    pub(super) fn for_review(
        row: &'a harw_job_runtime::StoredJob, edition: &'a Edition,
    ) -> Result<Self, String> {
        let manifest = &edition.state.manifest;
        if manifest.parent_work_id != row.job.id.as_str() || row.cancellation.is_some()
            || row.completion.is_some() || row.lease.as_ref().is_none_or(|lease|
                lease.epoch != row.lease_epoch || lease.work_id != row.job.id
                    || lease.is_expired(Timestamp::now()))
            || attempted(&edition.store, edition.receipt)?
        {
            return Err("unavailable checkout review".into());
        }
        single(&edition.state)?;
        same_dir(&edition.store, &pinned_dir(&edition.state.artifact_root)?)?;
        edition.state.verify_sources(&edition.view)?;
        let publication_epoch = next_publication_epoch(manifest.parent_epoch, row.lease_epoch)?;
        Ok(Self { row, edition, publication_epoch })
    }

    pub(crate) fn row(&self) -> &harw_job_runtime::StoredJob { self.row }
    pub(crate) fn receipt(&self) -> ContentDigest { self.edition.receipt }
    pub(crate) fn effect(&self) -> ContentDigest { self.edition.effect }
    pub(crate) fn root(&self) -> &Path { &self.edition.state.source_root }
    pub(crate) fn path(&self) -> Result<&str, String> { Ok(&single(&self.edition.state)?.path) }
    pub(crate) fn worker_id(&self) -> &str { &self.edition.state.manifest.worker_id }
    pub(crate) fn role(&self) -> &str { &self.edition.state.manifest.role }
    pub(crate) fn invocation(&self) -> &str { &self.edition.state.manifest.invocation }
    pub(crate) fn worker_definition(&self) -> Result<ContentDigest, String> {
        self.edition.state.manifest.worker_definition.ok_or_else(|| "missing worker definition".into())
    }
    pub(crate) fn source_epoch(&self) -> u64 { self.edition.state.manifest.parent_epoch }
    pub(crate) fn publication_epoch(&self) -> Result<u64, String> {
        if self.source_epoch() == 0 || self.publication_epoch <= self.source_epoch().saturating_add(1)
            || (self.publication_epoch != self.row.lease_epoch
                && self.row.lease_epoch.checked_add(1) != Some(self.publication_epoch))
        {
            return Err("missing intervening checkout review".into());
        }
        Ok(self.publication_epoch)
    }

    pub(crate) fn review_request(
        &self, owner: &ReviewContext<'_>, issued_at: Timestamp,
    ) -> Result<ApprovalRequest, String> {
        let file = single(&self.edition.state)?;
        let ctx = owner.context;
        let row = self.row;
        let lease = row.lease.as_ref().ok_or("missing checkout lease")?;
        let epoch = self.publication_epoch()?;
        let binding = ctx.sandbox().workspace();
        review_parties(row.scope.submitter(), owner.actor, owner.reviewer,
            ctx.session_id(), self.invocation())?;
        if owner.grant_revision == 0 || ctx.assigned_read().is_some() || ctx.workspace_only_reads()
            || ctx.lifetime_guard().is_none() || ctx.cancel().is_none_or(|stop| stop.is_cancelled())
            || binding.canonical_root() != self.root()
            || row.scope.tenant() != binding.tenant() || row.scope.workspace() != binding.workspace()
            || owner.request.as_str() == row.job.id.as_str()
            || issued_at < row.submitted_at || issued_at > Timestamp::now()
            || (epoch == row.lease_epoch && issued_at > lease.acquired_at)
            || (epoch != row.lease_epoch && issued_at < lease.acquired_at)
        {
            return Err("checkout review is outside the authorized assignment".into());
        }
        Ok(ApprovalRequest {
            id: ApprovalId::try_from_str(owner.request.as_str()).map_err(|_| "request id")?,
            work_id: row.job.id.clone(),
            kind: ApprovalKind::DynamicTool {
                turn_id: ctx.turn_id().clone(),
                tool_name: "coding.publish-reviewed.v1".into(),
                arguments: serde_json::json!({
                    "scope": row.scope, "session": ctx.session_id(), "call": owner.call,
                    "actor": owner.actor, "reviewer": owner.reviewer,
                    "actor_role": "review_requester", "invocation_role": "staging_worker",
                    "job": row.job.id, "publication_epoch": epoch,
                    "receipt": self.receipt(), "effect": self.effect(),
                    "worker": self.worker_definition()?, "worker_id": self.worker_id(),
                    "role": self.role(), "invocation": self.invocation(),
                    "source_epoch": self.source_epoch(),
                    "source_task": self.edition.state.manifest.task,
                    "source_launch": self.edition.state.manifest.launch,
                    "scope_digest": self.edition.state.manifest.review_scope,
                    "grant_revision": owner.grant_revision, "policy": owner.policy,
                    "staging": "temporary sibling, preserve attributes, replace once",
                    "path": file.path, "before": file.preimage, "after": file.digest,
                    "replacement": file.content,
                }),
            },
            summary: format!("Replace {} once for {}. Before {}. After {}. Review {}.",
                file.path, row.job.id.as_str(), file.preimage, file.digest, self.edition.receipt),
            requested_at: issued_at,
            timeout_at: ApprovalRequest::default_timeout_at(issued_at),
            risk: RiskLevel::High,
            decisions: vec![ReviewDecision::ApprovedOnce, ReviewDecision::Rejected],
        })
    }
}

pub(super) enum Previous {
    Fresh,
    Interrupted { preimage_verified: bool },
    Committed(ContentDigest),
}

impl Edition {
    fn decision(&self, owner: &Custody<'_>, row: &harw_job_runtime::StoredJob)
        -> Result<VerifiedDecision, String>
    {
        let file = single(&self.state)?;
        let ctx = owner.context;
        let sandbox = ctx.sandbox();
        let exact = harw_authority::FileWriteScope::exact_files([file.path.clone()])
            .map_err(|_| "invalid checkout path")?;
        if !(owner.live)() || owner.grant_revision == 0
            || ctx.assigned_read().is_some() || ctx.workspace_only_reads() || ctx.lifetime_guard().is_none()
            || ctx.cancel().is_none_or(|stop| stop.is_cancelled())
            || sandbox.workspace() != self.view.workspace()
            || sandbox.write_scope() != self.view.write_scope()
            || sandbox.write_scope() != &exact
            || !sandbox.write_scope().allows_path(Path::new(&file.path))
            || !sandbox.permissions().contains(Permission::WriteWorkspace)
            || row.scope.tenant() != sandbox.workspace().tenant()
            || row.scope.workspace() != sandbox.workspace().workspace()
        {
            return Err("inactive checkout authority".into());
        }
        same_dir(&self.state.root, owner.root)?;
        let pending = owner.approvals.pending(ctx.session_id(), owner.request)
            .map_err(|_| "missing hosted review")?;
        let wire = Patch { row, edition: self, publication_epoch: row.lease_epoch }
            .review_request(&ReviewContext::from(owner), pending.issued_at)?;
        if Timestamp::now() >= wire.timeout_at {
            return Err("checkout decision expired".into());
        }
        let payload = serde_json::to_value(wire).map_err(|_| "invalid checkout review")?;
        let review = owner.review(row, &payload);
        if owner.ticket.approvals_root() != owner.approvals.root() {
            return Err("checkout approval store changed".into());
        }
        if !owner.ticket.approved(&review) {
            return Err("unavailable checkout review owner".into());
        }
        let digest = owner.approvals.verify_hosted_job(&review, &SystemClock)
            .map_err(|_| "unverified checkout decision")?;
        Ok(VerifiedDecision { digest, payload })
    }

    fn result(&self, intent: &[u8]) -> Result<Vec<u8>, String> {
        let expected = single(&self.state)?;
        let actual = self.state.source(&expected.path)?;
        if actual.digest != expected.digest || actual.content != expected.content
            || actual.source_mode != expected.source_mode
            || actual.source_uid != expected.source_uid || actual.source_gid != expected.source_gid
            || (actual.device, actual.inode) == (expected.device, expected.inode)
        {
            return Err("checkout result does not match".into());
        }
        serde_json::to_vec(&("harw.checkout.result/v1", ContentDigest::of(intent),
            self.receipt, actual.digest, actual.device, actual.inode, actual.source_ctime))
            .map_err(|error| error.to_string())
    }

    /// A matching final receipt AND the identical new file are necessary.
    /// No preimage exception for a missing receipt or identical bytes alone.
    pub(super) fn previous(&self, token: &LeaseToken) -> Result<Previous, String> {
        let (key, done) = names(self.receipt);
        if !present(&self.store, &key)? && !present(&self.store, &done)? {
            return Ok(Previous::Fresh);
        }
        let file = source_file(&self.store, Path::new(&key))?;
        harw_fsutil::ensure_private_regular(&file).map_err(io_error)?;
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes).map_err(io_error)?;
        let intent: Intent = serde_json::from_slice(&bytes).map_err(|_| "invalid checkout intent")?;
        if bytes.len() > 4096 || serde_json::to_vec(&intent).map_err(|_| "invalid intent")? != bytes
            || intent.receipt != self.receipt || intent.effect != self.effect
            || intent.work != token.work_id || intent.epoch <= self.state.manifest.parent_epoch
            || intent.epoch >= token.epoch || intent.grant_revision == 0
        {
            return Err("checkout requires reconciliation".into());
        }
        verify_private(&self.store, &key, &bytes)?;
        if !present(&self.store, &done)? {
            // A crash before or after rename can leave the same durable intent.
            // Report only a directly observed preimage. Never synthesize a receipt,
            // clean up a path by name, or retry a reserved publication.
            return Ok(Previous::Interrupted {
                preimage_verified: self.state.verify_sources(&self.view).is_ok(),
            });
        }
        let result = self.result(&bytes)?;
        verify_private(&self.store, &done, &result).map(Previous::Committed)
    }

    fn commit(
        &self, owner: Custody<'_>, registration: &Registration, token: &LeaseToken,
        control: &WorkerExecutionControl, shutdown: &watch::Receiver<bool>,
        check: &dyn Fn() -> Result<(), String>,
    ) -> Result<ContentDigest, String> {
        let file = single(&self.state)?;
        let path = Path::new(&file.path);
        let name = Path::new(path.file_name().ok_or("missing checkout name")?);
        let directory = parent(&self.state, path)?;
        let row = registration.store.get(&token.work_id).map_err(|_| "job missing")?;
        if row.job.id != token.work_id || row.lease_epoch != token.epoch
            || row.lease.as_ref().is_none_or(|lease| lease.token() != *token)
            || row.cancellation.is_some() || row.completion.is_some()
        {
            return Err("checkout no longer holds the registered attempt".into());
        }
        let decision = self.decision(&owner, &row)?;
        let authorize = || -> Result<(), String> {
            check()?;
            if *shutdown.borrow() || shutdown.has_changed().is_err()
                || self.decision(&owner, &row)?.digest != decision.digest
            {
                return Err("checkout stopped or changed".into());
            }
            same_dir(&self.store, &pinned_dir(&self.state.artifact_root)?)?;
            same_dir(&directory, &parent(&self.state, path)?)?;
            self.state.verify_sources(&self.view)?;
            check()
        };
        authorize()?;
        let (key, done) = names(self.receipt);
        if present(&self.store, &done)? || present(&self.store, &key)? {
            return Err("checkout already attempted".into());
        }
        let intent = serde_json::to_vec(&Intent {
            receipt: self.receipt, effect: self.effect, work: token.work_id.clone(), epoch: token.epoch,
            attempt: token.endpoint_commitment(), decision: decision.digest, policy: owner.policy,
            grant_revision: owner.grant_revision,
        }).map_err(|error| error.to_string())?;
        // Spend under the approval store's own lock. A crash before intent
        // creation burns the decision. It cannot authorize another lease.
        authorize()?;
        let review = owner.review(&row, &decision.payload);
        if owner.ticket.approvals_root() != owner.approvals.root() {
            return Err("checkout approval store changed".into());
        }
        if !owner.ticket.approved(&review) {
            return Err("checkout review owner changed".into());
        }
        owner.approvals.spend_hosted_patch(&review, decision.digest, &SystemClock)
            .map_err(|_| "checkout decision cannot be spent")?;
        store_manifest(&self.store, &key, &intent, &authorize)?;
        verify_private(&self.store, &key, &intent)?;
        authorize()?;
        let original = source_file(&self.state.root, path)?;
        let temp = format!(".harw-checkout-{}", SessionId::new().as_str());
        let stage = Path::new(&temp);
        let staged = harw_fsutil::stage_file_at(directory.as_fd(), stage.as_os_str(),
            Some(&original), |out| out.write_all(file.content.as_bytes()))
            .map_err(|error| error.to_string())?;
        let publish = || -> Result<(), String> {
            authorize()?;
            if !harw_fsutil::same_file_at(directory.as_fd(), stage, &staged).map_err(io_error)?
                || !harw_fsutil::same_file_at(directory.as_fd(), name, &original).map_err(io_error)?
            {
                return Err("checkout target changed".into());
            }
            check()?;
            let stopped = control.cancellation.borrow();
            let shutdown = shutdown.borrow();
            if *stopped || *shutdown || !(owner.live)()
                || owner.context.cancel().is_none_or(|stop| stop.is_cancelled())
            {
                return Err("checkout stopped".into());
            }
            harw_fsutil::rename_at(directory.as_fd(), stage, name).map_err(io_error)
        };
        if let Err(error) = publish() {
            if harw_fsutil::same_file_at(directory.as_fd(), stage, &staged).unwrap_or(false) {
                let _ = harw_fsutil::unlink_at(directory.as_fd(), stage);
            }
            return Err(error);
        }
        directory.sync_all().map_err(io_error)?;
        same_dir(&directory, &parent(&self.state, path)?)?;
        if !harw_fsutil::same_file_at(directory.as_fd(), name, &staged).map_err(io_error)? {
            return Err("checkout requires reconciliation".into());
        }
        let result = self.result(&intent)?;
        store_manifest(&self.store, &done, &result, check)?;
        verify_private(&self.store, &done, &result)
    }
}

pub(super) fn attempted(store: &File, receipt: ContentDigest) -> Result<bool, String> {
    let (intent, done) = names(receipt);
    Ok(present(store, &intent)? || present(store, &done)?)
}

impl Edition {
    pub(super) fn publish(
        &self, mount: &Mount, jobs: &Arc<JobStore>, token: &LeaseToken,
        control: &WorkerExecutionControl, check: &dyn Fn() -> Result<(), String>,
    ) -> Result<ContentDigest, String> {
        let (registration, shutdown) = mount;
        if !Arc::ptr_eq(&registration.store, jobs) || registration.work != token.work_id
            || registration.receipt != self.receipt || *shutdown.borrow()
            || shutdown.has_changed().is_err()
        {
            return Err("unavailable checkout owner".into());
        }
        check()?;
        let mut result = Err("no exclusive checkout custody".to_owned());
        let row = jobs.get(&token.work_id).map_err(|_| "missing checkout job")?;
        let patch = Patch { row: &row, edition: self, publication_epoch: token.epoch };
        registration.owner.under_exclusive_custody(
            &token.work_id, self.receipt, &patch, Box::new(|custody| {
                result = self.commit(custody, registration, token, control, shutdown, check);
            }),
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn checkout_review_requires_distinct_authenticated_parties() {
        use harw_types::{IngressSurface, PermissionTier, PrincipalKind};
        let session = SessionId::new();
        let invocation = SessionId::new();
        let actor = Principal::trusted_ingress(PrincipalKind::Model, "requester",
            IngressSurface::Child, PermissionTier::Operator);
        let human = |id: &str, tier| Principal::trusted_ingress(PrincipalKind::Human,
            id, IngressSurface::Tui, tier);
        let submitter = ApprovalActor::Operator { id: "uid:7".into() };
        let reviewer = human("uid:7", PermissionTier::Operator);
        let valid = |actor: &Principal, reviewer: &Principal, invocation: &str| {
            review_parties(&submitter, actor, reviewer, &session, invocation).is_ok()
        };
        assert!(valid(&actor, &reviewer, invocation.as_str()));
        assert!(!valid(&actor, &reviewer, session.as_str()));
        assert!(!valid(&actor, &reviewer, actor.id()));
        assert!(!valid(&actor, &reviewer, reviewer.id()));
        assert!(!valid(&reviewer, &reviewer, invocation.as_str()));
        assert!(!valid(&actor, &human("uid:8", PermissionTier::Owner), invocation.as_str()));
        assert!(!valid(&actor, &human("uid:7", PermissionTier::Observer), invocation.as_str()));
        let alias = Principal::trusted_ingress(PrincipalKind::Model, reviewer.id(),
            IngressSurface::Child, PermissionTier::Operator);
        assert!(!valid(&alias, &reviewer, invocation.as_str()));
    }

    #[test]
    fn checkout_review_binds_next_epoch_and_interrupted_intent_never_replays() -> TestResult {
        use harw_types::{IngressSurface, PermissionTier, PrincipalKind};
        use std::os::unix::fs::PermissionsExt;
        assert!(next_publication_epoch(0, 1).is_err());
        assert!(next_publication_epoch(1, 1).is_err());
        assert!(next_publication_epoch(1, u64::MAX).is_err());
        let root = tempfile::tempdir().map_err(ctx("workspace"))?;
        let private = tempfile::tempdir().map_err(ctx("ledger"))?;
        let jobs = tempfile::tempdir().map_err(ctx("jobs"))?;
        let store = JobStore::new(jobs.path());
        let token = super::super::super::tests::test_claim(&store)?;
        let mut row = store.get(&token.work_id).map_err(ctx("claim"))?;
        let path = root.path().join("file.rs");
        std::fs::write(&path, "before").map_err(ctx("file"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(ctx("mode"))?;
        let request = WorkerRequest {
            worker_id: "writer".into(), role: "rust-implementer".into(),
            owned_paths: vec!["file.rs".into()], text: "review only".into(),
            continuation: false, criteria_total: 1,
        };
        let sandbox = crate::runtime_jobs::job_sandbox(
            crate::runtime_jobs::JobEntry::PlanNode { kind: PlanNodeKind::Coding, may_write: true },
            root.path(),
        ).map_err(ctx("sandbox"))?;
        let exact = restrict_collection_worker_paths(&sandbox, &request.owned_paths)
            .map_err(ctx("paths"))?;
        let view = exact.restrict(&harw_authority::PermissionRequest::from_permissions(
            [Permission::ReadWorkspace],
        ));
        let mut state = CandidateState::new(root.path(), private.path().to_owned(), &request,
            &token.work_id, 1).map_err(ctx("review"))?;
        state.manifest.worker_definition = Some(ContentDigest::of(b"worker"));
        state.manifest.owner = Some(ContentDigest::of(b"owner"));
        state.manifest.review_scope = Some(ContentDigest::of(b"scope"));
        state.manifest.launch = Some(ContentDigest::of(b"launch"));
        let mut file = state.read("target-0000").map_err(ctx("target"))?;
        file.content = "after".into();
        file.digest = ContentDigest::of(file.content.as_bytes());
        state.manifest.candidates.insert("target-0000".into(), file);
        let edition = Edition {
            state, view, store: pinned_dir(private.path()).map_err(ctx("store"))?,
            receipt: ContentDigest::of(b"review"), effect: ContentDigest::of(b"effect"),
        };
        // Model the next two leases without acquiring an actual checkout owner.
        row.scope = harw_job_runtime::JobScope::new(
            exact.workspace().tenant().clone(), exact.workspace().workspace().clone(),
            ApprovalActor::Operator { id: "uid:7".into() },
        );
        row.lease_epoch = 2;
        if let Some(lease) = row.lease.as_mut() { lease.epoch = 2; }
        let patch = Patch::for_review(&row, &edition).map_err(ctx("offer"))?;
        let context = ToolExecutionContext::new(SessionId::new(), harw_types::TurnId::new(),
            edition.view.clone())
            .with_cancel(harw_types::cancel::CancelToken::new())
            .with_lifetime_guard(Some(harw_tools::ToolLifetimeGuard::new(Box::new(()))));
        let actor = Principal::trusted_ingress(PrincipalKind::Model, "requester",
            IngressSurface::Child, PermissionTier::Operator);
        let reviewer = Principal::trusted_ingress(PrincipalKind::Human, "uid:7",
            IngressSurface::Tui, PermissionTier::Operator);
        let mut owner = ReviewContext {
            grant_revision: 1, policy: ContentDigest::of(b"policy"), context: &context,
            call: &ToolCallId::new(), request: &ItemId::new(), actor: &actor, reviewer: &reviewer,
        };
        let issued = Timestamp::now();
        let wire = patch.review_request(&owner, issued).map_err(ctx("wire"))?;
        let value = serde_json::to_value(wire).map_err(ctx("payload"))?;
        let args = &value["kind"]["arguments"];
        assert_eq!(args["publication_epoch"], 3);
        assert_eq!(args["invocation"], patch.invocation());
        assert_eq!(args["job"], token.work_id.as_str());
        assert_eq!(args["replacement"], "after");
        owner.grant_revision = 0;
        assert!(patch.review_request(&owner, issued).is_err());
        owner.grant_revision = 1;
        let mut later = row.clone();
        later.lease_epoch = 3;
        if let Some(lease) = later.lease.as_mut() {
            lease.epoch = 3;
            lease.acquired_at = issued;
        }
        let target = Patch { row: &later, edition: &edition, publication_epoch: 3 };
        let matching = target.review_request(&owner, issued).map_err(ctx("target wire"))?;
        assert_eq!(serde_json::to_value(matching).map_err(ctx("target payload"))?, value);
        later.lease_epoch = 4;
        if let Some(lease) = later.lease.as_mut() {
            lease.epoch = 4;
            lease.acquired_at = issued;
        }
        let stale = Patch { row: &later, edition: &edition, publication_epoch: 3 };
        assert!(stale.review_request(&owner, issued).is_err());
        let replay = Patch { row: &later, edition: &edition, publication_epoch: 4 };
        let fresh = replay.review_request(&owner, issued).map_err(ctx("later wire"))?;
        assert_ne!(serde_json::to_value(fresh).map_err(ctx("later payload"))?, value);
        let intent = Intent {
            receipt: edition.receipt, effect: edition.effect, work: token.work_id.clone(), epoch: 3,
            attempt: ContentDigest::of(b"attempt"), decision: ContentDigest::of(b"decision"),
            policy: owner.policy, grant_revision: 1,
        };
        let (key, done) = names(edition.receipt);
        create_private(&edition.store, Path::new(&key),
            &serde_json::to_vec(&intent).map_err(ctx("intent"))?).map_err(ctx("reserve"))?;
        let next = LeaseToken { epoch: 4, ..token };
        assert!(matches!(edition.previous(&next), Ok(Previous::Interrupted { preimage_verified: true })));
        assert!(Patch::for_review(&later, &edition).is_err());
        std::fs::write(&path, "after").map_err(ctx("unattested bytes"))?;
        assert!(matches!(edition.previous(&next), Ok(Previous::Interrupted { preimage_verified: false })));
        assert!(!present(&edition.store, &done).map_err(ctx("no receipt"))?);
        Ok(())
    }

    #[test]
    fn checkout_rejects_empty_effect_scope_expansion_and_privileged_metadata() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("workspace"))?;
        let private = tempfile::tempdir().map_err(ctx("ledger"))?;
        std::fs::write(root.path().join("file.rs"), b"before").map_err(ctx("original"))?;
        let request = WorkerRequest {
            worker_id: "writer".into(), role: "rust-implementer".into(),
            owned_paths: vec!["file.rs".into()], text: "review only".into(),
            continuation: false, criteria_total: 1,
        };
        let mut state = CandidateState::new(root.path(), private.path().to_owned(), &request,
            &WorkId::from_str("job"), 1).map_err(ctx("review"))?;
        let mut file = state.read("target-0000").map_err(ctx("target"))?;
        assert!(single(&state).is_err());
        file.content = "after".into();
        file.digest = ContentDigest::of(file.content.as_bytes());
        file.source_mode = 0o100600;
        state.manifest.candidates.insert("target-0000".into(), file.clone());
        assert!(single(&state).is_ok());
        state.manifest.targets.insert("target-0001".into(), "extra.rs".into());
        assert!(single(&state).is_err());
        state.manifest.targets.remove("target-0001");
        file.source_mode |= 0o4000;
        state.manifest.candidates.insert("target-0000".into(), file);
        assert!(single(&state).is_err());
        assert_eq!(std::fs::read(root.path().join("file.rs")).map_err(ctx("unchanged"))?, b"before");
        Ok(())
    }
}

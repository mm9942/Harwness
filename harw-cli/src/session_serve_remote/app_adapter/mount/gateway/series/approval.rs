//! Local owner approval for a single same-edition lookup. No discovery,
//! SQL head recovery, model action or serialization of a capability.
use super::{Access, Arc, Digest, Domain, Gate, Hint, HostError, Installed, MemoryHead,
    PieceReceipt, PieceRef, ProtectedReview, Publication, Review, ReviewRecord, Stage, Stamp};
use super::super::{Checkpoint, Gateway, Origin, Request};
use harw_app_adapter_worker::execution::owner::series::ReadFrontier;
use harw_operations::OpContext;
use harw_ops::workbench::app_effect::{Review as Workbench, Scope};
use harw_secrets::DekWrapper;
use harw_types::{ItemId, ReviewDecision};
use std::cell::Cell;

/// Existing enrollment inputs. The independent owner must pin the database,
/// wrapping key and protected floor outside the profile. An absent checkpoint
/// or missing witness is never provisioned by a translation request.
pub(in crate::session_serve_remote) struct ReadInput<'a> {
    pub key: &'a dyn DekWrapper,
    pub floor: &'a Checkpoint,
    pub partition: Digest,
    pub occurrence: PieceRef,
    pub original: &'a str,
    pub inspect: Arc<dyn Fn() -> Option<Stamp> + Send + Sync>,
}

/// Stable identity of the protected memory floor. Different applications,
/// projects and languages must never alias a ledger or an account budget.
pub(in crate::session_serve_remote) fn memory_domain(
    stamp: Stamp, stage: &Stage<'_>, partition: Digest, wrapping: Digest,
) -> Option<Domain> {
    let s = stamp.selection;
    if partition == [0;32] || wrapping == [0;32] || !stage.scope.valid()
        || s.owner != stage.scope.owner || s.work != stage.scope.work
        || Some(s.series) != stage.scope.series || s.edition != stage.scope.edition
        || s.device != stage.scope.device || s.profile != stage.scope.profile
        || s.incarnation != stage.scope.incarnation || s.instance == 0 || s.project == 0
    {
        return None;
    }
    let bytes = serde_json::to_vec(&(s.tenant, s.workspace, s.installation,
        s.instance, s.project, stage.scope, partition, wrapping)).ok()?;
    Some(Domain {
        owner: s.owner, generation: s.incarnation,
        incarnation: blake3::derive_key("harwness.paired.series.floor.v1", &bytes),
    })
}

struct Read<'a> {
    gateway: &'a Gateway,
    installed: &'a Installed,
    stage: &'a Stage<'a>,
    input: ReadInput<'a>,
    gate: Gate,
    domain: Domain,
    head: MemoryHead,
    confirmed: usize,
    access: Access,
    wrapping: Digest,
}

impl Read<'_> {
    fn current(&self) -> bool {
        let i = self.installed;
        self.gate.live() && (i.inspect)() == Some(i.auth)
            && self.input.key.public_wrap_pin() == Some(self.wrapping)
            && self.input.floor.current(self.domain).is_ok_and(|h|
                h.revision == self.head.revision && h.digest == self.head.digest)
            && self.gate.live()
    }
}

#[must_use]
pub(in crate::session_serve_remote) struct Pending<'a> {
    read: Read<'a>,
    review: Workbench,
}

impl Pending<'_> {
    /// For the authenticated CLI/TUI presenter. Do not turn a missing or
    /// cancelled prompt into approval. The normal translation remains separate.
    pub(in crate::session_serve_remote) fn prompt(&self) -> (&ItemId, String) {
        let a = self.read.access;
        let p = self.read.stage;
        (self.review.request(), format!(
            "Use one reviewed translation hint for {} in instance {}, project {}, series {}, work {}, edition {} ({} → {})? Confirm you have read through chapter/spine {}, paragraph {}. Allow the local lookup for that occurrence only. No new facts will be saved. [y/N]",
            p.admission.principal.package, a.instance, a.project, a.series, a.work, a.edition,
            p.scope.source_locale, p.scope.target_locale, self.read.input.occurrence.chapter_or_spine_occurrence,
            self.read.input.occurrence.paragraph,
        ))
    }
}

impl Gateway {
    fn series_job_current(&self, installed: &Installed) -> bool {
        let r = &installed.registration;
        self.issuer.local_job(Origin::Dispatch(&installed.member),
            &Request::Result { job: r.job.clone() }, |job| {
                if job.binding != r.binding || job.reviewed_stage != installed.stage
                    || job.recipient != r.recipient { return Err(HostError::Revoked); }
                Ok(())
            }).is_ok()
    }

    pub(in crate::session_serve_remote) fn present_series_read<'a>(
        &'a self, ctx: &OpContext, installed: &'a Installed, stage: &'a Stage<'a>,
        input: ReadInput<'a>,
    ) -> Option<Pending<'a>> {
        let stamp = (input.inspect)()?;
        let s = stamp.selection;
        let gate = Gate { stamp, inspect: input.inspect.clone() };
        let r = &installed.registration;
        let request = &stage.admission.request;
        let p = &stage.admission.principal;
        let plan = stage.grant.plan;
        let index = plan.ordered_piece_refs.iter().position(|piece| *piece == input.occurrence)?;
        let target = plan.ordered_piece_refs.iter().position(|piece| *piece == stage.grant.target)?;
        // Confirm only the one selected witness. Never accept a caller's
        // claimed progress count or allow the current/future occurrence.
        let confirmed = index.checked_add(1)?;
        if !self.series_job_current(installed) || !gate.live() || !r.first_issue
            || !r.resolve || !r.result || r.association != Some(stamp.association)
            || stamp.authorization != installed.auth || stamp.stage != installed.stage
            || installed.stage != stage.review_commitment().ok()?
            || !stage.grant.opted_in || !plan.retention.curated
            || p.package.is_empty() || p.package.len() > 128
            || !p.package.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
            || confirmed > target
            || input.original.is_empty() || input.original.len() > 2_097_152
            || input.partition == r.partition || std::ptr::eq(input.floor, installed.retained.as_ref())
            || s.allow_retention || s.binding != r.binding || s.account != installed.auth.account
            || s.tenant != p.tenant || s.workspace != p.workspace || s.installation != p.installation
            || s.channel_epoch != p.channel_epoch || s.grant_epoch != stage.admission.grant_epoch
        {
            return None;
        }
        let wrapping = input.key.public_wrap_pin()?;
        let domain = memory_domain(stamp, stage, input.partition, wrapping)?;
        if domain == installed.auth.domain { return None; }
        let head = input.floor.current(domain).ok()?;
        let head = MemoryHead { revision: head.revision, digest: head.digest };
        let doc = stamp.document;
        let bytes = serde_json::to_vec(&(
            (r.binding, stamp.association, installed.auth.decision, installed.stage, stamp.login_epoch),
            (doc.review_id, doc.source, doc.roles, doc.recipient, s.account, s.grant_epoch),
            (domain, head.revision, head.digest, confirmed, index, target),
        )).ok()?;
        let context = blake3::derive_key("harwness.paired.series.review.v1", &bytes);
        let access = Access {
            document: doc, session: r.binding, account: installed.auth.account, owner: p.owner,
            device: p.device, profile: p.profile, tenant: p.tenant, workspace: p.workspace,
            installation: p.installation, channel_epoch: p.channel_epoch, instance: s.instance,
            project: s.project, series: s.series, work: s.work, edition: s.edition,
            incarnation: s.incarnation, source_revision: stage.scope.source_revision,
            graph_revision: stage.grant.graph_revision, grant_epoch: stage.admission.grant_epoch,
            job: stage.job.job, operation: request.operation_id, claim_epoch: stage.claim_epoch,
            permit_ref: request.permit_ref, manifest: stage.job.manifest,
            projection: stage.admission.projection, execution: request.budget_reservation.resolution,
            context, read_reviewed: true, retain_reviewed: false,
        };
        if !s.permits(&access) { return None; }
        let read = Read { gateway: self, installed, stage, input, gate, domain, head, confirmed, access, wrapping };
        if !read.current() { return None; }
        let profile = harw_home::profile_dir(&self.issuer.0.home, &self.issuer.0.profile).ok()?;
        let review = Workbench::begin_series_read(ctx, Scope {
            binding: context, tenant: r.tenant.clone(), workspace: installed.workspace.clone(),
            session: r.session.clone(), revision: installed.revision, expires: r.expires,
        }, &harw_home::knowledge_dir(&profile))?;
        Some(Pending { read, review })
    }

    pub(in crate::session_serve_remote) fn decide_series_read<'a>(
        &self, ctx: &OpContext, pending: Pending<'a>, request: &ItemId, answer: ReviewDecision,
    ) -> Option<ApprovedRead<'a>> {
        let Pending { read, review } = pending;
        let binding = read.access.context;
        // Do not acquire the host/knowledge locks from the decision callback.
        if answer != ReviewDecision::Rejected
            && (!read.current() || !self.series_job_current(read.installed)) { return None; }
        let ok = review.decide(ctx, request, binding, answer, |proof| proof.matches(binding))?;
        if !ok || !read.current() || !self.series_job_current(read.installed) { return None; }
        Some(ApprovedRead { read })
    }
}

/// Move-only. Access to the local observation is limited to the duration
/// of the one authorized gateway execution. No lookup handle is returned.
#[must_use]
pub(in crate::session_serve_remote) struct ApprovedRead<'a> { read: Read<'a> }

struct Active<'a, 'b> {
    read: &'b Read<'a>,
    observe: Cell<Option<&'b dyn Fn(&Access, Option<&Hint>) -> bool>>,
}

impl ApprovedRead<'_> {
    pub(in crate::session_serve_remote) fn run<T>(
        self, observe: &dyn Fn(&Access, Option<&Hint>) -> bool,
        execute: impl FnOnce(Review<'_>) -> T,
    ) -> T {
        let active = Active { read: &self.read, observe: Cell::new(Some(observe)) };
        execute(Review {
            inspect: self.read.gate.inspect.clone(), journal: &active, key: self.read.input.key,
        })
    }
}

impl ProtectedReview for Active<'_, '_> {
    fn record(&self) -> Option<ReviewRecord> {
        let r = self.read;
        if !r.current() { return None; }
        Some(ReviewRecord {
            access: r.access, selected: Some(r.gate.stamp.selection),
            book: r.installed.retained.current(r.installed.auth.domain).ok()?,
            source: r.stage.scope.clone(), partition: r.input.partition, memory_head: r.head,
            wrapping_pin: r.wrapping, stages: vec![r.installed.stage], facts: Vec::new(),
            frontier: ReadFrontier::Reader { confirmed: r.confirmed }, prior: None,
        })
    }

    fn reopen_source(&self, piece: PieceRef) -> Option<(PieceRef, String)> {
        let r = self.read;
        (piece == r.input.occurrence && r.current()).then(|| (piece, r.input.original.to_owned()))
    }

    fn observe(&self, access: &Access, hint: Option<&Hint>) -> bool {
        // Bound drops the SQL transaction before this host membership and
        // Workbench revision check. Never re-enter those locks in record().
        let live = || self.read.current()
            && self.read.gateway.series_job_current(self.read.installed);
        self.observe.take().is_some_and(|deliver|
            access == &self.read.access && live() && deliver(access, hint) && live())
    }

    // Read-only permission never doubles as post-settlement fact approval.
    fn publication<'a>(&'a self, _: &'a Stage<'a>, _: &PieceReceipt) -> Option<Publication<'a>> { None }
    fn advance(&self, _: &Access, _: &PieceReceipt, _: MemoryHead, _: MemoryHead) -> bool { false }
}

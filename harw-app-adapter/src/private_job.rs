//! Host-only value checks. No scheduler, authority issuer, storage or transport.
use crate::Error;
pub type Digest = [u8; 32];
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PieceRef {
    pub source_revision: u64,
    pub edition_or_work: u64,
    pub chapter_or_spine_occurrence: u64,
    pub paragraph: u64,
    pub utf8_range: (u32, u32),
    pub protected_group_digest: Digest,
    pub source_hash: Digest,
    pub chunker_version: u16,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JobRef {
    pub owner: u64,
    pub job: u64,
    pub manifest: Digest,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    TranslationOnly,
    Chat,
    Generation,
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Retrieve,
    ResolveTerms,
    Translate,
    ExtractRelations,
    VerifySeam,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    AuthorizedSnapshot,
    VerifiedImport,
    Denied,
}
pub struct JobPlan {
    pub owner: u64,
    pub purpose: Purpose,
    pub manifest_digest: Digest,
    pub ordered_piece_refs: Vec<PieceRef>,
    pub graph_revision: u64,
    pub role_resolutions: std::collections::BTreeMap<Role, Digest>,
    pub limits: Digest,
    pub permissions: Access,
    pub retention: Retention,
    pub expires_at: u64,
}
#[derive(Clone, Copy)]
pub struct Evidence {
    pub host_jobs: bool,
    pub encrypted_store: bool,
    pub key_lifecycle: bool,
    pub approved: bool,
}
#[derive(Clone, Copy)]
pub struct Retention {
    pub curated: bool,
    pub sidecar: bool,
}
pub enum End {
    Cancel,
    Expiry,
    Complete,
    Forget,
}
pub struct Cleanup {
    pub revoke_working: bool,
    pub keep_curated: bool,
    pub keep_sidecar: bool,
    pub purge_views: bool,
}
impl Retention {
    pub fn cleanup(self, end: End, retained_verified: bool) -> Result<Cleanup, Error> {
        let forget = matches!(end, End::Forget);
        if matches!(end, End::Complete) && (self.curated || self.sidecar) && !retained_verified {
            return Err(Error::Unknown);
        }
        Ok(Cleanup {
            revoke_working: true,
            keep_curated: self.curated && !forget,
            keep_sidecar: self.sidecar && !forget,
            purge_views: forget,
        })
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    pub id: u64,
    pub role: Role,
    pub resolution: Digest,
    pub operation_id: u64,
    pub attempt: u64,
    /// Remaining admissions after checking all dimensions at job, account, route, model, role.
    pub capacity: [u32; 5],
    pub price_verified: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct StageRequest {
    pub job_ref: JobRef,
    pub claim_epoch: u64,
    pub piece_ref: PieceRef,
    pub role: Role,
    pub operation_id: u64,
    pub input_digest: Digest,
    pub dependency_stamps: Digest,
    pub permit_ref: u64,
    pub budget_reservation: Reservation,
    pub deadline: u64,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Charge {
    NotSent,
    Reported,
    AckUnknown,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Verified,
    Committed,
    AckUnknown,
    Rejected,
}
pub struct StageResult {
    pub operation_id: u64,
    pub status: State,
    pub bounded_value: Value,
    pub witnesses: Vec<PieceRef>,
    pub actual_resolution_stamp: Option<Digest>,
    pub usage: Option<u64>,
    pub charge_state: Charge,
}
pub enum Relation {
    AgeAtEvent(u8),
    AdoptiveSibling,
    BiologicalSibling,
    Address,
    Uncertain,
}
pub struct Candidate {
    pub kind: Relation,
    pub span: (u32, u32),
    pub subject: u64,
    pub event: u64,
}
pub enum Value {
    PriorDecisionRefs(Vec<u64>),
    TermChoices(Vec<u64>),
    ValidatedBatchRef(u64),
    Relations(Vec<Candidate>),
    SeamSlots(Vec<u64>),
}
#[derive(Clone, Copy)]
pub struct PieceReceipt {
    pub job_ref: JobRef,
    pub piece_ref: PieceRef,
    pub operation_id: u64,
    pub attempt_id: u64,
    pub claim_epoch: u64,
    pub dependency_digest: Digest,
    pub execution_digest: Digest,
    pub projection_digest: Digest,
    pub result_digest: Digest,
    pub usage: Option<u64>,
    pub charge_state: Charge,
    pub state: State,
}
impl JobPlan {
    pub fn admit(&self, job: JobRef, now: u64, e: Evidence) -> Result<(), Error> {
        if self.purpose != Purpose::TranslationOnly
            || self.permissions == Access::Denied
            || !e.approved
        {
            return Err(Error::Denied);
        }
        if !(e.host_jobs && e.encrypted_store && e.key_lifecycle) {
            return Err(Error::Unsupported);
        }
        if job.owner != self.owner || job.manifest != self.manifest_digest || now >= self.expires_at
        {
            return Err(Error::Stale);
        }
        let mut seen = std::collections::BTreeSet::new();
        if self.owner == 0
            || job.job == 0
            || self.graph_revision == 0
            || self.limits == [0; 32]
            || job.manifest == [0; 32]
            || self.ordered_piece_refs.is_empty()
            || self.ordered_piece_refs.iter().any(|p| {
                p.source_revision == 0
                    || p.edition_or_work == 0
                    || p.chunker_version == 0
                    || p.utf8_range.0 >= p.utf8_range.1
                    || p.source_hash == [0; 32]
                    || p.protected_group_digest == [0; 32]
                    || !seen.insert(*p)
            })
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
    pub fn check_stage(
        &self,
        r: &StageRequest,
        live: JobRef,
        epoch: u64,
        now: u64,
        e: Evidence,
    ) -> Result<(), Error> {
        self.admit(live, now, e)?;
        if r.job_ref != live
            || epoch == 0
            || r.claim_epoch != epoch
            || r.deadline <= now
            || r.deadline > self.expires_at
            || !self.ordered_piece_refs.contains(&r.piece_ref)
        {
            return Err(Error::Stale);
        }
        let b = r.budget_reservation;
        if r.input_digest == [0; 32]
            || r.dependency_stamps == [0; 32]
            || r.permit_ref == 0
            || r.operation_id == 0
            || b.id == 0
            || b.attempt == 0
            || b.operation_id != r.operation_id
            || b.role != r.role
            || b.resolution == [0; 32]
            || self.role_resolutions.get(&r.role) != Some(&b.resolution)
            || !b.price_verified
        {
            return Err(Error::Denied);
        }
        if b.capacity.contains(&0) {
            return Err(Error::Busy);
        }
        Ok(())
    }
    /// One-based manifest ordinals. Coverage is supplied independently by the owner.
    pub fn permits_prior(
        &self,
        purpose: Purpose,
        fact: &PieceRef,
        target: &PieceRef,
        frontier: Frontier,
    ) -> bool {
        if purpose != Purpose::TranslationOnly || self.purpose != purpose {
            return false;
        }
        let index = |p: &PieceRef| self.ordered_piece_refs.iter().position(|x| x == p);
        match (index(fact), index(target)) {
            (Some(i), Some(j)) if i < j => match frontier {
                Frontier::Reader { confirmed } => i < confirmed,
                Frontier::Job { validated, granted } => granted && i < validated,
            },
            _ => false,
        }
    }
    pub fn watermark(
        &self,
        job: JobRef,
        receipts: &[PieceReceipt],
        current: impl Fn(&PieceReceipt) -> bool,
    ) -> usize {
        if self.owner != job.owner || self.manifest_digest != job.manifest {
            return 0;
        }
        self.ordered_piece_refs
            .iter()
            .zip(receipts)
            .take_while(|(p, r)| {
                r.job_ref == job
                    && **p == r.piece_ref
                    && r.state == State::Committed
                    && r.charge_state != Charge::AckUnknown
                    && current(r)
            })
            .count()
    }
}
pub enum Frontier {
    Reader { confirmed: usize },
    Job { validated: usize, granted: bool },
}
impl StageResult {
    pub fn validate(&self, r: &StageRequest) -> Result<(), Error> {
        if self.status == State::AckUnknown || self.charge_state == Charge::AckUnknown {
            return Err(Error::Unknown);
        }
        if self.status != State::Verified
            || self.operation_id != r.operation_id
            || self.actual_resolution_stamp != Some(r.budget_reservation.resolution)
            || self.witnesses.as_slice() != [r.piece_ref]
        {
            return Err(Error::Stale);
        }
        let (start, end) = r.piece_ref.utf8_range;
        let valid = match (&self.bounded_value, r.role) {
            (Value::Relations(v), Role::ExtractRelations) => {
                v.len() <= 8
                    && v.iter().all(|c| {
                        c.subject != 0
                            && c.event != 0
                            && start <= c.span.0
                            && c.span.0 < c.span.1
                            && c.span.1 <= end
                    })
            }
            (Value::PriorDecisionRefs(v), Role::Retrieve)
            | (Value::TermChoices(v), Role::ResolveTerms)
            | (Value::SeamSlots(v), Role::VerifySeam) => v.len() <= 64 && !v.contains(&0),
            (Value::ValidatedBatchRef(id), Role::Translate) => *id != 0,
            _ => false,
        };
        if valid { Ok(()) } else { Err(Error::Invalid) }
    }
}
impl PieceReceipt {
    pub fn check_commit(&self, r: &StageRequest, projection: Digest) -> Result<(), Error> {
        if r.role != Role::Translate
            || projection == [0; 32]
            || self.state != State::Committed
            || self.charge_state == Charge::AckUnknown
            || self.job_ref != r.job_ref
            || self.piece_ref != r.piece_ref
            || self.operation_id != r.operation_id
            || self.attempt_id != r.budget_reservation.attempt
            || self.claim_epoch != r.claim_epoch
            || self.dependency_digest != r.dependency_stamps
            || self.execution_digest != r.budget_reservation.resolution
            || self.projection_digest != projection
            || self.result_digest == [0; 32]
        {
            return Err(Error::Stale);
        }
        Ok(())
    }
}
pub enum Delivery {
    AckUnknown,
    UnprocessedTransient,
    Other,
}
/// Eligibility only. Re-admission and a fresh reservation are mandatory.
pub fn retry_delay(
    delivery: Delivery,
    idempotent: bool,
    retries: u8,
    retry_after: u64,
    jitter: u64,
    remaining: u64,
) -> Option<u64> {
    if !matches!(delivery, Delivery::UnprocessedTransient) || !idempotent || retries >= 2 {
        return None;
    }
    let delay = retry_after.max((1u64 << retries) + jitter.min(3));
    (delay <= 60 && delay < remaining).then_some(delay)
}

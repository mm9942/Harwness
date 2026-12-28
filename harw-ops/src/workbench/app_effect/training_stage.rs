//! Owner-local encrypted candidate staging. No model/tool command, network,
//! raw transcript, text/effect labels or export capability. The original
//! approved consent and independent durable journal proof must both be live.
use super::*;
use harw_core::{
    TranscriptStateStore,
    training_capture::{ClosedCapture, Shape, Terminal},
};
use harw_job_store::{RecordStore, StoreError, StoreRecord};
use harw_secrets::{CryptoPolicy, DekWrapper, SecretId, SecretRecord, envelope};
use secrecy::{ExposeSecret, SecretVec};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
const MAX_STAGED_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageError {
    Denied,
    Invalid,
    Custody,
    Storage,
    AlreadyStaged,
}
impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Denied => "Training staging denied",
            Self::Invalid => "Invalid training metadata",
            Self::Custody => "Training custody unavailable",
            Self::Storage => "Training staging unavailable",
            Self::AlreadyStaged => "Training turn already staged",
        })
    }
}
impl std::error::Error for StageError {}
type Result<T> = std::result::Result<T, StageError>;

/// Canonical exact recipient identity, independent of the model/provider.
pub fn recipient_pin(wrapper: &dyn DekWrapper) -> Option<[u8; 32]> {
    harw_secrets::dek_wrapper::validate_wrapper_identity(wrapper.key_id(), wrapper.profile_id())
        .ok()?;
    Some(
        *ContentDigest::of(
            &serde_json::to_vec(&(
                "harw.training.recipient.v1",
                wrapper.profile_id(),
                wrapper.key_id(),
                wrapper.key_generation(),
            ))
            .ok()?,
        )
        .as_bytes(),
    )
}
fn owner(ctx: &OpContext, binding: &ConsentBinding) -> bool {
    let Some(principal) = ctx.service::<Principal>() else {
        return false;
    };
    let workspace = ctx.sandbox().workspace();
    let subject =
        serde_json::to_vec(&("harw.training.subject.v1", &binding.tenant, principal.id()))
            .ok()
            .map(|bytes| *ContentDigest::of(&bytes).as_bytes());
    principal.kind() == PrincipalKind::Human
        && principal.tier() == PermissionTier::Owner
        && matches!(
            principal.surface(),
            IngressSurface::Cli | IngressSurface::Tui
        )
        && ctx.tenant() == Some(&binding.tenant)
        && workspace.tenant() == &binding.tenant
        && workspace.workspace() == &binding.workspace
        && ctx.session_id() == &binding.session
        && subject == Some(binding.subject)
        && !ctx.cancel_token().is_some_and(|c| c.is_cancelled())
}

/// No raw identities or source text outside the ciphertext; only an opaque
/// deterministic row locator. Inside, ID-free event classes and commitments.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    sealed: SecretRecord,
}
impl StoreRecord for Row {
    fn record_id(&self) -> &str {
        &self.id
    }
}
struct Candidate {
    id: String,
    body: SecretVec<u8>,
    events: usize,
    digest: [u8; 32],
}
/// Owner-local receipt, no public constructor, serialization, or grant.
/// Staging survives restart; this live verification capability deliberately
/// does not. A separate fresh owner review is required for any export.
pub struct StagedTrainingReceipt {
    id: String,
    digest: [u8; 32],
    events: usize,
}
impl StagedTrainingReceipt {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn event_count(&self) -> usize {
        self.events
    }
}

/// Mounted only at the independently authorized owner's private directory.
/// Never accept a model/device supplied path or wrapper; the staging store is
/// distinct from the ordinary transcript and cannot issue exports.
pub struct TrainingStageVault<'a> {
    records: RecordStore<Row>,
    wrapper: &'a dyn DekWrapper,
    pin: [u8; 32],
}
impl<'a> TrainingStageVault<'a> {
    pub fn create(root: &Path, wrapper: &'a dyn DekWrapper) -> Result<Self> {
        let pin = recipient_pin(wrapper).ok_or(StageError::Custody)?;
        if !root.exists() {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(root).map_err(|_| StageError::Storage)?;
        }
        let metadata = std::fs::symlink_metadata(root).map_err(|_| StageError::Storage)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(StageError::Denied);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(StageError::Denied);
            }
        }
        let records = RecordStore::create_ambient(root).map_err(|_| StageError::Storage)?;
        Ok(Self {
            records,
            wrapper,
            pin,
        })
    }
    fn current(
        &self,
        ctx: &OpContext,
        ledger: &ConsentLedger,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        source_current: &impl Fn(&ConsentBinding) -> bool,
    ) -> bool {
        owner(ctx, binding)
            && binding.recipient == self.pin
            && recipient_pin(self.wrapper) == Some(self.pin)
            && ledger.closed_shapes(binding, closed).is_some()
            && source_current(binding)
    }
    fn candidate(
        &self,
        ctx: &OpContext,
        ledger: &ConsentLedger,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        journal: &TranscriptStateStore,
        source_current: &impl Fn(&ConsentBinding) -> bool,
    ) -> Result<Candidate> {
        if !self.current(ctx, ledger, binding, closed, source_current) {
            return Err(StageError::Denied);
        }
        let source = ledger
            .reconcile_closed(binding, closed, journal)
            .map_err(|_| StageError::Denied)?;
        let shapes = ledger
            .closed_shapes(binding, closed)
            .ok_or(StageError::Denied)?;
        // IDs stay in this temporary in-memory ordinal map and are never
        // serialized. Placement and tool effects are deliberately unlabelled.
        let mut calls = HashMap::new();
        let mut rows = Vec::new();
        for shape in shapes {
            match shape {
                Shape::Started{..}=>{},
                Shape::UserMessage{..}=>rows.push(serde_json::json!({"kind":"user_message"})),
                Shape::AssistantMessage{..}=>rows.push(serde_json::json!({"kind":"assistant_message"})),
                Shape::Requested{call,class,..}=>{
                    let ordinal=calls.len();if calls.insert(call,ordinal).is_some(){return Err(StageError::Invalid);}
                    rows.push(serde_json::json!({"kind":"tool_request","ordinal":ordinal,"class":class}));
                }
                Shape::Completed{call,success,..}=>rows.push(serde_json::json!({"kind":"tool_result","ordinal":calls.get(call).ok_or(StageError::Invalid)?,"success":success})),
                Shape::Terminal{state:Terminal::Completed,..}=>rows.push(serde_json::json!({"kind":"terminal","state":"completed"})),
                _=>return Err(StageError::Invalid),
            }
        }
        // Stable dataset/session/source/turn identity independent of renewed
        // capture generation or recipient: a later approval cannot restage it.
        let id_seed = SecretVec::new(
            serde_json::to_vec(&(
                "harw.training.stage-id.v1",
                &binding.tenant,
                &binding.workspace,
                &binding.session,
                binding.dataset,
                binding.source_revision,
                closed.turn(),
            ))
            .map_err(|_| StageError::Invalid)?,
        );
        let id = ContentDigest::of(id_seed.expose_secret()).to_string();
        let scope_seed = SecretVec::new(
            serde_json::to_vec(&(
                "harw.training.stage-scope.v1",
                &id,
                binding.subject,
                binding.generation,
                binding.registry,
                binding.recipient,
                binding.review_receipt,
                source.record_count(),
            ))
            .map_err(|_| StageError::Invalid)?,
        );
        let scope_pin = *ContentDigest::of(scope_seed.expose_secret()).as_bytes();
        let events = rows.len();
        let data=SecretVec::new(serde_json::to_vec(&serde_json::json!({"schema":"harw.training.metadata-staging.v1","id":id,"scope_commitment":scope_pin,"events":rows})).map_err(|_|StageError::Invalid)?);
        if events == 0
            || data.expose_secret().len() > MAX_STAGED_BYTES
            || !self.current(ctx, ledger, binding, closed, source_current)
        {
            return Err(StageError::Denied);
        }
        let digest = *ContentDigest::of(data.expose_secret()).as_bytes();
        Ok(Candidate {
            id,
            body: data,
            events,
            digest,
        })
    }
    /// A locally reviewed capture permits private candidate staging, NOT
    /// training/disclosure. Revalidate actual durable source again before
    /// atomic no-clobber publication; an ambiguous write is never retried.
    pub fn stage(
        &self,
        ctx: &OpContext,
        ledger: &ConsentLedger,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        journal: &TranscriptStateStore,
        source_current: impl Fn(&ConsentBinding) -> bool,
    ) -> Result<StagedTrainingReceipt> {
        let c = self.candidate(ctx, ledger, binding, closed, journal, &source_current)?;
        let sealed = envelope::seal_v3(
            self.wrapper,
            &CryptoPolicy::strongest(),
            SecretId::new(),
            c.body.expose_secret(),
        )
        .map_err(|_| StageError::Custody)?;
        if !self.current(ctx, ledger, binding, closed, &source_current)
            || ledger.reconcile_closed(binding, closed, journal).is_err()
        {
            return Err(StageError::Denied);
        }
        self.records
            .create_once(&Row {
                id: c.id.clone(),
                sealed,
            })
            .map_err(|e| {
                if matches!(e, StoreError::AlreadyExists { .. }) {
                    StageError::AlreadyStaged
                } else {
                    StageError::Storage
                }
            })?;
        if !self.current(ctx, ledger, binding, closed, &source_current) {
            return Err(StageError::Denied);
        }
        Ok(StagedTrainingReceipt {
            id: c.id,
            digest: c.digest,
            events: c.events,
        })
    }
    /// Verify the matching encrypted row with fresh owner, recipient, consent
    /// and journal evidence. No plaintext release, no durable export authority.
    pub fn verify(
        &self,
        ctx: &OpContext,
        ledger: &ConsentLedger,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        journal: &TranscriptStateStore,
        receipt: &StagedTrainingReceipt,
        source_current: impl Fn(&ConsentBinding) -> bool,
    ) -> Result<()> {
        let candidate = self.candidate(ctx, ledger, binding, closed, journal, &source_current)?;
        if candidate.id != receipt.id
            || candidate.digest != receipt.digest
            || candidate.events != receipt.events
        {
            return Err(StageError::Denied);
        }
        let row = self
            .records
            .load(&receipt.id)
            .map_err(|_| StageError::Storage)?;
        if row.id != receipt.id || row.sealed.key_generation != Some(self.wrapper.key_generation())
        {
            return Err(StageError::Denied);
        }
        let policy = CryptoPolicy::strongest();
        if row.sealed.kem_algo != policy.kem || row.sealed.aead_algo != policy.aead {
            return Err(StageError::Denied);
        }
        let plain =
            envelope::open_v3(self.wrapper, &row.sealed).map_err(|_| StageError::Custody)?;
        if plain.expose_secret().as_ref() != candidate.body.expose_secret().as_slice()
            || !self.current(ctx, ledger, binding, closed, &source_current)
            || ledger.reconcile_closed(binding, closed, journal).is_err()
        {
            return Err(StageError::Denied);
        }
        Ok(())
    }
}

/// A fresh local review of one exact staged metadata candidate and an
/// independently authorized destination. It is not a network/export job,
/// and cannot be reconstructed from a persisted approval or receipt ID.
#[must_use]
pub struct TrainingProjectionReview {
    review: Review,
    binding: ConsentBinding,
    id: String,
    material: [u8; 32],
    events: usize,
    destination: [u8; 32],
    digest: [u8; 32],
}

/// ID-free metadata released to the trusted local owner after review. No
/// source text, transport handle, tool grant, or serializable bearer proof.
pub struct ReviewedTrainingMetadata {
    destination: [u8; 32],
    lineage: TrajectoryLineage,
    events: serde_json::Value,
}
impl ReviewedTrainingMetadata {
    pub fn destination(&self) -> [u8; 32] {
        self.destination
    }
    pub fn events(&self) -> &serde_json::Value {
        &self.events
    }
}

impl TrainingStageVault<'_> {
    /// Verify the actual sealed record before presenting a fresh decision.
    /// The destination is an opaque identity from the trusted local owner,
    /// not an endpoint URL or permission supplied by a model.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_projection(
        &self,
        ctx: &OpContext,
        ledger: &ConsentLedger,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        journal: &TranscriptStateStore,
        receipt: &StagedTrainingReceipt,
        revision: ContentDigest,
        expected_root: &Path,
        destination: [u8; 32],
        source_current: impl Fn(&ConsentBinding, [u8; 32]) -> bool,
    ) -> Result<TrainingProjectionReview> {
        if destination == [0; 32] {
            return Err(StageError::Denied);
        }
        self.verify(ctx, ledger, binding, closed, journal, receipt, |b| {
            source_current(b, destination)
        })?;
        let expires = Timestamp::now()
            .checked_add(jiff::SignedDuration::from_secs(90))
            .map_err(|_| StageError::Invalid)?;
        let digest = *ContentDigest::of(
            &serde_json::to_vec(&(
                "harw.training.projection-review.v1",
                (&binding.tenant, &binding.workspace, &binding.session),
                binding.subject,
                binding.dataset,
                binding.source_revision,
                binding.generation,
                binding.registry,
                binding.recipient,
                binding.review_receipt,
                (&receipt.id, receipt.digest, receipt.events),
                destination,
                revision,
                expires,
                ItemId::new().as_str(),
            ))
            .map_err(|_| StageError::Invalid)?,
        )
        .as_bytes();
        let review = Review::begin_kind(
            ctx,
            Scope {
                binding: digest,
                tenant: binding.tenant.clone(),
                workspace: binding.workspace.clone(),
                session: binding.session.clone(),
                revision,
                expires,
            },
            expected_root,
            "workbench.training-export.v1",
        )
        .ok_or(StageError::Denied)?;
        Ok(TrainingProjectionReview {
            review,
            binding: binding.clone(),
            id: receipt.id.clone(),
            material: receipt.digest,
            events: receipt.events,
            destination,
            digest,
        })
    }
}

impl TrainingProjectionReview {
    /// The presenter shows the exact candidate and destination before approval.
    pub fn scope(&self) -> (&ItemId, [u8; 32], [u8; 32], usize) {
        (self.review.request(), self.digest, self.destination, self.events)
    }

    /// The review is consumed even on a mismatch. Actual ciphertext and source
    /// are checked outside the Workbench lock, again after the approval. This
    /// releases only local ID-free event metadata, never performs an export.
    #[allow(clippy::too_many_arguments)]
    pub fn decide(
        self,
        vault: &TrainingStageVault<'_>,
        ctx: &OpContext,
        ledger: &ConsentLedger,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        journal: &TranscriptStateStore,
        receipt: &StagedTrainingReceipt,
        request: &ItemId,
        digest: [u8; 32],
        destination: [u8; 32],
        decision: ReviewDecision,
        source_current: impl Fn(&ConsentBinding, [u8; 32]) -> bool,
    ) -> Result<ReviewedTrainingMetadata> {
        if self.binding != *binding
            || self.id != receipt.id
            || self.material != receipt.digest
            || self.events != receipt.events
            || self.destination != destination
            || self.digest != digest
        {
            return Err(StageError::Denied);
        }
        vault.verify(ctx, ledger, binding, closed, journal, receipt, |b| {
            source_current(b, destination)
        })?;
        if self.review.decide(ctx, request, digest, decision, |proof| proof.matches(digest))
            != Some(true)
        {
            return Err(StageError::Denied);
        }
        vault.verify(ctx, ledger, binding, closed, journal, receipt, |b| {
            source_current(b, destination)
        })?;
        let candidate = vault.candidate(ctx, ledger, binding, closed, journal, &|b| {
            source_current(b, destination)
        })?;
        if candidate.id != receipt.id || candidate.digest != receipt.digest
            || candidate.events != receipt.events
        {
            return Err(StageError::Denied);
        }
        let mut body: serde_json::Value =
            serde_json::from_slice(candidate.body.expose_secret()).map_err(|_| StageError::Invalid)?;
        let events = body.get_mut("events").ok_or(StageError::Invalid)?.take();
        if events.as_array().map(Vec::len) != Some(receipt.events)
            || !vault.current(ctx,ledger,binding,closed,&|b| source_current(b,destination))
            || ledger.reconcile_closed(binding,closed,journal).is_err()
        {
            return Err(StageError::Denied);
        }
        // Preserve only private commitments. All versions of a session in
        // this dataset remain in the same cohort independently of the turn,
        // renewed consent, or source revision. Do not expose raw session IDs.
        let cohort=*ContentDigest::of(&serde_json::to_vec(&(
            "harw.training.session-cohort.v1",&binding.tenant,&binding.workspace,
            &binding.session,binding.dataset,
        )).map_err(|_|StageError::Invalid)?).as_bytes();
        let record=*ContentDigest::of(&serde_json::to_vec(&(
            "harw.training.corpus-record.v1",&receipt.id,
        )).map_err(|_|StageError::Invalid)?).as_bytes();
        Ok(ReviewedTrainingMetadata {
            destination,events,
            lineage:TrajectoryLineage{dataset:binding.dataset,cohort,record},
        })
    }
}


/// Only observed, ID-free event classes. A successful result is not proof of
/// committed effects, a correct tool choice, or tool authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrajectoryEvent {
    UserMessage,
    AssistantMessage,
    Requested { ordinal: usize, class: ToolClass },
    Completed { ordinal: usize, success: bool },
}

/// One compact sequence and target offsets. No quadratic prefix copies.
/// This is a local supervised next-tool-class dataset candidate, not an
/// executable instruction, network export, or verified optimal policy.
#[derive(Clone,Copy)]
struct TrajectoryLineage {
    dataset:[u8;32],
    cohort:[u8;32],
    record:[u8;32],
}
pub struct ToolTrajectory {
    destination: [u8;32],
    lineage: TrajectoryLineage,
    sequence: Vec<TrajectoryEvent>,
    targets: Vec<(usize,ToolClass)>,
}
pub struct ToolTrajectoryExample<'a> {
    prefix: &'a [TrajectoryEvent],
    target: ToolClass,
}
impl ToolTrajectoryExample<'_> {
    pub fn prefix(&self) -> &[TrajectoryEvent] { self.prefix }
    pub fn target(&self) -> ToolClass { self.target }
}
impl ToolTrajectory {
    pub fn destination(&self) -> [u8;32] { self.destination }
    pub fn len(&self) -> usize { self.targets.len() }
    pub fn is_empty(&self) -> bool { self.targets.is_empty() }
    pub fn example(&self, index: usize) -> Option<ToolTrajectoryExample<'_>> {
        let &(end,target)=self.targets.get(index)?;
        Some(ToolTrajectoryExample{prefix:self.sequence.get(..end)?,target})
    }
}
fn observed_class(value:&str)->Option<ToolClass>{
    Some(match value {
        "read"=>ToolClass::Read, "search"=>ToolClass::Search,
        "edit"=>ToolClass::Edit, "test"=>ToolClass::Test, "plan"=>ToolClass::Plan,
        "delegate"=>ToolClass::Delegate, "other"=>ToolClass::Other, _=>return None,
    })
}
impl ReviewedTrainingMetadata {
    /// Consumes the actual reviewed projection. Validate the entire sequence
    /// first, so an incomplete/reordered malformed tail cannot yield partial
    /// training examples. Each target is the observed next request class and
    /// the feature prefix ends strictly before that request (no future label
    /// leakage). Tool completions may occur out of order.
    pub fn into_tool_trajectory(self) -> Result<ToolTrajectory> {
        const MAX_EVENTS:usize=1024;
        const MAX_CALLS:usize=256;
        let events=self.events.as_array().ok_or(StageError::Invalid)?;
        if self.destination==[0;32] || !(2..=MAX_EVENTS).contains(&events.len()) {
            return Err(StageError::Invalid);
        }
        let mut sequence=Vec::with_capacity(events.len()-1);
        let mut targets=Vec::new();
        let mut completions:Vec<bool>=Vec::new();
        for (i,event) in events.iter().enumerate() {
            let object=event.as_object().ok_or(StageError::Invalid)?;
            let kind=object.get("kind").and_then(serde_json::Value::as_str).ok_or(StageError::Invalid)?;
            let ordinal=|| object.get("ordinal").and_then(serde_json::Value::as_u64)
                .and_then(|n|usize::try_from(n).ok()).ok_or(StageError::Invalid);
            if i==0 && kind!="user_message" || i==events.len()-1 && kind!="terminal" {
                return Err(StageError::Invalid);
            }
            match kind {
                "user_message" if i==0 && object.len()==1 => sequence.push(TrajectoryEvent::UserMessage),
                "assistant_message" if i>0 && object.len()==1 => sequence.push(TrajectoryEvent::AssistantMessage),
                "tool_request" if i>0 && object.len()==3 && completions.len()<MAX_CALLS => {
                    let ordinal=ordinal()?;
                    if ordinal!=completions.len(){return Err(StageError::Invalid);}
                    let class=object.get("class").and_then(serde_json::Value::as_str)
                        .and_then(observed_class).ok_or(StageError::Invalid)?;
                    targets.push((sequence.len(),class));
                    completions.push(false);
                    sequence.push(TrajectoryEvent::Requested{ordinal,class});
                }
                "tool_result" if i>0 && object.len()==3 => {
                    let ordinal=ordinal()?;
                    let done=completions.get_mut(ordinal).ok_or(StageError::Invalid)?;
                    if *done{return Err(StageError::Invalid);}
                    let success=object.get("success").and_then(serde_json::Value::as_bool).ok_or(StageError::Invalid)?;
                    *done=true;
                    sequence.push(TrajectoryEvent::Completed{ordinal,success});
                }
                "terminal" if i==events.len()-1 && object.len()==2
                    && object.get("state").and_then(serde_json::Value::as_str)==Some("completed")
                    && completions.iter().all(|done|*done)=>{},
                _=>return Err(StageError::Invalid),
            }
        }
        Ok(ToolTrajectory{destination:self.destination,lineage:self.lineage,sequence,targets})
    }
}

/// Fixed cohort partition. The observed class is a supervised label only;
/// the split does not prove independence of different sessions or quality.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum TrainingSplit { Train, Validation, Test }

/// Owner-local bounded corpus of already reviewed turns for one exact
/// dataset and destination. The seed is immutable, cohorts are sticky,
/// and private lineage commitments and raw session IDs are never emitted.
/// Durable seed selection, cross-session near-duplicate checks, revocation
/// across snapshots, and training/export remain separate owner duties.
pub struct ToolTrajectoryCorpus {
    dataset:[u8;32],
    destination:[u8;32],
    seed:[u8;32],
    records:HashSet<[u8;32]>,
    rows:Vec<(TrainingSplit,ToolTrajectory)>,
    examples:usize,
}
impl ToolTrajectoryCorpus {
    const MAX_TURNS:usize=256;
    const MAX_EXAMPLES:usize=4096;
    pub fn new(dataset:[u8;32],destination:[u8;32],seed:[u8;32])->Result<Self>{
        if [dataset,destination,seed].contains(&[0;32]){return Err(StageError::Invalid);}
        Ok(Self{dataset,destination,seed,records:HashSet::new(),rows:Vec::new(),examples:0})
    }
    fn partition(&self,cohort:[u8;32])->TrainingSplit{
        let mut bytes=Vec::with_capacity(96);
        bytes.extend_from_slice(b"harw.training.cohort-partition.v1\0");
        bytes.extend(self.seed);
        bytes.extend(cohort);
        match ContentDigest::of(&bytes).as_bytes()[0]{
            0..=204=>TrainingSplit::Train,
            205..=229=>TrainingSplit::Validation,
            _=>TrainingSplit::Test,
        }
    }
    /// Consumes the approved turn, rejects repeated records even if a new
    /// review or cohort assignment is attempted, and checks all limits
    /// before mutation. Zero-label turns are retained as deduplication
    /// records, not invented negative/terminal examples.
    pub fn add(&mut self,trajectory:ToolTrajectory)->Result<TrainingSplit>{
        let lineage=trajectory.lineage;
        if lineage.dataset!=self.dataset || trajectory.destination!=self.destination
            || [lineage.cohort,lineage.record].contains(&[0;32])
            || self.records.contains(&lineage.record){
            return Err(StageError::Denied);
        }
        let count=self.examples.checked_add(trajectory.len()).ok_or(StageError::Invalid)?;
        if self.rows.len()>=Self::MAX_TURNS || count>Self::MAX_EXAMPLES{return Err(StageError::Invalid);}
        let split=self.partition(lineage.cohort);
        self.records.insert(lineage.record);
        self.rows.push((split,trajectory));
        self.examples=count;
        Ok(split)
    }
    fn examples(&self,split:TrainingSplit)->impl Iterator<Item=ToolTrajectoryExample<'_>>+'_{
        self.rows.iter().filter(move |(actual,_)|*actual==split)
            .flat_map(|(_,trajectory)|(0..trajectory.len()).filter_map(move |i|trajectory.example(i)))
    }
    pub fn training_examples(&self)->impl Iterator<Item=ToolTrajectoryExample<'_>>+'_{
        self.examples(TrainingSplit::Train)
    }
    pub fn validation_examples(&self)->impl Iterator<Item=ToolTrajectoryExample<'_>>+'_{
        self.examples(TrainingSplit::Validation)
    }
    pub fn test_examples(&self)->impl Iterator<Item=ToolTrajectoryExample<'_>>+'_{
        self.examples(TrainingSplit::Test)
    }
}

#[cfg(test)]
mod trajectory_tests {
    use super::*;
    fn lineage()->TrajectoryLineage{
        TrajectoryLineage{dataset:[7;32],cohort:[5;32],record:[3;32]}
    }
    #[test]
    fn supervised_examples_never_see_future_events_or_infer_unobserved_labels() {
        let input=ReviewedTrainingMetadata{
            destination:[9;32],
            lineage:lineage(),
            events:serde_json::json!([
                {"kind":"user_message"},
                {"kind":"tool_request","ordinal":0,"class":"read"},
                {"kind":"tool_request","ordinal":1,"class":"search"},
                {"kind":"tool_result","ordinal":1,"success":false},
                {"kind":"tool_result","ordinal":0,"success":true},
                {"kind":"assistant_message"},
                {"kind":"tool_request","ordinal":2,"class":"plan"},
                {"kind":"tool_result","ordinal":2,"success":true},
                {"kind":"terminal","state":"completed"}
            ])
        };
        let trajectory=input.into_tool_trajectory().unwrap();
        assert_eq!(trajectory.destination(),[9;32]);
        assert_eq!(trajectory.len(),3);
        assert_eq!(trajectory.example(0).unwrap().prefix(),&[TrajectoryEvent::UserMessage]);
        assert_eq!(trajectory.example(0).unwrap().target(),ToolClass::Read);
        assert_eq!(trajectory.example(1).unwrap().prefix(),&[TrajectoryEvent::UserMessage,TrajectoryEvent::Requested{ordinal:0,class:ToolClass::Read}]);
        assert_eq!(trajectory.example(1).unwrap().target(),ToolClass::Search);
        let last=trajectory.example(2).unwrap();
        assert_eq!(last.target(),ToolClass::Plan);
        assert_eq!(last.prefix().len(),6);
        assert!(last.prefix().contains(&TrajectoryEvent::Completed{ordinal:1,success:false}));
        assert!(trajectory.example(3).is_none());
    }
    #[test]
    fn corpus_keeps_cohorts_together_and_rejects_duplicate_or_foreign_turns() {
        let make=|cohort:u8,turn:u8,dataset:u8,destination:u8| ToolTrajectory{
            destination:[destination;32],
            lineage:TrajectoryLineage{dataset:[dataset;32],cohort:[cohort;32],record:[turn;32]},
            sequence:vec![TrajectoryEvent::UserMessage],
            targets:vec![(1,ToolClass::Read)],
        };
        let mut corpus=ToolTrajectoryCorpus::new([7;32],[9;32],[1;32]).unwrap();
        let a=corpus.add(make(2,3,7,9)).unwrap();
        assert_eq!(a,corpus.add(make(2,4,7,9)).unwrap(),"same session must stay in the same split");
        assert!(corpus.add(make(5,3,7,9)).is_err(),"replayed record even with changed cohort");
        assert!(corpus.add(make(5,6,8,9)).is_err(),"foreign dataset");
        assert!(corpus.add(make(5,6,7,8)).is_err(),"foreign recipient");
        for i in 10..110 { corpus.add(make(i,i,7,9)).unwrap(); }
        let count=corpus.training_examples().count()+corpus.validation_examples().count()+corpus.test_examples().count();
        assert_eq!(count,102);
        assert!(corpus.training_examples().count()>0 && corpus.validation_examples().count()>0 && corpus.test_examples().count()>0);
        let mut other=ToolTrajectoryCorpus::new([7;32],[9;32],[1;32]).unwrap();
        assert_eq!(a,other.add(make(2,4,7,9)).unwrap(),"same frozen seed is reproducible");
        assert!(ToolTrajectoryCorpus::new([7;32],[9;32],[0;32]).is_err());
    }
    #[test]
    fn corpus_limits_are_atomic_and_do_not_create_partial_rows() {
        let make=|turn:u16,labels:usize| {
            let mut record=[0;32];record[..2].copy_from_slice(&turn.to_be_bytes());
            ToolTrajectory{destination:[9;32],lineage:TrajectoryLineage{dataset:[7;32],cohort:[5;32],record},
                sequence:vec![TrajectoryEvent::UserMessage],targets:vec![(1,ToolClass::Read);labels]}
        };
        let mut corpus=ToolTrajectoryCorpus::new([7;32],[9;32],[1;32]).unwrap();
        for i in 1..=16 { corpus.add(make(i,256)).unwrap(); }
        assert!(corpus.add(make(17,1)).is_err());
        assert_eq!(corpus.training_examples().count()+corpus.validation_examples().count()+corpus.test_examples().count(),4096);
        for i in 17..=256 { corpus.add(make(i,0)).unwrap(); }
        assert!(corpus.add(make(257,0)).is_err());
        assert_eq!(corpus.rows.len(),256);
        assert_eq!(corpus.records.len(),256);
    }
    #[test]
    fn malformed_or_unsupported_trajectories_never_produce_training_rows() {
        for events in [
            serde_json::json!([{"kind":"user_message","text":"do not accept"}]),
            serde_json::json!([{"kind":"user_message"},{"kind":"tool_request","ordinal":1,"class":"read"},{"kind":"terminal","state":"completed"}]),
            serde_json::json!([{"kind":"user_message"},{"kind":"tool_request","ordinal":0,"class":"unknown"},{"kind":"terminal","state":"completed"}]),
            serde_json::json!([{"kind":"user_message"},{"kind":"tool_request","ordinal":0,"class":"read"},{"kind":"terminal","state":"completed"}]),
            serde_json::json!([{"kind":"user_message"},{"kind":"tool_result","ordinal":0,"success":true},{"kind":"terminal","state":"completed"}]),
            serde_json::json!([{"kind":"user_message"},{"kind":"terminal","state":"completed"},{"kind":"assistant_message"}]),
            serde_json::json!([{"kind":"user_message"},{"kind":"terminal","state":"failed"}]),
        ] {
            assert!(ReviewedTrainingMetadata{destination:[9;32],lineage:lineage(),events}.into_tool_trajectory().is_err());
        }
        let no_tools=ReviewedTrainingMetadata{destination:[9;32],lineage:lineage(),events:serde_json::json!([{"kind":"user_message"},{"kind":"assistant_message"},{"kind":"terminal","state":"completed"}])}.into_tool_trajectory().unwrap();
        assert_eq!(no_tools.len(),0);
    }
}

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
use std::collections::HashMap;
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
        Ok(ReviewedTrainingMetadata { destination, events })
    }
}

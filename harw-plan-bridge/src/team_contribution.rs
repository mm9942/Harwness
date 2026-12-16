//! Same-owner, same-coordinator peer contributions over explicitly shared evidence.
//!
//! The application supplies ordered owner/peer admission and an isolated
//! artifact reader. The ledger holds only typed scope, reservation and evidence
//! receipts. The first contribution kind verifies one artifact's current bytes
//! and does not invoke a model, a generic tool, or a peer's private history.

use std::{
    num::{NonZeroU32, NonZeroU64},
    path::Path,
};

use harw_job_store::{RecordStore, StoreError};
use harw_macros::HarwError;
use harw_plan::{PlanId, RevisionId, TaskId};
use harw_protocol::uia::{AssistantInstanceRef, AssistantScope};
use harw_types::{Clock, ContentDigest};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;
const LEDGERS: &str = "contributions";
const MAX_ENTRIES: usize = 256;
const MAX_LEDGER_BYTES: usize = 1024 * 1024;
pub const MAX_ARTIFACT_BYTES: u32 = 256 * 1024;
pub const MAX_TEAM_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, HarwError)]
pub enum TeamError {
    #[from]
    Storage(StoreError),
    #[from]
    Codec(serde_json::Error),
    #[msg("team authority or grant is unavailable")]
    Denied,
    #[msg("team approval or contribution conflicts with its recorded input")]
    Conflict,
    #[msg("contribution already admitted, check the exact receipt")]
    AlreadyStarted,
    #[msg("team reservation exceeds the remaining budget")]
    Budget,
    #[msg("team ledger is invalid")]
    InvalidLedger,
    #[msg("approved shared evidence is unavailable")]
    Evidence,
}

/// The exact live catalog version of each independently named assistant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamPeer {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
}

/// Approved operation is verification of one shared content digest.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedArtifact {
    pub digest: ContentDigest,
    pub max_bytes: NonZeroU32,
}

/// Locally authenticated owner approval for one directed role and plan revision.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerReadGrant {
    pub team_id: String,
    pub project: String,
    pub plan_id: PlanId,
    pub plan_revision: RevisionId,
    pub step: TaskId,
    pub contribution_revision: NonZeroU64,
    pub occurrence: NonZeroU64,
    pub issuer: TeamPeer,
    pub recipient: TeamPeer,
    pub artifact: ApprovedArtifact,
    pub revision: NonZeroU64,
    pub expires_at: Timestamp,
    pub team_bytes: NonZeroU64,
    pub revoked: bool,
}

/// One logical contribution; reusing the selector with different data conflicts.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionRequest {
    pub team_id: String,
    pub project: String,
    pub plan_id: PlanId,
    pub plan_revision: RevisionId,
    pub step: TaskId,
    pub contribution_revision: NonZeroU64,
    pub occurrence: NonZeroU64,
    pub issuer: TeamPeer,
    pub recipient: TeamPeer,
    pub grant_revision: NonZeroU64,
    pub artifact: ApprovedArtifact,
}

/// Trusted reader's verified outcome. No content is returned or persisted.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRead {
    pub digest: ContentDigest,
    pub bytes: u32,
}

pub trait ApprovedArtifactReader {
    fn verify(&self, evidence: &ApprovedArtifact) -> TeamResult<ArtifactRead>;
}

/// Composition authenticates principals, holds the current catalog/plan and
/// owner/peer policies through the operation, and supplies trusted time.
/// Serializing a TeamPeer never authenticates the requester.
pub trait TeamAuthority {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T>;

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T>;
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContributionStatus {
    /// The owner stopped this exact request before any read was reserved.
    CancelledBeforeDispatch,
    /// A crash or interrupted caller may leave this operation unresolved.
    Pending,
    Verified {
        evidence: ArtifactRead,
    },
    Failed,
}

/// Receipt for the exact contribution. Pending remains charged. Replaying a
/// receipt never dispatches a verification, including after cancellation.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionReceipt {
    pub request: ContributionRequest,
    pub intent: ContentDigest,
    /// Zero only for a request cancelled before admission. Existing admitted
    /// requests retain their original positive reservation on disk.
    pub reserved_bytes: u32,
    pub status: ContributionStatus,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    team_id: String,
    owner: AssistantScope,
    project: String,
    plan_id: PlanId,
    plan_revision: RevisionId,
    team_bytes: NonZeroU64,
    grants: Vec<PeerReadGrant>,
    entries: Vec<ContributionReceipt>,
}

/// Single-coordinator durable ledger under a trusted private directory.
pub struct TeamContributionStore {
    store: RecordStore<()>,
}

impl TeamContributionStore {
    /// The caller creates and pins a private per-profile directory before mount.
    pub fn open(path: &Path) -> TeamResult<Self> {
        Ok(Self {
            store: RecordStore::create_ambient(path)?,
        })
    }

    /// Open an existing private ledger tree without initializing storage.
    pub fn open_existing(path: &Path) -> TeamResult<Self> {
        let store = RecordStore::open_existing_ambient(path)?.ok_or(TeamError::Denied)?;
        Ok(Self { store })
    }

    /// Create, revise or revoke the exact owner's grant with a revision CAS.
    pub fn replace_grant(
        &self,
        authority: &impl TeamAuthority,
        expected: Option<NonZeroU64>,
        grant: &PeerReadGrant,
    ) -> TeamResult<()> {
        check_grant(grant)?;
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        authority.with_current_owner(grant, |clock| {
            // A revocation must still be recordable after the old grant expires.
            let commit_allowed = || {
                if grant.revoked {
                    Ok(())
                } else {
                    check_deadline(clock, grant.expires_at)
                }
            };
            commit_allowed()?;
            let _lock = self.store.lock(&selector)?;
            let mut ledger = self.read_ledger(&selector)?.unwrap_or_else(|| Ledger {
                version: VERSION,
                team_id: grant.team_id.clone(),
                owner: grant.issuer.instance.key.scope.clone(),
                project: grant.project.clone(),
                plan_id: grant.plan_id.clone(),
                plan_revision: grant.plan_revision,
                team_bytes: grant.team_bytes,
                grants: Vec::new(),
                entries: Vec::new(),
            });
            if ledger.project != grant.project
                || ledger.plan_id != grant.plan_id
                || ledger.plan_revision > grant.plan_revision
                || ledger.team_bytes != grant.team_bytes
            {
                return Err(TeamError::Conflict);
            }
            if ledger.plan_revision < grant.plan_revision {
                ledger.plan_revision = grant.plan_revision;
                ledger.grants.clear();
            }
            let prior = ledger.grants.iter_mut().find(|row| same_slot(row, grant));
            if prior.as_ref().map(|row| row.revision) != expected
                || expected.map_or(Some(1), |r| r.get().checked_add(1))
                    != Some(grant.revision.get())
                || prior.as_ref().is_some_and(|row| {
                    row.issuer.instance.key != grant.issuer.instance.key
                        || row.recipient.instance.key != grant.recipient.instance.key
                })
            {
                return Err(TeamError::Conflict);
            }
            if let Some(prior) = prior {
                *prior = grant.clone();
            } else {
                if ledger.grants.len() == MAX_ENTRIES {
                    return Err(TeamError::Budget);
                }
                ledger.grants.push(grant.clone());
            }
            self.write_ledger_checked(&selector, &ledger, commit_allowed)
        })
    }

    /// Read the exact approved descriptor while holding the grant lock.
    /// For an external commit, use [`Self::with_approved_artifact_checked`]
    /// to recheck the same deadline at the point of publication.
    pub fn with_approved_artifact<T>(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        publish: impl FnOnce(&ApprovedArtifact) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.with_approved_artifact_checked(authority, grant, |artifact, _| publish(artifact))
    }

    /// The grant lock excludes concurrent replacement. Time can still pass
    /// while preparing the artifact, so check the supplied predicate again
    /// immediately before publishing it. A late reply is withheld too.
    pub fn with_approved_artifact_checked<T>(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        publish: impl FnOnce(&ApprovedArtifact, &dyn Fn() -> bool) -> TeamResult<T>,
    ) -> TeamResult<T> {
        check_grant(grant)?;
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        authority.with_current_owner(grant, |clock| {
            let _lock = self.store.lock(&selector)?;
            let ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
            if !ledger.grants.contains(grant) || grant.revoked {
                return Err(TeamError::Denied);
            }
            let current = || clock.now() < grant.expires_at;
            check_deadline(clock, grant.expires_at)?;
            let result = publish(&grant.artifact, &current)?;
            check_deadline(clock, grant.expires_at)?;
            Ok(result)
        })
    }

    /// Cancel one exact, unstarted contribution under the original owner's
    /// current authority. The cancellation competes for the same lock as
    /// reservation and never replaces an existing attempt or releases its budget.
    pub fn cancel_before_dispatch(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        request: &ContributionRequest,
    ) -> TeamResult<ContributionReceipt> {
        check_grant(grant)?;
        check_request(request)?;
        if !matches_approval(grant, request) {
            return Err(TeamError::Denied);
        }
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        authority.with_current_owner(grant, |clock| {
            let _lock = self.store.lock(&selector)?;
            let mut ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
            let still_current = || {
                if grant.revoked {
                    return Err(TeamError::Denied);
                }
                check_deadline(clock, grant.expires_at)
            };
            still_current()?;
            if !ledger.grants.contains(grant) {
                return Err(TeamError::Denied);
            }
            if let Some(row) = matching_receipt(&ledger, request)? {
                return match row.status {
                    ContributionStatus::CancelledBeforeDispatch => {
                        still_current()?;
                        Ok(row.clone())
                    }
                    ContributionStatus::Pending
                    | ContributionStatus::Verified { .. }
                    | ContributionStatus::Failed => Err(TeamError::AlreadyStarted),
                };
            }
            if ledger.entries.len() >= MAX_ENTRIES {
                return Err(TeamError::Budget);
            }
            let receipt = ContributionReceipt {
                request: request.clone(),
                intent: intent_commitment(request)?,
                reserved_bytes: 0,
                status: ContributionStatus::CancelledBeforeDispatch,
            };
            ledger.entries.push(receipt.clone());
            // Recheck the deadline after syncing the temporary file, before rename.
            self.write_ledger_checked(&selector, &ledger, still_current)?;
            still_current()?;
            Ok(receipt)
        })
    }

    /// Reserve, execute one bounded read through the authenticated peer and
    /// persist its receipt before exposing it. An already observed input
    /// returns its original status without invoking the reader again. Expiry
    /// between reservation and the final rename leaves Pending charged.
    pub fn execute(
        &self,
        authority: &impl TeamAuthority,
        reader: &impl ApprovedArtifactReader,
        request: &ContributionRequest,
    ) -> TeamResult<ContributionReceipt> {
        self.with_ledger(
            authority,
            request,
            true,
            |selector, mut ledger, expires_at, clock| {
                if let Some(receipt) = matching_receipt(&ledger, request)? {
                    return Ok(receipt.clone());
                }
                let reserved_bytes = request.artifact.max_bytes.get();
                let next_total = reserved(&ledger.entries)?
                    .checked_add(u64::from(reserved_bytes))
                    .ok_or(TeamError::Budget)?;
                if ledger.entries.len() >= MAX_ENTRIES || next_total > ledger.team_bytes.get() {
                    return Err(TeamError::Budget);
                }
                let mut receipt = ContributionReceipt {
                    request: request.clone(),
                    intent: intent_commitment(request)?,
                    reserved_bytes,
                    status: ContributionStatus::Pending,
                };
                ledger.entries.push(receipt.clone());
                // Authority and ledger locks pin the exact grant through this
                // call. Its deadline can still pass while either sync blocks.
                let current = || check_deadline(clock, expires_at);
                self.write_ledger_checked(selector, &ledger, current)?;
                current()?;
                receipt.status = match reader.verify(&request.artifact) {
                    Ok(evidence)
                        if evidence.digest == request.artifact.digest
                            && evidence.bytes <= request.artifact.max_bytes.get() =>
                    {
                        ContributionStatus::Verified { evidence }
                    }
                    _ => ContributionStatus::Failed,
                };
                current()?;
                *ledger.entries.last_mut().ok_or(TeamError::InvalidLedger)? = receipt.clone();
                self.write_ledger_checked(selector, &ledger, current)?;
                Ok(receipt)
            },
        )
    }

    /// Observe the exact current authorized input without dispatching it.
    pub fn receipt(
        &self,
        authority: &impl TeamAuthority,
        request: &ContributionRequest,
    ) -> TeamResult<Option<ContributionReceipt>> {
        // The atomic snapshot orders this read against a concurrent grant
        // replacement. An existing Pending entry can be observed while its
        // writer is still running, without creating or acquiring a write lock.
        self.with_ledger(authority, request, false, |_, ledger, _, _| {
            Ok(matching_receipt(&ledger, request)?.cloned())
        })
    }

    fn with_ledger<T>(
        &self,
        authority: &impl TeamAuthority,
        request: &ContributionRequest,
        mutating: bool,
        operation: impl FnOnce(&str, Ledger, Timestamp, &dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        check_request(request)?;
        let selector = ledger_selector(&request.issuer.instance.key.scope, &request.team_id)?;
        authority.with_current_peer(request, |clock| {
            let _lock = mutating.then(|| self.store.lock(&selector)).transpose()?;
            let ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
            let grant = ledger
                .grants
                .iter()
                .find(|grant| matches_approval(grant, request))
                .ok_or(TeamError::Denied)?;
            if grant.revoked {
                return Err(TeamError::Denied);
            }
            let expires_at = grant.expires_at;
            check_deadline(clock, expires_at)?;
            let result = operation(&selector, ledger, expires_at, clock)?;
            // A delayed acknowledgement, replay or read-only lookup must
            // not expose a receipt beyond the grant's disclosure window.
            check_deadline(clock, expires_at)?;
            Ok(result)
        })
    }

    fn read_ledger(&self, selector: &str) -> TeamResult<Option<Ledger>> {
        let Some(bytes) = self.store.read_sidecar(LEDGERS, selector)? else {
            return Ok(None);
        };
        if bytes.len() > MAX_LEDGER_BYTES {
            return Err(TeamError::InvalidLedger);
        }
        let ledger: Ledger = serde_json::from_slice(&bytes)?;
        if ledger.version != VERSION
            || ledger.entries.len() > MAX_ENTRIES
            || ledger.grants.len() > MAX_ENTRIES
            || ledger_selector(&ledger.owner, &ledger.team_id)? != selector
            || reserved(&ledger.entries)? > ledger.team_bytes.get()
        {
            return Err(TeamError::InvalidLedger);
        }
        for (index, grant) in ledger.grants.iter().enumerate() {
            check_grant(grant)?;
            if grant.team_id != ledger.team_id
                || grant.project != ledger.project
                || grant.plan_id != ledger.plan_id
                || grant.plan_revision != ledger.plan_revision
                || grant.issuer.instance.key.scope != ledger.owner
                || grant.team_bytes != ledger.team_bytes
                || ledger.grants[..index]
                    .iter()
                    .any(|prior| same_slot(prior, grant))
            {
                return Err(TeamError::InvalidLedger);
            }
        }
        for (index, row) in ledger.entries.iter().enumerate() {
            let request = &row.request;
            if check_request(request).is_err()
                || request.team_id != ledger.team_id
                || request.project != ledger.project
                || request.plan_id != ledger.plan_id
                || request.plan_revision > ledger.plan_revision
                || request.issuer.instance.key.scope != ledger.owner
                || row.intent != intent_commitment(request)?
                || ledger.entries[..index]
                    .iter()
                    .any(|prior| entry_matches(&prior.request, request))
            {
                return Err(TeamError::InvalidLedger);
            }
        }
        Ok(Some(ledger))
    }

    #[cfg(test)]
    fn write_ledger(&self, selector: &str, ledger: &Ledger) -> TeamResult<()> {
        self.write_ledger_checked(selector, ledger, || Ok(()))
    }

    fn write_ledger_checked(
        &self,
        selector: &str,
        ledger: &Ledger,
        commit_ok: impl FnOnce() -> TeamResult<()>,
    ) -> TeamResult<()> {
        let bytes = serde_json::to_vec(ledger)?;
        if bytes.len() > MAX_LEDGER_BYTES {
            return Err(TeamError::Budget);
        }
        self.store
            .write_sidecar_checked(LEDGERS, selector, &bytes, commit_ok)
    }
}

fn check_deadline(clock: &dyn Clock, expires_at: Timestamp) -> TeamResult<()> {
    if clock.now() >= expires_at {
        return Err(TeamError::Denied);
    }
    Ok(())
}

fn check_grant(grant: &PeerReadGrant) -> TeamResult<()> {
    check_pair(&grant.issuer, &grant.recipient)?;
    if PlanId::parse(grant.plan_id.as_str()).is_err()
        || !label(&grant.team_id)
        || !label(&grant.project)
        || !label(grant.step.as_str())
        || grant.artifact.digest.as_bytes() == &[0; 32]
        || grant.artifact.max_bytes.get() > MAX_ARTIFACT_BYTES
        || u64::from(grant.artifact.max_bytes.get()) > grant.team_bytes.get()
        || grant.team_bytes.get() > MAX_TEAM_BYTES
    {
        return Err(TeamError::Denied);
    }
    Ok(())
}

fn check_request(request: &ContributionRequest) -> TeamResult<()> {
    check_pair(&request.issuer, &request.recipient)?;
    if !label(&request.team_id)
        || !label(&request.project)
        || !label(request.step.as_str())
        || PlanId::parse(request.plan_id.as_str()).is_err()
        || request.artifact.digest.as_bytes() == &[0; 32]
        || request.artifact.max_bytes.get() > MAX_ARTIFACT_BYTES
    {
        return Err(TeamError::Denied);
    }
    Ok(())
}

fn check_pair(issuer: &TeamPeer, recipient: &TeamPeer) -> TeamResult<()> {
    let (a, b) = (&issuer.instance, &recipient.instance);
    if a.validate().is_err()
        || b.validate().is_err()
        || a.key.scope != b.key.scope
        || a.key.instance_id == b.key.instance_id
        || a.coordinator != b.coordinator
    {
        return Err(TeamError::Denied);
    }
    Ok(())
}

fn matches_approval(grant: &PeerReadGrant, request: &ContributionRequest) -> bool {
    grant.team_id == request.team_id
        && grant.step == request.step
        && grant.contribution_revision == request.contribution_revision
        && grant.occurrence == request.occurrence
        && grant.project == request.project
        && grant.plan_id == request.plan_id
        && grant.plan_revision == request.plan_revision
        && grant.issuer == request.issuer
        && grant.recipient == request.recipient
        && grant.revision == request.grant_revision
        && grant.artifact.digest == request.artifact.digest
        && request.artifact.max_bytes <= grant.artifact.max_bytes
}

fn same_slot(a: &PeerReadGrant, b: &PeerReadGrant) -> bool {
    a.step == b.step
        && a.contribution_revision == b.contribution_revision
        && a.occurrence == b.occurrence
}

fn label(input: &str) -> bool {
    !input.is_empty()
        && input.len() <= 96
        && input
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
}

fn ledger_selector(scope: &AssistantScope, team: &str) -> TeamResult<String> {
    if !label(team) {
        return Err(TeamError::Denied);
    }
    Ok(ContentDigest::of(&serde_json::to_vec(&("harw.team.ledger/v1", scope, team))?).to_string())
}

fn intent_commitment(request: &ContributionRequest) -> TeamResult<ContentDigest> {
    Ok(ContentDigest::of(&serde_json::to_vec(&(
        "harw.team.verify-artifact/v1",
        request,
    ))?))
}

fn matching_receipt<'a>(
    ledger: &'a Ledger,
    request: &ContributionRequest,
) -> TeamResult<Option<&'a ContributionReceipt>> {
    let receipt = ledger
        .entries
        .iter()
        .find(|row| entry_matches(&row.request, request));
    if let Some(row) = receipt
        && (row.request != *request || row.intent != intent_commitment(request)?)
    {
        return Err(TeamError::Conflict);
    }
    Ok(receipt)
}

fn entry_matches(a: &ContributionRequest, b: &ContributionRequest) -> bool {
    a.plan_revision == b.plan_revision
        && a.step == b.step
        && a.contribution_revision == b.contribution_revision
        && a.occurrence == b.occurrence
}

fn reserved(entries: &[ContributionReceipt]) -> TeamResult<u64> {
    entries.iter().try_fold(0_u64, |total, row| {
        let expected = match row.status {
            ContributionStatus::CancelledBeforeDispatch => 0,
            _ => row.request.artifact.max_bytes.get(),
        };
        if row.reserved_bytes != expected {
            return Err(TeamError::InvalidLedger);
        }
        let charge = match row.status {
            ContributionStatus::CancelledBeforeDispatch => 0,
            ContributionStatus::Verified { evidence }
                if evidence.digest == row.request.artifact.digest
                    && evidence.bytes <= row.reserved_bytes =>
            {
                evidence.bytes
            }
            ContributionStatus::Verified { .. } => return Err(TeamError::InvalidLedger),
            // Until an exact read is verified, any part of the allowance may
            // already have been consumed. Keep it charged across restart.
            ContributionStatus::Pending | ContributionStatus::Failed => row.reserved_bytes,
        };
        total
            .checked_add(u64::from(charge))
            .ok_or(TeamError::InvalidLedger)
    })
}

#[cfg(test)]
mod tests;

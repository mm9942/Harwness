//! Owner-managed enrollment for reusable, sealed ChildInfo endpoints.
//!
//! The locators are deliberately absent. Changing an address cannot replace a
//! key or clear a withdrawal. The independent issuer still signs each endpoint
//! credential. The local operator approves a pair and its work context.
//! Direct, one-time commissioned channels use their own live lease protocol.

use std::num::NonZeroU64;

use harw_protocol::e2ee::{
    child_info::{SEALED_CHILD_INFO_CHANNEL, SEALED_CHILD_INFO_OPERATION},
    context::{ControlFence, SealedControlContext},
    credential::EndpointRole,
};

use super::super::{EndpointUse, VerifiedEndpointCredential};
use super::*;

pub(super) const ARCHIVE: &str = "authorizations.v1";
pub(super) const HEAD: &str = "approval-head.v1";
pub(super) const MAX_ARCHIVE: u64 = 256 * 1024;
pub(super) const MAX_HEAD: u64 = 512;
const INTENT: &str = "initializing.v1";
const RETAIN: usize = 64;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    subject: ContentDigest,
    transport: [u8; 32],
    credential: ContentDigest,
    enrollment: u64,
    signing: u64,
    signing_key: ContentDigest,
    recipient: u64,
    recipient_key: ContentDigest,
}

impl Endpoint {
    fn new(proof: &VerifiedEndpointCredential<'_>) -> Self {
        let cert = proof.credential();
        Self {
            subject: ContentDigest::of(cert.logical_id.as_bytes()),
            transport: cert.transport_fingerprint,
            credential: proof.digest,
            enrollment: cert.enrollment_revision,
            signing: cert.signing_version,
            signing_key: ContentDigest::of(&cert.signing_public_key),
            recipient: cert.recipient_version,
            recipient_key: ContentDigest::of(&cert.recipient_public_key),
        }
    }

    fn advances(&self, prior: &Self) -> bool {
        if self.subject != prior.subject {
            // Do not transplant one actor's signing or decryption keys
            // under a new logical identity.
            return self.signing_key != prior.signing_key
                && self.recipient_key != prior.recipient_key;
        }
        self == prior
            || (self.enrollment > prior.enrollment
                && self.credential != prior.credential
                && advances(
                    self.signing,
                    self.signing_key,
                    prior.signing,
                    prior.signing_key,
                )
                && advances(
                    self.recipient,
                    self.recipient_key,
                    prior.recipient,
                    prior.recipient_key,
                ))
    }

    fn replaces_revoked(&self, prior: &Self) -> bool {
        self.credential != prior.credential
            && self.signing_key != prior.signing_key
            && self.recipient_key != prior.recipient_key
    }
}

fn advances(version: u64, key: ContentDigest, prior: u64, old: ContentDigest) -> bool {
    (version == prior && key == old) || (version > prior && key != old)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    namespace: ContentDigest,
    storage: ContentDigest,
    issuer: ContentDigest,
    issuer_version: u64,
    sender: Endpoint,
    recipient: Endpoint,
    context: ContentDigest,
    owner_epoch: u64,
    grant: u64,
    policy: u64,
    work: ContentDigest,
    attempt: u32,
    not_before_ms: u64,
    not_after_ms: u64,
}

/// Created only from two live issuer-verified credentials.
pub struct EndpointApproval(Pair);

impl EndpointApproval {
    /// This does not grant delivery. A live lease and transport proof are
    /// independent requirements at the sender and recipient.
    pub fn from_verified(
        context: &SealedControlContext<'_>,
        sender: &VerifiedEndpointCredential<'_>,
        recipient: &VerifiedEndpointCredential<'_>,
        journal: &Path,
        floor: &Path,
        now_ms: u64,
    ) -> Result<Self, Error> {
        let ControlFence::Work {
            work_id,
            attempt,
            owner_epoch,
        } = context.fence
        else {
            return Err(Error::NotAdmitted);
        };
        let source = sender.credential();
        let target = recipient.credential();
        let not_before_ms = source.not_before_ms.max(target.not_before_ms);
        let not_after_ms = sender.valid_until_ms().min(recipient.valid_until_ms());
        let matches_epoch = |role: &EndpointRole| match role {
            EndpointRole::Owner { epoch } => *epoch == owner_epoch.get(),
            EndpointRole::Runtime {
                owner_epoch: epoch, ..
            } => *epoch == owner_epoch.get(),
            _ => false,
        };
        if context.plane != SealedControlPlane::AgentInternal
            || context.channel != SEALED_CHILD_INFO_CHANNEL
            || context.operation != SEALED_CHILD_INFO_OPERATION
            || sender.purpose != EndpointUse::SealedControl
            || recipient.purpose != EndpointUse::SealedControl
            || !matches!(&source.role, EndpointRole::Runtime { .. })
            || sender.issuer_key != recipient.issuer_key
            || source.issuer != target.issuer
            || source.issuer_version != target.issuer_version
            || source.logical_id == target.logical_id
            || source.transport_fingerprint == target.transport_fingerprint
            || source.recipient_public_key == target.recipient_public_key
            || source.signing_public_key == target.signing_public_key
            || context.sender_credential != sender.digest
            || context.recipient_credential != recipient.digest
            || u64::from(context.sender_signing_version.get()) != source.signing_version
            || u64::from(context.recipient_kem_version.get()) != target.recipient_version
            || now_ms < not_before_ms
            || now_ms >= not_after_ms
            || [source, target].into_iter().any(|cert| {
                cert.deployment != context.deployment
                    || cert.tenant != context.tenant
                    || cert.plane != context.plane
                    || cert.policy_revision != context.policy_revision.get()
                    || !matches_epoch(&cert.role)
            })
        {
            return Err(Error::NotAdmitted);
        }
        let work = match &target.role {
            EndpointRole::Owner { .. } => &source.role,
            other => other,
        };
        if !matches!(work, EndpointRole::Runtime {work_id: current, attempt: active, ..}
            if current == work_id && *active == attempt.get())
        {
            return Err(Error::NotAdmitted);
        }
        let namespace = ContentDigest::of(
            &serde_json::to_vec(&(
                "harw.child-info.endpoint-approval/v1",
                &source.issuer,
                context.deployment,
                context.tenant,
                context.workspace,
            ))
            .map_err(|_| Error::Storage)?,
        );
        let paths = separate_paths(journal, floor)?;
        let storage = ContentDigest::of(&encode(&(
            ContentDigest::of(paths.0.as_os_str().as_encoded_bytes()),
            ContentDigest::of(paths.1.as_os_str().as_encoded_bytes()),
        ))?);
        let pair = Pair {
            storage,
            namespace,
            issuer: sender.issuer_key,
            issuer_version: source.issuer_version,
            sender: Endpoint::new(sender),
            recipient: Endpoint::new(recipient),
            context: context.commitment().map_err(|_| Error::NotAdmitted)?,
            owner_epoch: owner_epoch.get(),
            grant: context.grant_revision.get(),
            policy: context.policy_revision.get(),
            work: ContentDigest::of(work_id.as_bytes()),
            attempt: attempt.get(),
            not_before_ms,
            not_after_ms,
        };
        if !pair.separate_keys() {
            return Err(Error::NotAdmitted);
        }
        Ok(Self(pair))
    }
}

impl Pair {
    fn separate_keys(&self) -> bool {
        let identities = [
            self.issuer,
            self.sender.signing_key,
            self.recipient.signing_key,
        ];
        identities.iter().all(|key| {
            key.as_bytes() != &self.sender.transport && key.as_bytes() != &self.recipient.transport
        }) && identities.into_iter().collect::<BTreeSet<_>>().len() == identities.len()
    }

    fn current(&self, now: u64) -> bool {
        now >= self.not_before_ms && now < self.not_after_ms
    }

    /// The recipient's encryption key moves forward for the same work, with
    /// its own credential, context and storage. Both endpoints, the recipient's
    /// signing key, the issuer and the policy stay the same.
    fn replaces_recipient_key(&self, prior: &Self) -> bool {
        self.namespace == prior.namespace
            && self.issuer == prior.issuer
            && self.issuer_version == prior.issuer_version
            && self.policy == prior.policy
            && self.work == prior.work
            && self.attempt == prior.attempt
            && self.owner_epoch >= prior.owner_epoch
            && self.grant >= prior.grant
            && self.context != prior.context
            && self.storage != prior.storage
            && self.sender.subject == prior.sender.subject
            && self.sender.transport == prior.sender.transport
            && self.recipient.subject == prior.recipient.subject
            && self.recipient.transport == prior.recipient.transport
            && self.recipient.signing == prior.recipient.signing
            && self.recipient.signing_key == prior.recipient.signing_key
            && self.recipient.enrollment > prior.recipient.enrollment
            && self.recipient.credential != prior.recipient.credential
            && self.recipient.recipient > prior.recipient.recipient
            && self.recipient.recipient_key != prior.recipient.recipient_key
    }

    /// Under one lease only the key that opens messages may change, and the
    /// approved time is never extended. An operator who needs more time needs
    /// a new lease.
    fn replaces_only_recipient_key(&self, prior: &Self) -> bool {
        self.replaces_recipient_key(prior)
            && self.grant == prior.grant
            && self.owner_epoch == prior.owner_epoch
            && self.sender == prior.sender
            && self.not_after_ms <= prior.not_after_ms
    }

    fn advances(&self, event: &Event) -> bool {
        let prior = &event.pair;
        let old_keys = [prior.sender.signing_key, prior.recipient.signing_key];
        self.namespace == prior.namespace
            && self.context != prior.context
            && self.owner_epoch >= prior.owner_epoch
            && self.policy >= prior.policy
            && (self.work != prior.work
                || self.attempt > prior.attempt
                || self.attempt == prior.attempt
                    && (self.grant > prior.grant
                        || !event.revoked && self.replaces_only_recipient_key(prior)))
            && advances(
                self.issuer_version,
                self.issuer,
                prior.issuer_version,
                prior.issuer,
            )
            && !old_keys.contains(&self.issuer)
            && ![self.sender.signing_key, self.recipient.signing_key].contains(&prior.issuer)
            && self.sender.advances(&prior.sender)
            && self.recipient.advances(&prior.recipient)
            && self.sender.signing_key != prior.recipient.signing_key
            && self.recipient.signing_key != prior.sender.signing_key
            && self.sender.recipient_key != prior.recipient.recipient_key
            && self.recipient.recipient_key != prior.sender.recipient_key
            && (!event.revoked
                || (self.sender.replaces_revoked(&prior.sender)
                    && self.recipient.replaces_revoked(&prior.recipient)))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    revoked: bool,
    pair: Pair,
    /// When this pair replaced the recipient key of a still approved pair.
    /// Absent in earlier histories, whose bytes and head digest stay the same.
    /// An older binary refuses a history that contains this field, so after a
    /// downgrade nothing at this path is admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaced_at_ms: Option<NonZeroU64>,
}

impl Event {
    /// The time is not part of what the operator approves.
    fn same(&self, other: &Self) -> bool {
        self.revoked == other.revoked && self.pair == other.pair
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    slot: ContentDigest,
    rows: Vec<Event>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Head {
    slot: ContentDigest,
    count: usize,
    digest: ContentDigest,
}

impl History {
    fn head(&self) -> Result<Head, Error> {
        Ok(Head {
            slot: self.slot,
            count: self.rows.len(),
            digest: ContentDigest::of(&encode(self)?),
        })
    }

    fn transition(&self, candidate: Option<&EndpointApproval>) -> Result<Event, Error> {
        let prior = self.rows.last();
        let Some(approval) = candidate else {
            let previous = prior.ok_or(Error::NotAdmitted)?;
            return Ok(Event {
                revoked: true,
                pair: previous.pair.clone(),
                replaced_at_ms: None,
            });
        };
        let next = &approval.0;
        if prior.is_some_and(|previous| !previous.revoked && previous.pair == *next) {
            return Ok(Event {
                revoked: false,
                pair: next.clone(),
                replaced_at_ms: None,
            });
        }
        if self.rows.len() >= RETAIN - 1 || !self.rows.iter().all(|event| next.advances(event)) {
            return Err(Error::Conflict);
        }
        Ok(Event {
            revoked: false,
            pair: next.clone(),
            replaced_at_ms: None,
        })
    }
}

/// Public fingerprints only. Locators, bearer tokens and key bytes never
/// enter the preview or the approval handle.
#[derive(Serialize)]
pub struct EndpointApprovalReview {
    pub approval: ContentDigest,
    pub revision: usize,
    pub prior_issuer: Option<ContentDigest>,
    pub issuer: ContentDigest,
    pub issuer_version: u64,
    pub sender: ContentDigest,
    pub recipient: ContentDigest,
    pub context: ContentDigest,
    pub storage: ContentDigest,
    pub owner_epoch: u64,
    pub grant_revision: u64,
    pub policy_revision: u64,
    pub valid_until_ms: u64,
    pub revoked: bool,
    pub changed: bool,
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(value).map_err(|_| Error::Storage)
}

fn clock() -> Result<u64, Error> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| u64::try_from(now.as_millis()).ok())
        .ok_or(Error::NotAdmitted)
}

mod storage;
pub use storage::EndpointApprovalPin;

#[cfg(test)]
mod tests;

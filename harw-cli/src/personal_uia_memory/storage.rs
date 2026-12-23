use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, open_dir_at, read_dir_names, same_file_at,
    unlink_at, write_atomic_at_with_outcome,
};
use harw_memory::{Fact, FactScope, FactStore, FactType};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantInstanceRef, CoordinatorRef, DefinitionRef,
};
use harw_runtime::{
    PersonalUiaBinding,
    personal_persona::PreferenceScope,
    personal_recall::{PersonalFactNamespace, fact_projection_digest, processor_route_unchanged},
};
use harw_session_host::{
    HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaRecord},
};
use harw_types::{ContentDigest, DeviceId, NodeId, SessionId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    personal_uia_context::StandingContext,
    personal_uia_persona::learning::may_remember,
    personal_uia_provision::{open_private, private_child},
};

use super::correction::{CorrectionCode, Feedback, Observation};

use super::{
    FACT_DESCRIPTION, PERSONA_DISCLOSURE_SLOT, PERSONA_STANDING_SLOT, SETUP_DISCLOSURE_SLOT,
    valid_fact_name,
};

const DIR: &str = "memory-disclosures";
const LOCK: &str = ".disclosures.lock";
const MAX_RECORD_BYTES: usize = 16 * 1024;
// The approval of working context has its own slot and digest domain. No fact
// and no Persona approval can be stored or read there.
const CONTEXT_SLOT: &str = "context/standing";
const CONTEXT_DOMAIN: &str = "harw.personal-uia.context-standing-slot/v1";
const VERSION: u8 = 1;

/// One local-owner authorization for a named fact and exact device.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemoryRecord {
    version: u8,
    pub(crate) revision: NonZeroU64,
    pub(crate) fact_name: String,
    pub(crate) fact_digest: ContentDigest,
    instance: AssistantInstanceKey,
    coordinator_node: NodeId,
    coordinator_key: [u8; 32],
    canonical_session: SessionId,
    definition: DefinitionRef,
    config_revision: NonZeroU64,
    model: PersonalUiaModelRoute,
    processor_route: String,
    device: DeviceId,
    device_node: NodeId,
    device_key: [u8; 32],
    membership_revision: u64,
    send_revision: NonZeroU64,
    send_expires_at: Timestamp,
    pub(crate) expires_at: Timestamp,
    allow_canonical_readership: bool,
    pub(crate) revoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    correction: Option<Correction>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    reflection: Option<CycleReflection>,
}

/// The owner command verifies the exact cycle and binds the source digest
/// to the approved result. No text, model output or permissions belong here.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CycleReflection {
    source: ContentDigest,
    fact_revision: NonZeroU64,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    receipt: Option<ContentDigest>,
}

// Legacy rows omit these fields. A present field must contain a valid value.
fn present<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    code: CorrectionCode,
    last: Option<Observation>,
    // Keep the correction evidence even when its value is subsequently rated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    feedback: Option<ReviewedFeedback>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewedFeedback {
    source: Observation,
    outcome: Feedback,
}

impl MemoryRecord {
    pub(super) fn grant(
        uia: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        send: &harw_session_host::uia_grants::PersonalUiaGrantState,
        requested: super::GrantDetails,
        revision: NonZeroU64,
    ) -> Result<Self, HostError> {
        let model = uia.model_route.clone().ok_or(HostError::Revoked)?;
        Ok(Self {
            version: VERSION,
            revision,
            fact_name: requested.fact_name,
            fact_digest: requested.fact_digest,
            instance: uia.instance.clone(),
            coordinator_node: uia.coordinator_node.clone(),
            coordinator_key: uia.coordinator_key,
            canonical_session: uia.canonical_session.clone(),
            definition: uia.definition.clone(),
            config_revision: uia.config_revision,
            model,
            processor_route: requested.processor_route,
            device: member.device.clone(),
            device_node: member.node.clone(),
            device_key: member.key_fingerprint,
            membership_revision: member.issued_revision,
            send_revision: send.revision,
            send_expires_at: send.expires_at,
            expires_at: requested.expires_at,
            allow_canonical_readership: true,
            revoked: false,
            correction: None,
            reflection: None,
        })
    }

    pub(super) fn revoke(&self, revision: NonZeroU64) -> Self {
        Self {
            revision,
            revoked: true,
            correction: None,
            reflection: None,
            ..self.clone()
        }
    }

    fn valid_reflection(&self) -> bool {
        self.reflection.as_ref().is_none_or(|review| {
            !self.revoked
                && self.correction.is_none()
                && valid_fact_name(&self.fact_name)
                && review.source.as_bytes() != &[0; 32]
                && match review.receipt {
                    None => review.fact_revision == self.revision,
                    Some(receipt) => {
                        receipt.as_bytes() != &[0; 32]
                            && receipt != review.source
                            && review.fact_revision.checked_add(1) == Some(self.revision)
                    }
                }
        })
    }

    /// Only the initial reviewed cycle-result grant may opt in. A new
    /// disclosure, even of identical bytes, starts without this authority.
    pub(super) fn enable_reflection(&mut self, source: ContentDigest) -> Result<(), HostError> {
        if self.revoked
            || self.correction.is_some()
            || self.reflection.is_some()
            || !valid_fact_name(&self.fact_name)
            || source.as_bytes() == &[0; 32]
        {
            return Err(HostError::Revoked);
        }
        self.reflection = Some(CycleReflection {
            source,
            fact_revision: self.revision,
            receipt: None,
        });
        Ok(())
    }

    // The source commits to all original disclosure coordinates. Recording
    // a receipt advances only the parent revision, not this grant identity.
    pub(super) fn reflection_basis(&self) -> Self {
        let mut basis = self.clone();
        if let Some(review) = basis.reflection.take() {
            basis.revision = review.fact_revision;
        }
        basis
    }

    pub(super) fn reflection_source(&self) -> Option<ContentDigest> {
        self.reflection.as_ref().map(|review| review.source)
    }

    pub(super) fn reflection_receipt(&self) -> Option<ContentDigest> {
        self.reflection.as_ref()?.receipt
    }

    pub(super) fn with_reflection(
        &self,
        source: ContentDigest,
        receipt: ContentDigest,
    ) -> Result<Self, HostError> {
        let review = self.reflection.as_ref().ok_or(HostError::Revoked)?;
        if review.source != source
            || review.receipt.is_some()
            || !self.valid_reflection()
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        let next = Self {
            revision: self.revision.checked_add(1).ok_or_else(storage_error)?,
            reflection: Some(CycleReflection {
                receipt: Some(receipt),
                ..review.clone()
            }),
            ..self.clone()
        };
        if !next.valid_reflection() {
            return Err(HostError::Revoked);
        }
        Ok(next)
    }

    pub(super) fn corrections_opted_in(&self) -> bool {
        self.correction.is_some()
    }

    pub(super) fn enable_corrections(&mut self, code: CorrectionCode) -> Result<(), HostError> {
        if self.revoked
            || !valid_fact_name(&self.fact_name)
            || self.correction.is_some()
            || self.reflection.is_some()
        {
            return Err(HostError::Revoked);
        }
        self.correction = Some(Correction {
            code,
            last: None,
            feedback: None,
        });
        Ok(())
    }

    fn authorized_correction(&self, code: &CorrectionCode) -> Result<&Correction, HostError> {
        self.correction
            .as_ref()
            .filter(|correction| !self.revoked && &correction.code == code)
            .ok_or(HostError::Revoked)
    }

    // The local inspection needs only transcript positions. Keep the
    // originating message IDs, receipt witnesses and opt-in code private.
    pub(super) fn correction_sequence(&self) -> Option<u64> {
        Some(self.correction.as_ref()?.last.as_ref()?.sequence)
    }

    pub(super) fn feedback(&self) -> Option<(u64, Feedback)> {
        let reviewed = self.correction.as_ref()?.feedback.as_ref()?;
        Some((reviewed.source.sequence, reviewed.outcome))
    }

    /// One reviewed outcome for this exact revision. New feedback never
    /// changes the fact, its expiry, its authority or its correction evidence.
    pub(super) fn with_feedback(
        &self,
        code: &CorrectionCode,
        revision: NonZeroU64,
        observation: &Observation,
        outcome: Feedback,
    ) -> Result<Option<Self>, HostError> {
        let correction = self.authorized_correction(code)?;
        if self.revision != revision
            || correction
                .last
                .as_ref()
                .is_some_and(|last| observation.sequence <= last.sequence)
        {
            return Err(HostError::Revoked);
        }
        let reviewed = ReviewedFeedback {
            source: observation.clone(),
            outcome,
        };
        if let Some(last) = &correction.feedback {
            if observation.sequence <= last.source.sequence {
                return if &reviewed == last {
                    Ok(None)
                } else {
                    Err(HostError::Revoked)
                };
            }
        }
        Ok(Some(Self {
            correction: Some(Correction {
                feedback: Some(reviewed),
                ..correction.clone()
            }),
            ..self.clone()
        }))
    }

    pub(super) fn corrected(
        &self,
        code: &CorrectionCode,
        observation: &Observation,
        fact_digest: ContentDigest,
    ) -> Result<Option<Self>, HostError> {
        let correction = self.authorized_correction(code)?;
        if let Some(last) = &correction.last {
            if observation.sequence <= last.sequence {
                return if observation == last && fact_digest == self.fact_digest {
                    Ok(None)
                } else {
                    Err(HostError::Revoked)
                };
            }
        }
        if correction
            .feedback
            .as_ref()
            .is_some_and(|last| observation.sequence <= last.source.sequence)
        {
            return Err(HostError::Revoked);
        }
        let revision = if fact_digest == self.fact_digest {
            self.revision
        } else {
            self.revision.checked_add(1).ok_or_else(storage_error)?
        };
        Ok(Some(Self {
            revision,
            fact_digest,
            correction: Some(Correction {
                code: code.clone(),
                last: Some(observation.clone()),
                feedback: None,
            }),
            ..self.clone()
        }))
    }

    /// Local owner maintenance can withdraw a fact even after its model,
    /// expiry or device grant changed. The original owner and thread must match.
    pub(super) fn belongs_to_fact_namespace(
        &self,
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
    ) -> bool {
        valid_fact_name(&self.fact_name)
            && self.device == member.device
            && self.instance == catalog.instance
            && self.canonical_session == catalog.canonical_session
            && self.coordinator_node == catalog.coordinator_node
            && self.coordinator_key == catalog.coordinator_key
            && self.instance.scope.tenant == member.tenant
            && self.instance.scope.user_id == member.user_id
    }

    pub(crate) fn permits(
        &self,
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        send_revision: NonZeroU64,
        send_expires_at: Timestamp,
        processor_route: &str,
        now: Timestamp,
    ) -> bool {
        !self.revoked
            && self.allow_canonical_readership
            && self.version == VERSION
            && now < self.expires_at
            && self.expires_at <= send_expires_at
            && self.instance == catalog.instance
            && self.coordinator_node == catalog.coordinator_node
            && self.coordinator_key == catalog.coordinator_key
            && self.canonical_session == catalog.canonical_session
            && self.definition == catalog.definition
            && self.config_revision == catalog.config_revision
            && Some(&self.model) == catalog.model_route.as_ref()
            && self.processor_route == processor_route
            && self.instance.scope.user_id == member.user_id
            && self.instance.scope.tenant == member.tenant
            && self.device == member.device
            && self.device_node == member.node
            && self.device_key == member.key_fingerprint
            && self.membership_revision == member.issued_revision
            && self.send_revision == send_revision
            && self.send_expires_at == send_expires_at
    }

    fn binding_for_local_check(&self) -> PersonalUiaBinding {
        PersonalUiaBinding {
            instance: AssistantInstanceRef {
                key: self.instance.clone(),
                coordinator: CoordinatorRef {
                    node: self.coordinator_node.clone(),
                    key_fingerprint: self.coordinator_key,
                    epoch: NonZeroU64::MIN,
                },
            },
            canonical_session: self.canonical_session.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
        }
    }

    fn slot(&self) -> Result<String, HostError> {
        slot_name(&self.device, &self.fact_name)
    }

    fn generation(&self) -> Result<String, HostError> {
        // The reflection advances only the grant revision. Its original
        // reviewed bytes stay in their exact, validated generation.
        let revision = self
            .reflection
            .as_ref()
            .map_or(self.revision, |review| review.fact_revision);
        Ok(format!("{}-{revision}", self.slot()?))
    }
}

/// The owner's approval of Persona fields for every ordinary message, valid
/// until it is revoked. It binds the selected categories instead of one
/// revision. The live send grant and Persona are checked on every turn.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StandingPersona {
    version: u8,
    pub(crate) revision: NonZeroU64,
    instance: AssistantInstanceKey,
    coordinator_node: NodeId,
    coordinator_key: [u8; 32],
    canonical_session: SessionId,
    definition: DefinitionRef,
    model: PersonalUiaModelRoute,
    processor_route: String,
    device: DeviceId,
    device_node: NodeId,
    device_key: [u8; 32],
    membership_revision: u64,
    pub(crate) purposes: BTreeSet<PreferenceScope>,
    pub(crate) fields: BTreeSet<String>,
    allow_canonical_readership: bool,
    pub(crate) revoked: bool,
}

impl StandingPersona {
    pub(crate) fn model(&self) -> &PersonalUiaModelRoute {
        &self.model
    }

    pub(super) fn grant(
        uia: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        processor_route: String,
        purposes: BTreeSet<PreferenceScope>,
        fields: BTreeSet<String>,
        revision: NonZeroU64,
    ) -> Result<Self, HostError> {
        let record = Self {
            version: VERSION,
            revision,
            instance: uia.instance.clone(),
            coordinator_node: uia.coordinator_node.clone(),
            coordinator_key: uia.coordinator_key,
            canonical_session: uia.canonical_session.clone(),
            definition: uia.definition.clone(),
            model: uia.model_route.clone().ok_or(HostError::Revoked)?,
            processor_route,
            device: member.device.clone(),
            device_node: member.node.clone(),
            device_key: member.key_fingerprint,
            membership_revision: member.issued_revision,
            purposes,
            fields,
            allow_canonical_readership: true,
            revoked: false,
        };
        if !record.is_valid() {
            return Err(HostError::Revoked);
        }
        Ok(record)
    }

    pub(super) fn revoke(&self, revision: NonZeroU64) -> Self {
        Self {
            revision,
            revoked: true,
            ..self.clone()
        }
    }

    // A learned preference may apply to the whole instance. A disclosure
    // always names the conversation purposes it covers.
    fn is_valid(&self) -> bool {
        self.version == VERSION
            && self.allow_canonical_readership
            && self.model.is_valid()
            && !self.purposes.is_empty()
            && !self.purposes.contains(&PreferenceScope::Instance)
            && !self.fields.is_empty()
    }

    pub(crate) fn permits(
        &self,
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        processor_route: &str,
        purpose: PreferenceScope,
        fields: &BTreeSet<String>,
    ) -> bool {
        !self.revoked
            && self.allow_canonical_readership
            && self.version == VERSION
            && self.instance == catalog.instance
            && self.coordinator_node == catalog.coordinator_node
            && self.coordinator_key == catalog.coordinator_key
            && self.canonical_session == catalog.canonical_session
            && self.definition == catalog.definition
            && Some(&self.model) == catalog.model_route.as_ref()
            && self.processor_route == processor_route
            && self.instance.scope.user_id == member.user_id
            && self.instance.scope.tenant == member.tenant
            && self.device == member.device
            && self.device_node == member.node
            && self.device_key == member.key_fingerprint
            && self.membership_revision == member.issued_revision
            && self.purposes.contains(&purpose)
            && !fields.is_empty()
            && fields.is_subset(&self.fields)
    }

    /// Like `permits`, also for an approval from before a pause and resume.
    /// `processor_route` is the current route of this installed configuration.
    /// Another model or destination still needs a new approval.
    pub(crate) fn permits_installed(
        &self,
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        config: &harw_config::ResolvedConfig,
        processor_route: &str,
        purpose: PreferenceScope,
        fields: &BTreeSet<String>,
    ) -> bool {
        catalog.model_route.as_ref().is_some_and(|route| {
            processor_route_unchanged(
                config,
                &route.provider,
                &route.model,
                catalog.config_revision,
                processor_route,
                &self.processor_route,
            )
        }) && self.permits(catalog, member, &self.processor_route, purpose, fields)
    }
}

/// The exact private instance directory opened during authorized mounting.
/// An ambient path is used by the legacy FactStore, so check it against that
/// pinned directory before admitting a memory row or opening its fact.
#[derive(Clone)]
pub(crate) struct RecallDirectory {
    path: PathBuf,
    instance: Arc<File>,
}

impl RecallDirectory {
    pub(crate) fn new(path: PathBuf, instance: Arc<File>) -> Self {
        Self { path, instance }
    }

    pub(super) fn require_current(&self) -> Result<(), HostError> {
        if !same_identity(&open_private(&self.path)?, &self.instance)? {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(super) fn instance_handle(&self) -> &File {
        &self.instance
    }

    pub(crate) fn current_persona(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<crate::personal_uia_persona::Snapshot, HostError> {
        self.require_current()?;
        let persona = crate::personal_uia_persona::current(&self.instance, record)?;
        self.require_current()?;
        Ok(persona)
    }

    /// Check the exact Persona and disclosure row together, before model
    /// dispatch. Both stay read-locked while the caller checks its send grant.
    pub(crate) fn revalidate_persona_disclosure(
        &self,
        record: &PersonalUiaRecord,
        persona: &crate::personal_uia_persona::Snapshot,
        expected: &MemoryRecord,
        check: impl FnOnce(&MemoryRecord) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if expected.fact_name != PERSONA_DISCLOSURE_SLOT || expected.revoked {
            return Err(HostError::Revoked);
        }
        self.require_current()?;
        crate::personal_uia_persona::with_current_snapshot(&self.instance, record, persona, || {
            self.with_current_disclosure(&expected.device, PERSONA_DISCLOSURE_SLOT, |grant| {
                if grant != expected {
                    return Err(HostError::Revoked);
                }
                check(grant)
            })?;
            self.require_current()
        })
    }

    /// Keep the reviewed recall row current while releasing its reply into
    /// the canonical transcript. The caller already holds sender authority.
    pub(crate) fn with_exact_recall_disclosure(
        &self,
        expected: &MemoryRecord,
        effect: impl FnOnce(&MemoryRecord) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !valid_fact_name(&expected.fact_name) || expected.revoked {
            return Err(HostError::Revoked);
        }
        self.with_current_disclosure(&expected.device, &expected.fact_name, |current| {
            if current != expected || Timestamp::now() >= current.expires_at {
                return Err(HostError::Revoked);
            }
            effect(current)
        })
        .map(|_| ())
    }

    /// Keep publication or revocation excluded while checking the precise
    /// host/send binding. The CLI's publisher tries the exclusive memory lock
    /// and never waits on it while holding membership or catalog policy.
    pub(crate) fn with_current_disclosure(
        &self,
        device: &DeviceId,
        name: &str,
        check: impl FnOnce(&MemoryRecord) -> Result<(), HostError>,
    ) -> Result<MemoryRecord, HostError> {
        self.with_locked_disclosure(device, name, |_, record| {
            check(&record)?;
            Ok(record)
        })
    }

    /// Keep a metadata projection on the same pinned directory and shared
    /// lock as live recall. Recheck the directory before releasing the result.
    pub(super) fn with_locked_disclosure<T>(
        &self,
        device: &DeviceId,
        name: &str,
        project: impl FnOnce(&File, MemoryRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_shared_lock(|directory| {
            let record = read_record(directory, device, name)?.ok_or(HostError::NotFound)?;
            project(directory, record)
        })
    }

    /// Keep publication or revocation of the standing approval excluded while
    /// checking its precise binding. A missing row is not an approval.
    pub(crate) fn with_current_standing(
        &self,
        device: &DeviceId,
        check: impl FnOnce(&StandingPersona) -> Result<(), HostError>,
    ) -> Result<StandingPersona, HostError> {
        self.with_shared_lock(|directory| {
            let record = read_standing(directory, device)?.ok_or(HostError::NotFound)?;
            check(&record)?;
            Ok(record)
        })
    }

    /// Keep publication or revocation of the working-context approval excluded
    /// while checking it. A missing row is not an approval, and a conversation
    /// that the owner excluded from memory, or whose choice cannot be read,
    /// contributes nothing.
    pub(crate) fn with_current_context(
        &self,
        device: &DeviceId,
        check: impl FnOnce(&StandingContext) -> Result<(), HostError>,
    ) -> Result<StandingContext, HostError> {
        self.with_shared_lock(|directory| {
            let record = read_context(directory, device)?.ok_or(HostError::NotFound)?;
            if !may_remember(&self.instance, &record.canonical_session) {
                return Err(HostError::Revoked);
            }
            check(&record)?;
            Ok(record)
        })
    }

    /// Check the exact Persona and standing row together. Both stay read-locked
    /// while the caller checks its live binding or appends the reply.
    pub(crate) fn revalidate_standing_persona(
        &self,
        record: &PersonalUiaRecord,
        persona: &crate::personal_uia_persona::Snapshot,
        expected: &StandingPersona,
        check: impl FnOnce(&StandingPersona) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if expected.revoked {
            return Err(HostError::Revoked);
        }
        self.require_current()?;
        crate::personal_uia_persona::with_current_snapshot(&self.instance, record, persona, || {
            self.with_current_standing(&expected.device, |current| {
                if current != expected {
                    return Err(HostError::Revoked);
                }
                check(current)
            })?;
            self.require_current()
        })
    }

    fn with_shared_lock<T>(
        &self,
        project: impl FnOnce(&File) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.require_current()?;
        let directory = open_disclosures(&self.instance)?.ok_or(HostError::NotFound)?;
        let lock = open_beneath(directory.as_fd(), Path::new(LOCK), OpenMode::read_only())?;
        ensure_private_regular(&lock)?;
        lock.try_lock_shared().map_err(|_| HostError::Revoked)?;
        if lock.metadata()?.nlink() != 1
            || !same_file_at(directory.as_fd(), Path::new(LOCK), &lock)?
        {
            return Err(HostError::Revoked);
        }
        let result = project(&directory)?;
        self.require_current_disclosures(&directory)?;
        Ok(result)
    }

    fn require_current_disclosures(&self, directory: &File) -> Result<(), HostError> {
        self.require_current()?;
        let current = open_disclosures(&self.instance)?.ok_or(HostError::Revoked)?;
        if !same_identity(directory, &current)? {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(crate) fn open_facts(&self, record: &MemoryRecord) -> Result<Arc<FactStore>, HostError> {
        self.require_current()?;
        let directory = open_disclosures(&self.instance)?.ok_or(HostError::NotFound)?;
        let store = open_fact_store(&self.path, record)?;
        self.require_current_disclosures(&directory)?;
        Ok(store)
    }
}

#[cfg(test)]
pub(crate) fn load(
    instance_dir: &Path,
    device: &DeviceId,
    fact_name: &str,
) -> Result<Option<MemoryRecord>, HostError> {
    load_at(&open_private(instance_dir)?, device, fact_name)
}

pub(super) fn load_at(
    instance: &File,
    device: &DeviceId,
    fact_name: &str,
) -> Result<Option<MemoryRecord>, HostError> {
    let Some(directory) = open_disclosures(instance)? else {
        return Ok(None);
    };
    read_record(&directory, device, fact_name)
}

pub(super) fn load_standing(
    instance: &File,
    device: &DeviceId,
) -> Result<Option<StandingPersona>, HostError> {
    let Some(directory) = open_disclosures(instance)? else {
        return Ok(None);
    };
    read_standing(&directory, device)
}

/// The standing Persona approval of one device, also a revoked one.
pub(crate) fn standing(
    instance: &File,
    device: &DeviceId,
) -> Result<Option<StandingPersona>, HostError> {
    load_standing(instance, device)
}

pub(crate) fn open_fact_store(
    instance_dir: &Path,
    record: &MemoryRecord,
) -> Result<Arc<FactStore>, HostError> {
    if matches!(
        record.fact_name.as_str(),
        PERSONA_DISCLOSURE_SLOT | SETUP_DISCLOSURE_SLOT
    ) || record.revoked
        || Timestamp::now() >= record.expires_at
    {
        return Err(HostError::Revoked);
    }
    let instance = open_private(instance_dir)?;
    let directory = open_disclosures(&instance)?.ok_or(HostError::NotFound)?;
    if read_record(&directory, &record.device, &record.fact_name)?.as_ref() != Some(record) {
        return Err(HostError::Revoked);
    }
    let generation = record.generation()?;
    let generation_dir = open_private_child(&directory, &generation)?;
    let space = PersonalFactNamespace::from_instance(&record.instance).space;
    let root = open_private_child(&generation_dir, &space)?;
    open_private_child(&root, "facts")?;
    let path = instance_dir.join(DIR).join(generation).join(space);
    let store = FactStore::open_existing(path, FactScope::Project).map_err(|_| storage_error())?;
    Ok(Arc::new(store))
}

/// Publish the record last so stale policy cannot refer to incomplete content.
pub(super) fn publish(
    instance: &File,
    instance_path: &Path,
    expected: Option<&MemoryRecord>,
    next: &MemoryRecord,
    body: Option<&str>,
) -> Result<(), HostError> {
    let revision = expected.map_or(Some(NonZeroU64::MIN), |row| row.revision.checked_add(1));
    let body_required = !next.revoked
        && !matches!(
            next.fact_name.as_str(),
            PERSONA_DISCLOSURE_SLOT | SETUP_DISCLOSURE_SLOT
        );
    if Some(next.revision) != revision
        || body.is_some() != body_required
        || next.reflection_receipt().is_some()
    {
        return Err(HostError::Revoked);
    }
    let data = body.map_or(FactPublication::MetadataOnly, FactPublication::Replace);
    publish_record(instance, instance_path, expected, next, data)
}

/// Record the selected author sequence in the same commit as the reviewed fact.
/// Equal values update only the watermark and keep the existing generation.
pub(super) fn publish_correction(
    instance: &File,
    instance_path: &Path,
    expected: &MemoryRecord,
    next: &MemoryRecord,
    body: &str,
) -> Result<(), HostError> {
    let correction = next.correction.as_ref().ok_or(HostError::Revoked)?;
    let observation = correction.last.as_ref().ok_or(HostError::Revoked)?;
    if expected
        .corrected(&correction.code, observation, next.fact_digest)?
        .as_ref()
        != Some(next)
        || super::fact_text_projection_digest(FACT_DESCRIPTION, body).ok() != Some(next.fact_digest)
    {
        return Err(HostError::Revoked);
    }
    let data = if next.fact_digest == expected.fact_digest {
        FactPublication::Retain(expected)
    } else {
        FactPublication::Replace(body)
    };
    publish_record(instance, instance_path, Some(expected), next, data)
}

/// Only the observation metadata may change. Recreate the transition before
/// the row CAS, then pin and verify the original projection under its lock.
pub(super) fn publish_feedback(
    instance: &File,
    instance_path: &Path,
    expected: &MemoryRecord,
    next: &MemoryRecord,
) -> Result<(), HostError> {
    let correction = next.correction.as_ref().ok_or(HostError::Revoked)?;
    let reviewed = correction.feedback.as_ref().ok_or(HostError::Revoked)?;
    if expected
        .with_feedback(
            &correction.code,
            next.revision,
            &reviewed.source,
            reviewed.outcome,
        )?
        .as_ref()
        != Some(next)
    {
        return Err(HostError::Revoked);
    }
    publish_record(
        instance,
        instance_path,
        Some(expected),
        next,
        FactPublication::Retain(expected),
    )
}

/// Only the exact opted-in row can acquire one reviewed receipt. Validate
/// the unchanged fact under the same exclusive lock as the metadata CAS.
pub(super) fn publish_reflection(
    instance: &File,
    instance_path: &Path,
    expected: &MemoryRecord,
    next: &MemoryRecord,
) -> Result<(), HostError> {
    let source = next.reflection_source().ok_or(HostError::Revoked)?;
    let receipt = next.reflection_receipt().ok_or(HostError::Revoked)?;
    if expected.with_reflection(source, receipt)? != *next {
        return Err(HostError::Revoked);
    }
    publish_record(
        instance,
        instance_path,
        Some(expected),
        next,
        FactPublication::Retain(expected),
    )
}

pub(super) fn verify_current_fact(
    instance: &File,
    instance_path: &Path,
    expected: &MemoryRecord,
) -> Result<(), HostError> {
    let directory = RecallDirectory::new(instance_path.to_owned(), Arc::new(instance.try_clone()?));
    directory.with_exact_recall_disclosure(expected, |current| {
        verify_projection(instance_path, current)
    })
}

fn verify_projection(instance_path: &Path, current: &MemoryRecord) -> Result<(), HostError> {
    let store = open_fact_store(instance_path, current)?;
    let digest = fact_projection_digest(
        &current.binding_for_local_check(),
        &store,
        &current.fact_name,
    )
    .map_err(|_| storage_error())?;
    if digest != current.fact_digest {
        return Err(storage_error());
    }
    Ok(())
}

/// Replace the exact reviewed standing row under the lock used by all
/// disclosures. Recall and replies hold the same lock shared.
pub(super) fn publish_standing(
    instance: &File,
    instance_path: &Path,
    expected: Option<&StandingPersona>,
    next: &StandingPersona,
) -> Result<(), HostError> {
    let revision = expected.map_or(Some(NonZeroU64::MIN), |row| row.revision.checked_add(1));
    if Some(next.revision) != revision || !next.is_valid() {
        return Err(HostError::Revoked);
    }
    let directory = private_child(instance, DIR)?;
    let _lock = lock_current_directory(instance, instance_path, &directory, || {
        Ok(read_standing(&directory, &next.device)?.as_ref() == expected)
    })?;
    write_private_row(&directory, &standing_name(&next.device)?, next)
}

/// End exactly this approval. A busy lock is reported and nothing waits here.
pub(crate) fn withdraw_standing(
    instance: &File,
    instance_path: &Path,
    row: &StandingPersona,
) -> Result<(), HostError> {
    let revision = row.revision.checked_add(1).ok_or(HostError::Revoked)?;
    publish_standing(instance, instance_path, Some(row), &row.revoke(revision))
}

impl StandingContext {
    /// The approval of one device, also a paused or revoked one.
    pub(crate) fn load(instance: &File, device: &DeviceId) -> Result<Option<Self>, HostError> {
        let Some(directory) = open_disclosures(instance)? else {
            return Ok(None);
        };
        read_context(&directory, device)
    }

    /// Replace the exact reviewed row by its direct successor. A busy lock is
    /// reported and nothing waits here.
    pub(crate) fn publish(
        instance: &File,
        instance_path: &Path,
        expected: Option<&Self>,
        next: &Self,
    ) -> Result<(), HostError> {
        let revision = expected.map_or(Some(NonZeroU64::MIN), |row| row.revision.checked_add(1));
        if Some(next.revision) != revision
            || !next.is_valid()
            || expected.is_some_and(|row| row.device != next.device)
        {
            return Err(HostError::Revoked);
        }
        let directory = private_child(instance, DIR)?;
        let _lock = lock_current_directory(instance, instance_path, &directory, || {
            Ok(read_context(&directory, &next.device)?.as_ref() == expected)
        })?;
        write_private_row(&directory, &context_name(&next.device)?, next)
    }

    /// The record and member of the storage tests.
    #[cfg(test)]
    pub(crate) fn test_authority()
    -> Result<(PersonalUiaRecord, VerifiedUserMembership), Box<dyn std::error::Error>> {
        let (uia, member, _, _) = policy_fixture()?;
        Ok((uia, member))
    }

    /// A configuration that serves the model of `test_authority`.
    #[cfg(test)]
    pub(crate) fn test_config() -> Result<harw_config::ResolvedConfig, Box<dyn std::error::Error>> {
        let mut config = harw_config::ResolvedConfig::default();
        for model in ["fixture-model", "other-model"] {
            config.models.insert(
                model.to_owned(),
                serde_json::from_value(serde_json::json!({
                    "id": model,
                    "provider": "fixture-provider",
                }))?,
            );
        }
        config.providers.insert(
            "fixture-provider".to_owned(),
            serde_json::from_value(serde_json::json!({
                "name": "fixture-provider",
                "api": "openai-chat",
                "base_url": "https://fixture.invalid/v1",
                "auth": "env:SYNTHETIC_REFERENCE",
            }))?,
        );
        Ok(config)
    }
}

#[cfg(test)]
pub(crate) fn publish_test_standing(
    instance: &File,
    instance_path: &Path,
    uia: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
) -> Result<(), HostError> {
    let current = load_standing(instance, &member.device)?;
    let revision = current
        .as_ref()
        .map_or(Some(NonZeroU64::MIN), |row| row.revision.checked_add(1))
        .ok_or(HostError::Revoked)?;
    let next = StandingPersona::grant(
        uia,
        member,
        "fixture-route".to_owned(),
        BTreeSet::from([PreferenceScope::Converse]),
        BTreeSet::from(["name".to_owned()]),
        revision,
    )?;
    publish_standing(instance, instance_path, current.as_ref(), &next)
}

enum FactPublication<'a> {
    MetadataOnly,
    Replace(&'a str),
    Retain(&'a MemoryRecord),
}

fn publish_record(
    instance: &File,
    instance_path: &Path,
    expected: Option<&MemoryRecord>,
    next: &MemoryRecord,
    data: FactPublication<'_>,
) -> Result<(), HostError> {
    if !next.valid_reflection() {
        return Err(HostError::Revoked);
    }
    let directory = private_child(instance, DIR)?;
    let _lock = lock_current_update(instance, instance_path, &directory, expected, next)?;
    match data {
        FactPublication::MetadataOnly => {}
        FactPublication::Replace(body) => write_fact(&directory, instance_path, next, body)?,
        FactPublication::Retain(current) => verify_projection(instance_path, current)?,
    }
    if !next.revoked && Timestamp::now() >= next.expires_at {
        return Err(HostError::Revoked);
    }
    write_record(&directory, next)
}

/// Revoke durably before unlinking any local copy. A cleanup interruption
/// leaves the exact slot closed to recall and a new preview can retry.
pub(super) fn forget(
    instance: &File,
    instance_path: &Path,
    expected: &MemoryRecord,
    next: &MemoryRecord,
) -> Result<(), HostError> {
    let unchanged = expected.revoked && next == expected;
    if !valid_fact_name(&expected.fact_name)
        || (!unchanged && expected.revision.checked_add(1) != Some(next.revision))
        || *next != expected.revoke(next.revision)
    {
        return Err(HostError::Revoked);
    }
    let directory = open_disclosures(instance)?.ok_or(HostError::NotFound)?;
    let _lock = lock_current_update(instance, instance_path, &directory, Some(expected), next)?;
    if unchanged {
        // A no-op review cannot authorize deletion of a later interrupted
        // write. Also retry directory sync after an interrupted final unlink.
        if has_fact_artifacts(&directory, expected)? {
            return Err(HostError::Revoked);
        }
        return visit_fact_artifacts(&directory, expected, |child, _| {
            child.sync_all()?;
            Ok(())
        });
    }
    write_record(&directory, next)?;
    if remove_fact_copies(&directory, next).is_err() {
        return Err(HostError::Storage(
            "Die Faktfreigabe ist widerrufen. Das Entfernen lokaler Kopien ist unvollständig. Erstelle eine neue Vorschau für forget.".into(),
        ));
    }
    Ok(())
}

fn lock_current_update(
    instance: &File,
    instance_path: &Path,
    directory: &File,
    expected: Option<&MemoryRecord>,
    next: &MemoryRecord,
) -> Result<File, HostError> {
    lock_current_directory(instance, instance_path, directory, || {
        Ok(read_record(directory, &next.device, &next.fact_name)?.as_ref() == expected)
    })
}

/// Take the exclusive disclosure lock. `unchanged` compares the stored row
/// with the reviewed one while the lock is held.
fn lock_current_directory(
    instance: &File,
    instance_path: &Path,
    directory: &File,
    unchanged: impl FnOnce() -> Result<bool, HostError>,
) -> Result<File, HostError> {
    let lock = open_beneath(
        directory.as_fd(),
        Path::new(LOCK),
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock()
        .map_err(|_| HostError::Busy("Personal-UIA-Faktfreigabe ist belegt.".into()))?;
    if lock.metadata()?.nlink() != 1
        || !same_file_at(directory.as_fd(), Path::new(LOCK), &lock)?
        || !unchanged()?
    {
        return Err(HostError::Revoked);
    }
    let reopened = open_private(instance_path)?;
    if !same_identity(instance, &reopened)? {
        return Err(HostError::Revoked);
    }
    let current = open_disclosures(&reopened)?.ok_or(HostError::NotFound)?;
    if !same_identity(directory, &current)? {
        return Err(HostError::Revoked);
    }
    Ok(lock)
}

fn write_record(directory: &File, next: &MemoryRecord) -> Result<(), HostError> {
    write_private_row(directory, &format!("{}.json", next.slot()?), next)
}

fn write_private_row(directory: &File, name: &str, row: &impl Serialize) -> Result<(), HostError> {
    let bytes = serde_json::to_vec(row).map_err(|_| storage_error())?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(storage_error());
    }
    match write_atomic_at_with_outcome(
        directory.as_fd(),
        OsStr::new(name),
        &bytes,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
            "Schreibstatus der Personal-UIA-Faktfreigabe unklar. Prüfe den aktuellen Eintrag."
                .into(),
        )),
    }
}

fn remove_fact_copies(directory: &File, retired: &MemoryRecord) -> Result<(), HostError> {
    visit_fact_artifacts(directory, retired, unlink_fact_artifacts)
}

/// Use the same slot and temporary file rules as forget. Inspect only names,
/// including a leftover index or interrupted write, without opening any body.
pub(super) fn has_fact_artifacts(
    directory: &File,
    record: &MemoryRecord,
) -> Result<bool, HostError> {
    let mut found = false;
    visit_fact_artifacts(directory, record, |child, matches| {
        if !found {
            found = read_dir_names(child.as_fd())?
                .iter()
                .any(|entry| entry.to_str().is_some_and(matches));
        }
        Ok(())
    })?;
    Ok(found)
}

fn visit_fact_artifacts(
    directory: &File,
    retired: &MemoryRecord,
    mut visit: impl FnMut(&File, &dyn Fn(&str) -> bool) -> Result<(), HostError>,
) -> Result<(), HostError> {
    let slot = retired.slot()?;
    let prefix = format!("{slot}-");
    let space = PersonalFactNamespace::from_instance(&retired.instance).space;
    let fact_file = format!("{}.md", retired.fact_name);
    for entry in read_dir_names(directory.as_fd())? {
        let Some(name) = entry.to_str() else { continue };
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        let Ok(revision) = suffix.parse::<NonZeroU64>() else {
            continue;
        };
        if suffix != revision.to_string() {
            continue;
        }
        let Some(generation) = optional_private_child(directory, name)? else {
            continue;
        };
        let Some(root) = optional_private_child(&generation, &space)? else {
            continue;
        };
        if let Some(facts) = optional_private_child(&root, "facts")? {
            visit(&facts, &|name| matches_artifact(name, &[&fact_file]))?;
        }
        // Each generation belongs to exactly one selected fact. The index
        // and usage metadata have no data from a different fact slot.
        visit(&root, &|name| {
            matches_artifact(name, &["MEMORY.md", "usage.json"])
        })?;
    }
    // A crash before write_record's rename can leave the correction code
    // and last source witness here. Never match the durable tombstone itself.
    let disclosure = format!("{slot}.json");
    visit(directory, &|name| fact_write_temp(name, &disclosure))
}

fn optional_private_child(parent: &File, name: &str) -> Result<Option<File>, HostError> {
    match open_private_child(parent, name) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn matches_artifact(name: &str, targets: &[&str]) -> bool {
    targets
        .iter()
        .any(|target| name == *target || fact_write_temp(name, target))
}

fn unlink_fact_artifacts(
    directory: &File,
    matches: &dyn Fn(&str) -> bool,
) -> Result<(), HostError> {
    for entry in read_dir_names(directory.as_fd())? {
        let Some(name) = entry.to_str() else { continue };
        if !matches(name) {
            continue;
        }
        let path = Path::new(name);
        if entry_type_at(directory.as_fd(), path)? != Some(EntryType::File) {
            return Err(storage_error());
        }
        let file = open_beneath(directory.as_fd(), path, OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        if file.metadata()?.nlink() != 1 || !same_file_at(directory.as_fd(), path, &file)? {
            return Err(storage_error());
        }
        unlink_at(directory.as_fd(), path)?;
    }
    directory.sync_all()?;
    Ok(())
}

fn fact_write_temp(name: &str, target: &str) -> bool {
    let Some(suffix) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_prefix(target))
        .and_then(|name| name.strip_prefix('.'))
        .and_then(|name| name.strip_suffix(".tmp"))
    else {
        return false;
    };
    let components: Vec<_> = suffix.split('.').collect();
    matches!(components.as_slice(), [pid, counter, salt]
    if salt.len() == 16 && [pid, counter, salt].into_iter().all(|part| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit())
    }))
}

fn write_fact(
    directory: &File,
    instance: &Path,
    record: &MemoryRecord,
    body: &str,
) -> Result<(), HostError> {
    let generation = record.generation()?;
    let generation_dir = private_child(directory, &generation)?;
    let space = PersonalFactNamespace::from_instance(&record.instance).space;
    let root_fd = private_child(&generation_dir, &space)?;
    let _facts = private_child(&root_fd, "facts")?;
    let root = instance.join(DIR).join(generation).join(space);
    if !same_identity(&open_private(&root)?, &root_fd)? {
        return Err(HostError::Revoked);
    }
    let store = FactStore::open_existing(&root, FactScope::Project).map_err(|_| storage_error())?;
    let time = time::OffsetDateTime::now_utc();
    store
        .write(&Fact {
            name: record.fact_name.clone(),
            description: FACT_DESCRIPTION.to_owned(),
            fact_type: FactType::Fact,
            scope: FactScope::Project,
            created: time,
            updated: time,
            confidence: 1.0,
            sources: Vec::new(),
            tags: Vec::new(),
            body: body.to_owned(),
        })
        .map_err(|_| storage_error())?;
    let digest =
        fact_projection_digest(&record.binding_for_local_check(), &store, &record.fact_name)
            .map_err(|_| storage_error())?;
    if digest != record.fact_digest {
        return Err(storage_error());
    }
    Ok(())
}

fn read_record(
    directory: &File,
    device: &DeviceId,
    fact_name: &str,
) -> Result<Option<MemoryRecord>, HostError> {
    let name = format!("{}.json", slot_name(device, fact_name)?);
    let Some(bytes) = read_private_row(directory, &name)? else {
        return Ok(None);
    };
    let record: MemoryRecord = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
    if record.version != VERSION
        || record.device != *device
        || record.fact_name != fact_name
        || record.expires_at > record.send_expires_at
        || !record.allow_canonical_readership
        || !record.model.is_valid()
        || !record.valid_reflection()
        || record.correction.as_ref().is_some_and(|correction| {
            record.revoked
                || !valid_fact_name(&record.fact_name)
                || matches!(
                    (&correction.last, &correction.feedback),
                    (Some(last), Some(feedback)) if feedback.source.sequence <= last.sequence
                )
        })
    {
        return Err(storage_error());
    }
    Ok(Some(record))
}

fn read_standing(
    directory: &File,
    device: &DeviceId,
) -> Result<Option<StandingPersona>, HostError> {
    let Some(bytes) = read_private_row(directory, &standing_name(device)?)? else {
        return Ok(None);
    };
    let record: StandingPersona = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
    if record.device != *device || !record.is_valid() {
        return Err(storage_error());
    }
    Ok(Some(record))
}

/// Approvals for exactly this definition that still stand. A row that cannot be
/// read is an error, never zero.
pub(crate) fn definition_disclosures(
    instance: &File,
    record: &PersonalUiaRecord,
) -> Result<usize, HostError> {
    let Some(directory) = open_disclosures(instance)? else {
        return Ok(0);
    };
    let now = Timestamp::now();
    let mut count = 0;
    for name in read_dir_names(directory.as_fd())? {
        let name = name.to_str().ok_or_else(storage_error)?;
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let bytes = read_private_row(&directory, name)?.ok_or_else(storage_error)?;
        let stands = if let Ok(row) = serde_json::from_slice::<MemoryRecord>(&bytes) {
            !row.revoked
                && row.expires_at > now
                && row.instance == record.instance
                && row.definition == record.definition
        } else if let Ok(row) = serde_json::from_slice::<StandingPersona>(&bytes) {
            !row.revoked && row.instance == record.instance && row.definition == record.definition
        } else {
            serde_json::from_slice::<StandingContext>(&bytes)
                .map_err(|_| storage_error())?
                .names(record)
        };
        count += usize::from(stands);
    }
    Ok(count)
}

fn read_context(directory: &File, device: &DeviceId) -> Result<Option<StandingContext>, HostError> {
    let Some(bytes) = read_private_row(directory, &context_name(device)?)? else {
        return Ok(None);
    };
    let record: StandingContext = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
    if record.device != *device || !record.is_valid() {
        return Err(storage_error());
    }
    Ok(Some(record))
}

fn read_private_row(directory: &File, name: &str) -> Result<Option<Vec<u8>>, HostError> {
    let file = match open_beneath(directory.as_fd(), Path::new(name), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(storage_error());
    }
    let mut bytes = Vec::new();
    file.take((MAX_RECORD_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(storage_error());
    }
    Ok(Some(bytes))
}

fn open_disclosures(instance: &File) -> Result<Option<File>, HostError> {
    match open_private_child(instance, DIR) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn open_private_child(parent: &File, child: &str) -> io::Result<File> {
    let directory = open_dir_at(parent.as_fd(), Path::new(child))?;
    ensure_owned_directory(&directory)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private directory required",
        ));
    }
    Ok(directory)
}

pub(super) fn same_identity(expected: &File, actual: &File) -> io::Result<bool> {
    let expected = expected.metadata()?;
    let actual = actual.metadata()?;
    Ok(expected.dev() == actual.dev() && expected.ino() == actual.ino())
}

fn slot_name(device: &DeviceId, fact_name: &str) -> Result<String, HostError> {
    let domain = if fact_name == PERSONA_DISCLOSURE_SLOT {
        "harw.personal-uia.persona-slot/v1"
    } else if fact_name == SETUP_DISCLOSURE_SLOT {
        "harw.personal-uia.setup-slot/v1"
    } else if valid_fact_name(fact_name) {
        "harw.personal-uia.memory-slot/v1"
    } else {
        return Err(HostError::Protocol(
            "Ungültiger Personal-UIA-Faktname.".into(),
        ));
    };
    let value = serde_json::to_vec(&(domain, device, fact_name)).map_err(|_| storage_error())?;
    Ok(ContentDigest::of(&value).to_string())
}

/// `slot_name` refuses this slot, so a memory row can never be stored here.
fn standing_name(device: &DeviceId) -> Result<String, HostError> {
    let value = serde_json::to_vec(&(
        "harw.personal-uia.persona-standing-slot/v1",
        device,
        PERSONA_STANDING_SLOT,
    ))
    .map_err(|_| storage_error())?;
    Ok(format!("{}.json", ContentDigest::of(&value)))
}

fn context_name(device: &DeviceId) -> Result<String, HostError> {
    let value =
        serde_json::to_vec(&(CONTEXT_DOMAIN, device, CONTEXT_SLOT)).map_err(|_| storage_error())?;
    Ok(format!("{}.json", ContentDigest::of(&value)))
}

fn storage_error() -> HostError {
    HostError::Storage("Personal-UIA-Faktfreigabe nicht verfügbar.".into())
}

#[cfg(test)]
pub(super) use tests::fixture as policy_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_uia_context::ContextField;
    use crate::test_support::{TestResult, ctx, some_or};
    use harw_protocol::uia::{AssistantCapability, AssistantInstanceId, AssistantScope};
    use harw_runtime::personal_recall::{fact_text_projection_digest, processor_route_for_config};
    use harw_session_host::uia_grants::PersonalUiaGrantState;
    use harw_types::{ModelId, ProviderId, TenantId};
    use jiff::SignedDuration;

    pub(in super::super) fn fixture() -> std::result::Result<
        (
            PersonalUiaRecord,
            VerifiedUserMembership,
            PersonalUiaGrantState,
            Timestamp,
        ),
        Box<dyn std::error::Error>,
    > {
        let coordinator = NodeId::try_from_str("memory-coordinator")?;
        let member = VerifiedUserMembership {
            user_id: "fixture-owner".to_owned(),
            tenant: TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str("fixture-device")?,
            node: NodeId::try_from_str("fixture-client-node")?,
            key_fingerprint: [2; 32],
            issued_revision: 3,
        };
        let record = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: coordinator.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: member.tenant.clone(),
                    user_id: member.user_id.clone(),
                },
                instance_id: AssistantInstanceId::parse("fixture-personal-uia")?,
            },
            coordinator_node: coordinator,
            coordinator_key: [1; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "fixture.persona".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::from("fixture-provider"),
                model: ModelId::from("fixture-model"),
            }),
        };
        let now = Timestamp::now();
        let send = PersonalUiaGrantState {
            node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            membership_revision: member.issued_revision,
            revision: NonZeroU64::MIN,
            expires_at: now.checked_add(SignedDuration::from_secs(600))?,
            capabilities: vec![
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
            revoked: false,
        };
        Ok((record, member, send, now))
    }

    #[test]
    fn persona_preflight_holds_disclosure_while_checking_host_and_excludes_retired_pairs()
    -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = directory
            .path()
            .canonicalize()
            .map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let persona = crate::personal_uia_persona::current(&instance, &uia)
            .map_err(ctx("current Persona"))?;
        let consent = MemoryRecord::grant(
            &uia,
            &member,
            &send,
            super::super::GrantDetails {
                fact_name: PERSONA_DISCLOSURE_SLOT.to_owned(),
                fact_digest: ContentDigest::of(b"fixture Persona"),
                processor_route: "fixture-route".to_owned(),
                expires_at: send.expires_at,
            },
            NonZeroU64::MIN,
        )
        .map_err(ctx("persona grant"))?;
        publish(&instance, &path, None, &consent, None).map_err(ctx("publish consent"))?;
        let revoked = consent.revoke(some_or(consent.revision.checked_add(1), "next revision")?);
        let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));

        let host_checks = std::cell::Cell::new(0);
        let revalidate_host = |_: &MemoryRecord| {
            host_checks.set(host_checks.get() + 1);
            // The standalone owner revoker cannot publish while this exact
            // preflight holds both the Persona and disclosure read fences.
            assert!(matches!(
                publish(&instance, &path, Some(&consent), &revoked, None),
                Err(HostError::Busy(_)),
            ));
            Ok(())
        };

        let mismatched = crate::personal_uia_persona::Snapshot {
            revision: persona.revision + 1,
            fields: persona.fields.clone(),
        };
        assert!(matches!(
            mounted.revalidate_persona_disclosure(&uia, &mismatched, &consent, revalidate_host),
            Err(HostError::Revoked),
        ));
        mounted
            .revalidate_persona_disclosure(&uia, &persona, &consent, revalidate_host)
            .map_err(ctx("held preflight"))?;
        publish(&instance, &path, Some(&consent), &revoked, None)
            .map_err(ctx("publish revocation"))?;
        assert!(matches!(
            mounted.revalidate_persona_disclosure(&uia, &persona, &consent, revalidate_host),
            Err(HostError::Revoked),
        ));
        assert_eq!(host_checks.get(), 1);
        Ok(())
    }

    #[test]
    fn recall_reply_holds_exact_disclosure_until_append_and_denies_earlier_withdrawal() -> TestResult
    {
        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let body = "Read-only synthetic recall.\n";
        let current =
            test_fact_record(&uia, &member, &send, "example-fact", body, NonZeroU64::MIN)?;
        publish(&instance, &path, None, &current, Some(body)).map_err(ctx("seed fact"))?;
        let revoked = current.revoke(some_or(current.revision.checked_add(1), "revoke revision")?);
        let mut writes = 0;
        // A separate open of the real write lock must fail while the reply's
        // callback is between exact row admission and durable visibility.
        mounted
            .with_exact_recall_disclosure(&current, |_| {
                assert!(matches!(
                    publish(&instance, &path, Some(&current), &revoked, None),
                    Err(HostError::Busy(_))
                ));
                writes += 1;
                Ok(())
            })
            .map_err(ctx("commit while recall grant is held"))?;
        assert_eq!(writes, 1);
        // An independently retired processor can fail under the same gate.
        assert!(matches!(
            mounted.with_exact_recall_disclosure(&current, |_| Err(HostError::Revoked)),
            Err(HostError::Revoked)
        ));
        publish(&instance, &path, Some(&current), &revoked, None).map_err(ctx("withdraw fact"))?;
        assert!(matches!(
            mounted.with_exact_recall_disclosure(&current, |_| {
                writes += 1;
                Ok(())
            }),
            Err(HostError::Revoked)
        ));
        assert_eq!(writes, 1);
        Ok(())
    }

    #[test]
    fn reflection_cas_retains_the_original_fact_and_records_exactly_one_receipt() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("fixture instance"))?;
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let name = "cycle-result";
        let body = "Verified cycle report. Owner acceptance remains outstanding.\n";
        let source = ContentDigest::of(b"reviewed cycle result");
        let receipt = ContentDigest::of(b"local reflection");
        let mut row = test_fact_record(&uia, &member, &send, name, body, NonZeroU64::MIN)?;
        assert!(row.with_reflection(source, receipt).is_err());
        row.enable_reflection(source).map_err(ctx("opt in"))?;
        assert!(row.enable_reflection(source).is_err());
        assert!(
            row.with_reflection(ContentDigest::of(b"other cycle"), receipt)
                .is_err()
        );
        publish(&instance, &path, None, &row, Some(body)).map_err(ctx("seed report"))?;
        let next = row
            .with_reflection(source, receipt)
            .map_err(ctx("review"))?;
        assert_eq!(next.revision.get(), 2);
        assert!(publish(&instance, &path, Some(&row), &next, Some(body)).is_err());

        let write = |update: &MemoryRecord| publish_reflection(&instance, &path, &row, update);
        let mut forged = next.clone();
        forged.fact_digest = ContentDigest::of(b"substitute report");
        assert!(write(&forged).is_err());
        forged = next.clone();
        forged.membership_revision += 1;
        assert!(write(&forged).is_err());
        let other = tempfile::tempdir().map_err(ctx("other instance"))?;
        assert!(publish_reflection(&instance, other.path(), &row, &next).is_err());
        let mounted = RecallDirectory::new(
            path.clone(),
            Arc::new(instance.try_clone().map_err(ctx("pin instance"))?),
        );
        mounted
            .with_exact_recall_disclosure(&row, |_| {
                assert!(matches!(write(&next), Err(HostError::Busy(_))));
                Ok(())
            })
            .map_err(ctx("competing recall"))?;

        let facts = mounted.open_facts(&row).map_err(ctx("open report"))?;
        let file = facts.path_for(name).map_err(ctx("report path"))?;
        let bytes = std::fs::read(&file).map_err(ctx("approved bytes"))?;
        let mut altered = some_or(facts.read(name).map_err(ctx("read report"))?, "report")?;
        altered.body = "A different result.\n".into();
        facts.write(&altered).map_err(ctx("substitute report"))?;
        assert!(write(&next).is_err());
        std::fs::write(&file, &bytes).map_err(ctx("restore report"))?;
        let original = File::open(&file).map_err(ctx("pin report"))?;
        write(&next).map_err(ctx("publish reflection"))?;
        assert!(write(&next).is_err());
        assert!(mounted.open_facts(&row).is_err());

        let current = some_or(
            load(&path, &member.device, name).map_err(ctx("reopen"))?,
            "row",
        )?;
        assert!(current == next);
        assert_eq!(current.reflection_source(), Some(source));
        assert_eq!(current.reflection_receipt(), Some(receipt));
        assert!(current.with_reflection(source, receipt).is_err());
        assert!(
            current
                .with_reflection(source, ContentDigest::of(b"new verdict"))
                .is_err()
        );
        verify_current_fact(&instance, &path, &current).map_err(ctx("retained projection"))?;
        let reopened = mounted.open_facts(&current).map_err(ctx("reopen report"))?;
        let retained = reopened.path_for(name).map_err(ctx("retained path"))?;
        assert_eq!(retained, file);
        let pinned = File::open(&retained).map_err(ctx("retained file"))?;
        assert!(same_identity(&original, &pinned).map_err(ctx("same file"))?);
        assert_eq!(
            std::fs::read(retained).map_err(ctx("retained bytes"))?,
            bytes
        );
        Ok(())
    }

    #[test]
    fn reflection_cannot_survive_revoke_forget_or_an_identical_fresh_seed() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("fixture instance"))?;
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let body = "An unchanged synthetic report.\n";
        let source = ContentDigest::of(b"verified result");
        let receipt = ContentDigest::of(b"reviewed lesson");
        for name in ["withdrawn", "forgotten", "reseeded"] {
            let seed = |revision| test_fact_record(&uia, &member, &send, name, body, revision);
            let mut first = seed(NonZeroU64::MIN)?;
            first.enable_reflection(source).map_err(ctx("opt in"))?;
            publish(&instance, &path, None, &first, Some(body)).map_err(ctx("seed"))?;
            let next = first
                .with_reflection(source, receipt)
                .map_err(ctx("review"))?;
            publish_reflection(&instance, &path, &first, &next).map_err(ctx("publish"))?;
            let revision = some_or(next.revision.checked_add(1), "replacement revision")?;
            if name == "reseeded" {
                publish(&instance, &path, Some(&next), &seed(revision)?, Some(body))
                    .map_err(ctx("reseed"))?;
            } else {
                let revoked = next.revoke(revision);
                if name == "forgotten" {
                    forget(&instance, &path, &next, &revoked).map_err(ctx("forget"))?;
                    let dir = some_or(open_disclosures(&instance).map_err(ctx("open"))?, "root")?;
                    assert!(!has_fact_artifacts(&dir, &revoked).map_err(ctx("artifacts"))?);
                } else {
                    publish(&instance, &path, Some(&next), &revoked, None)
                        .map_err(ctx("revoke"))?;
                }
            }
            let row = some_or(
                load(&path, &member.device, name).map_err(ctx("reload"))?,
                "row",
            )?;
            assert_eq!(row.revision, revision);
            assert_eq!(row.revoked, name != "reseeded");
            assert!(row.reflection_source().is_none() && row.reflection_receipt().is_none());
            assert!(row.with_reflection(source, receipt).is_err());
            assert!(publish_reflection(&instance, &path, &first, &next).is_err());
        }
        Ok(())
    }

    #[test]
    fn reflection_rejects_mixed_authority_and_malformed_generations() -> TestResult {
        use serde_json::json;

        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("fixture instance"))?;
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let name = "reviewed-result";
        let body = "Synthetic cycle report.\n";
        let source = ContentDigest::of(b"reviewed cycle");
        let receipt = ContentDigest::of(b"reviewed assessment");
        let mut row = test_fact_record(&uia, &member, &send, name, body, NonZeroU64::MIN)?;
        assert!(json!(row).get("reflection").is_none());
        let mut persona = row.clone();
        persona.fact_name = PERSONA_DISCLOSURE_SLOT.into();
        assert!(persona.enable_reflection(source).is_err());
        let code = CorrectionCode::generate().map_err(ctx("code"))?;
        let mut manual = row.clone();
        manual
            .enable_corrections(code.clone())
            .map_err(ctx("corrections"))?;
        assert!(manual.enable_reflection(source).is_err());
        row.enable_reflection(source).map_err(ctx("opt in"))?;
        assert!(row.enable_corrections(code).is_err());
        assert!(row.with_reflection(source, source).is_err());
        let mut expired = row.clone();
        expired.expires_at = Timestamp::now();
        assert!(expired.with_reflection(source, receipt).is_err());
        let mut last = test_fact_record(&uia, &member, &send, name, body, NonZeroU64::MAX)?;
        last.enable_reflection(source)
            .map_err(ctx("last revision"))?;
        assert!(last.with_reflection(source, receipt).is_err());
        publish(&instance, &path, None, &row, Some(body)).map_err(ctx("seed"))?;
        let file = path
            .join(DIR)
            .join(format!("{}.json", row.slot().map_err(ctx("slot"))?));
        let reject = |value: serde_json::Value| -> TestResult {
            std::fs::write(&file, serde_json::to_vec(&value).map_err(ctx("encode"))?)
                .map_err(ctx("replace metadata"))?;
            assert!(load(&path, &member.device, name).is_err());
            Ok(())
        };
        for reflection in [
            json!(null),
            json!({"source": source, "fact_revision": 1, "receipt": null}),
            json!({"source": source, "fact_revision": 1, "receipt": receipt}),
            json!({"source": source, "fact_revision": 2}),
            json!({"source": "00".repeat(32), "fact_revision": 1}),
            json!({"source": source, "fact_revision": 1, "allow_tools": true}),
        ] {
            let mut value = json!(row);
            value["reflection"] = reflection;
            reject(value)?;
        }
        let mut completed = json!(
            row.with_reflection(source, receipt)
                .map_err(ctx("review"))?
        );
        completed["reflection"]["receipt"] = json!("00".repeat(32));
        reject(completed)?;
        let mut mixed = json!(manual);
        mixed["reflection"] = json!(row.reflection);
        reject(mixed)?;
        let mut withdrawn = json!(row);
        withdrawn["revoked"] = json!(true);
        reject(withdrawn)
    }

    #[test]
    fn feedback_requires_the_existing_opt_in_and_only_advances_metadata() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let body = "Original synthetic value.\n";
        let revision = NonZeroU64::MIN;
        let mut row = test_fact_record(&uia, &member, &send, "calendar", body, revision)?;
        let code = CorrectionCode::generate().map_err(ctx("correction code"))?;
        let source = Observation {
            sequence: 4,
            user_message: harw_types::ItemId::new(),
            witness: ContentDigest::of(b"reviewed feedback"),
        };
        let submit = |current: &MemoryRecord| {
            current.with_feedback(&code, revision, &source, Feedback::Useful)
        };
        assert!(submit(&row).is_err());
        row.enable_corrections(code.clone())
            .map_err(ctx("opt in"))?;
        let other = CorrectionCode::generate().map_err(ctx("foreign code"))?;
        assert!(
            row.with_feedback(&other, revision, &source, Feedback::Useful)
                .is_err()
        );
        publish(&instance, &path, None, &row, Some(body)).map_err(ctx("seed fact"))?;
        let rated = some_or(submit(&row).map_err(ctx("feedback"))?, "new outcome")?;
        let mut forged = rated.clone();
        forged.fact_digest = ContentDigest::of(b"unapproved change");
        assert!(publish_feedback(&instance, &path, &row, &forged).is_err());
        publish_feedback(&instance, &path, &row, &rated).map_err(ctx("record outcome"))?;
        assert!(publish_feedback(&instance, &path, &row, &rated).is_err());
        assert!(submit(&rated).map_err(ctx("replay"))?.is_none());
        assert!(
            rated
                .with_feedback(&code, revision, &source, Feedback::Unhelpful)
                .is_err()
        );
        let mut later = source.clone();
        later.sequence += 1;
        later.user_message = harw_types::ItemId::new();
        assert!(rated.corrected(&code, &source, rated.fact_digest).is_err());
        let corrected = some_or(
            rated
                .corrected(&code, &later, rated.fact_digest)
                .map_err(ctx("same value"))?,
            "updated source",
        )?;
        assert!(corrected.feedback().is_none());
        assert!(submit(&corrected).is_err());
        Ok(())
    }

    #[test]
    fn equal_correction_preserves_the_observation_until_the_exact_fact_is_readable() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let body = "Original synthetic value.\n";
        let fact_name = "same-value";
        let mut current = test_fact_record(&uia, &member, &send, fact_name, body, NonZeroU64::MIN)?;
        let code = CorrectionCode::generate().map_err(ctx("correction code"))?;
        current
            .enable_corrections(code.clone())
            .map_err(ctx("enable corrections"))?;
        publish(&instance, &path, None, &current, Some(body)).map_err(ctx("seed fact"))?;
        let observation = Observation {
            sequence: 4,
            user_message: harw_types::ItemId::new(),
            witness: ContentDigest::of(b"exact synthetic receipt"),
        };
        let observed = some_or(
            current
                .corrected(&code, &observation, current.fact_digest)
                .map_err(ctx("plan correction"))?,
            "unobserved correction",
        )?;
        let mounted = open_fact_store(&path, &current).map_err(ctx("open current generation"))?;
        let original = some_or(
            mounted.read(fact_name).map_err(ctx("read original fact"))?,
            "fact",
        )?;
        let mut changed = original.clone();
        changed.body = "Changed synthetic value.\n".to_owned();
        mounted
            .write(&changed)
            .map_err(ctx("simulate changed fact body"))?;
        assert!(publish_correction(&instance, &path, &current, &observed, body).is_err());
        assert!(
            mounted
                .delete(fact_name)
                .map_err(ctx("simulate missing fact body"))?
        );
        assert!(publish_correction(&instance, &path, &current, &observed, body).is_err());
        assert!(
            load_at(&instance, &member.device, fact_name)
                .map_err(ctx("current record"))?
                .is_some_and(|persisted| persisted == current)
        );

        mounted
            .write(&original)
            .map_err(ctx("restore exact fixture value"))?;
        publish_correction(&instance, &path, &current, &observed, body)
            .map_err(ctx("record confirmed same-value correction"))?;
        assert_eq!(observed.revision, current.revision);
        assert!(
            observed
                .corrected(&code, &observation, observed.fact_digest)
                .map_err(ctx("same receipt replay"))?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn correction_cursor_survives_equal_values_and_reseed_refuses_every_old_message() -> TestResult
    {
        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let first = "UTC\n";
        let replacement = "Europe/Berlin\n";
        let digest =
            |body| fact_text_projection_digest(FACT_DESCRIPTION, body).map_err(ctx("fact digest"));
        let original_digest = digest(first)?;
        let corrected_digest = digest(replacement)?;
        let observation = |sequence, id| -> TestResult<Observation> {
            Ok(Observation {
                sequence,
                user_message: harw_types::ItemId::try_from_str(id).map_err(ctx("source ID"))?,
                witness: ContentDigest::of(b"test receipt"),
            })
        };
        let record = |revision| {
            MemoryRecord::grant(
                &uia,
                &member,
                &send,
                super::super::GrantDetails {
                    fact_name: "timezone".to_owned(),
                    fact_digest: original_digest,
                    processor_route: "fixture-route".to_owned(),
                    expires_at: send.expires_at,
                },
                revision,
            )
            .map_err(ctx("seed fact"))
        };
        let mut initial = record(NonZeroU64::MIN)?;
        let code = CorrectionCode::generate().map_err(ctx("old code"))?;
        initial
            .enable_corrections(code.clone())
            .map_err(ctx("enable corrections"))?;
        publish(&instance, &path, None, &initial, Some(first)).map_err(ctx("publish initial"))?;

        let equal_source = observation(10, "equal-source")?;
        let equal = some_or(
            initial
                .corrected(&code, &equal_source, original_digest)
                .map_err(ctx("equal body observation"))?,
            "equal body row",
        )?;
        assert_eq!(equal.revision, initial.revision);
        publish_correction(&instance, &path, &initial, &equal, first)
            .map_err(ctx("publish watermark"))?;
        assert!(
            equal
                .corrected(&code, &equal_source, original_digest)
                .map_err(ctx("same source replay"))?
                .is_none()
        );
        assert!(
            equal
                .corrected(&code, &observation(10, "other-source")?, original_digest)
                .is_err()
        );
        assert!(
            equal
                .corrected(&code, &observation(9, "earlier-source")?, corrected_digest)
                .is_err()
        );

        let source = observation(12, "new-source")?;
        let changed = some_or(
            equal
                .corrected(&code, &source, corrected_digest)
                .map_err(ctx("changed body"))?,
            "changed row",
        )?;
        assert_eq!(changed.revision.get(), 2);
        publish_correction(&instance, &path, &equal, &changed, replacement)
            .map_err(ctx("publish correction"))?;
        let reopened = open_private(&path).map_err(ctx("reopen"))?;
        let current = some_or(
            load_at(&reopened, &member.device, "timezone").map_err(ctx("persisted row"))?,
            "persisted correction",
        )?;
        assert!(current == changed);
        assert!(publish_correction(&instance, &path, &equal, &changed, replacement).is_err());
        assert!(
            current
                .corrected(&code, &equal_source, original_digest)
                .is_err()
        );
        let forgotten =
            current.revoke(some_or(current.revision.checked_add(1), "forget revision")?);
        forget(&instance, &path, &current, &forgotten)
            .map_err(ctx("forget correction generation"))?;
        let mut reseeded = record(some_or(
            forgotten.revision.checked_add(1),
            "reseed revision",
        )?)?;
        let fresh = CorrectionCode::generate().map_err(ctx("new code"))?;
        reseeded
            .enable_corrections(fresh.clone())
            .map_err(ctx("reseed code"))?;
        publish(&instance, &path, Some(&forgotten), &reseeded, Some(first))
            .map_err(ctx("reseed"))?;
        let not_previously_observed = observation(14, "unobserved-old-generation-source")?;
        assert!(
            reseeded
                .corrected(&code, &not_previously_observed, corrected_digest)
                .is_err()
        );
        assert!(
            reseeded
                .corrected(
                    &fresh,
                    &observation(16, "new-generation-source")?,
                    corrected_digest
                )
                .map_err(ctx("current generation"))?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn forget_revokes_and_removes_only_the_exact_fact_across_generations() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let fact = "selected-fact";
        let initial_body = "Initial synthetic fact.\n";
        let current_body = "Corrected synthetic fact.\n";
        let record =
            |name, body, revision| test_fact_record(&uia, &member, &send, name, body, revision);
        let initial = record(fact, initial_body, NonZeroU64::MIN)?;
        publish(&instance, &path, None, &initial, Some(initial_body))
            .map_err(ctx("initial fact"))?;
        let initial_store = open_fact_store(&path, &initial).map_err(ctx("initial fact path"))?;
        let current = record(
            fact,
            current_body,
            some_or(initial.revision.checked_add(1), "second revision")?,
        )?;
        publish(
            &instance,
            &path,
            Some(&initial),
            &current,
            Some(current_body),
        )
        .map_err(ctx("corrected fact"))?;
        let current_store = open_fact_store(&path, &current).map_err(ctx("current fact path"))?;

        let sibling = record("other-fact", initial_body, NonZeroU64::MIN)?;
        publish(&instance, &path, None, &sibling, Some(initial_body))
            .map_err(ctx("sibling fact"))?;
        let mut other_member = member.clone();
        other_member.device =
            DeviceId::try_from_str("sibling-phone").map_err(ctx("sibling device"))?;
        let other_device = test_fact_record(
            &uia,
            &other_member,
            &send,
            fact,
            initial_body,
            NonZeroU64::MIN,
        )?;
        publish(&instance, &path, None, &other_device, Some(initial_body))
            .map_err(ctx("other device fact"))?;
        assert!(current.belongs_to_fact_namespace(&uia, &member));
        assert!(!current.belongs_to_fact_namespace(&uia, &other_member));
        let mut other_instance = uia.clone();
        other_instance.instance.instance_id =
            AssistantInstanceId::parse("different-instance").map_err(ctx("other instance"))?;
        assert!(!current.belongs_to_fact_namespace(&other_instance, &member));

        // An interrupted FactStore write can leave a body in the next slot.
        let retired = current.revoke(some_or(
            current.revision.checked_add(1),
            "retired revision",
        )?);
        let draft = record(fact, initial_body, retired.revision)?;
        let disclosures = some_or(
            open_disclosures(&instance).map_err(ctx("disclosure root"))?,
            "disclosure directory",
        )?;
        write_fact(&disclosures, &path, &draft, initial_body)
            .map_err(ctx("synthetic staged fact"))?;
        let draft_file = path
            .join(DIR)
            .join(draft.generation().map_err(ctx("draft generation"))?)
            .join(PersonalFactNamespace::from_instance(&uia.instance).space)
            .join("facts");
        let draft_temp = draft_file.join(".selected-fact.md.1.2.0000000000000000.tmp");
        write_atomic_at_with_outcome(
            open_private(&draft_file)
                .map_err(ctx("draft folder"))?
                .as_fd(),
            some_or(draft_temp.file_name(), "draft name")?,
            b"interrupted synthetic content",
            AtomicWriteOptions::private(),
        )
        .map_err(ctx("synthetic temporary fact"))?;

        let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        mounted
            .with_current_disclosure(&member.device, fact, |_| {
                assert!(matches!(
                    forget(&instance, &path, &current, &retired),
                    Err(HostError::Busy(_))
                ));
                Ok(())
            })
            .map_err(ctx("held recall disclosure"))?;
        assert!(matches!(
            forget(
                &instance,
                &path,
                &initial,
                &initial.revoke(current.revision)
            ),
            Err(HostError::Revoked),
        ));
        forget(&instance, &path, &current, &retired).map_err(ctx("forget selected fact"))?;
        assert!(
            load_at(&instance, &member.device, fact)
                .map_err(ctx("tombstone"))?
                .is_some_and(|row| row == retired)
        );
        assert!(
            initial_store
                .read(fact)
                .map_err(ctx("initial body"))?
                .is_none()
        );
        assert!(
            current_store
                .read(fact)
                .map_err(ctx("corrected body"))?
                .is_none()
        );
        assert!(!draft_file.join("selected-fact.md").exists());
        assert!(!draft_temp.exists());
        for untouched in [&sibling, &other_device] {
            let mount = open_fact_store(&path, untouched).map_err(ctx("untouched store"))?;
            let fact = some_or(
                mount
                    .read(&untouched.fact_name)
                    .map_err(ctx("untouched body"))?,
                "untouched fact",
            )?;
            assert_eq!(fact.body, initial_body);
        }
        assert!(forget(&instance, &path, &current, &retired).is_err());
        Ok(())
    }

    #[test]
    fn inspect_checks_exact_namespace_and_never_renders_private_metadata() -> TestResult {
        use super::super::{CommandReport, inspect};
        use serde_json::json;

        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let directory = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        let (uia, member, send, now) = fixture().map_err(ctx("fixture authority"))?;
        let fact = "calendar";
        let binding = Some((send.revision, send.expires_at, "fixture-route"));
        let read = |catalog: &PersonalUiaRecord, owner: &VerifiedUserMembership, name: &str| {
            inspect::project(&directory, catalog, owner, name, binding, now)
        };
        assert!(matches!(
            read(&uia, &member, fact),
            Err(HostError::NotFound)
        ));
        assert!(!path.join(DIR).exists());

        let body = "Fixture appointment.\n";
        let mut row = test_fact_record(&uia, &member, &send, fact, body, NonZeroU64::MIN)?;
        let code = CorrectionCode::generate().map_err(ctx("correction code"))?;
        row.enable_corrections(code.clone())
            .map_err(ctx("enable corrections"))?;
        publish(&instance, &path, None, &row, Some(body)).map_err(ctx("publish fixture"))?;
        // The metadata must still be inspectable when no readable body exists.
        let file = open_fact_store(&path, &row)
            .map_err(ctx("fixture store"))?
            .path_for(fact)
            .map_err(ctx("fixture file"))?;
        std::fs::write(&file, [0xff_u8]).map_err(ctx("unreadable fact"))?;
        let report = read(&uia, &member, fact).map_err(ctx("inspect active"))?;
        assert_eq!(std::fs::read(&file).map_err(ctx("unchanged body"))?, [0xff]);
        let text = report.text();
        assert!(!text.contains(body.trim()));
        assert!(!text.contains(code.as_str()));
        assert!(!text.contains(&row.fact_digest.to_string()));
        assert!(!text.contains("fixture-route"));
        let value =
            serde_json::to_value(CommandReport::Inspection(report)).map_err(ctx("report"))?;
        assert_eq!(
            value,
            json!({
                "version": 1, "action": "inspect", "instance": "fixture-personal-uia",
                "device": "fixture-device", "fact": fact, "revision": 1,
                "expires_at": send.expires_at, "authorization": "matches",
                "corrections_opted_in": true, "local_artifacts": "present"
            })
        );

        let mut other = member.clone();
        other.device = DeviceId::try_from_str("device-b").map_err(ctx("other device"))?;
        assert!(matches!(read(&uia, &other, fact), Err(HostError::NotFound)));
        other = member.clone();
        other.user_id = "other-owner".into();
        assert!(matches!(read(&uia, &other, fact), Err(HostError::NotFound)));
        let mut changed = uia.clone();
        changed.canonical_session = SessionId::new();
        assert!(matches!(
            read(&changed, &member, fact),
            Err(HostError::NotFound)
        ));
        for name in ["another", "../calendar", PERSONA_DISCLOSURE_SLOT] {
            assert!(matches!(
                read(&uia, &member, name),
                Err(HostError::NotFound)
            ));
        }
        changed = uia.clone();
        changed.config_revision = some_or(uia.config_revision.checked_add(1), "changed config")?;
        let stale = read(&changed, &member, fact).map_err(ctx("stale config"))?;
        assert_eq!(json!(stale)["authorization"], "blocked");
        let replaced = Some((send.revision, send.expires_at, "different-route"));
        for (binding, at, expected) in [
            (None, now, "blocked"),
            (replaced, now, "blocked"),
            (binding, row.expires_at, "expired"),
        ] {
            let result = inspect::project(&directory, &uia, &member, fact, binding, at)
                .map_err(ctx("inspect unavailable grant"))?;
            assert_eq!(json!(result)["authorization"], expected);
        }
        assert!(
            load_at(&instance, &member.device, fact)
                .map_err(ctx("unchanged record"))?
                .is_some_and(|current| current == row)
        );
        Ok(())
    }

    #[test]
    fn inspect_names_an_endless_approval_but_not_after_its_withdrawal() -> TestResult {
        use super::super::inspect;
        use serde_json::json;

        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let directory = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        let (uia, member, mut send, now) = fixture().map_err(ctx("fixture authority"))?;
        send.expires_at = harw_session_host::uia_grants::UNTIL_REVOKED;
        let name = "calendar";
        let body = "Fixture appointment.\n";
        let row = test_fact_record(&uia, &member, &send, name, body, NonZeroU64::MIN)?;
        publish(&instance, &path, None, &row, Some(body)).map_err(ctx("publish fixture"))?;
        let read = |revision| {
            let binding = Some((revision, send.expires_at, "fixture-route"));
            inspect::project(&directory, &uia, &member, name, binding, now)
                .map_err(ctx("inspect fixture"))
        };
        let report = read(send.revision)?;
        assert!(report.text().contains("bis zum Widerruf"));
        let value = json!(report);
        assert_eq!(value["authorization"], "matches");
        assert!(value["expires_at"].is_null() && value["until_revoked"] == true);
        // The approval belongs to one device grant and not to its successor.
        let renewed = some_or(send.revision.checked_add(1), "renewed grant")?;
        assert_eq!(json!(read(renewed)?)["authorization"], "blocked");

        let retired = row.revoke(some_or(row.revision.checked_add(1), "revocation")?);
        publish(&instance, &path, Some(&row), &retired, None).map_err(ctx("revoke fixture"))?;
        let report = read(send.revision)?;
        assert!(!report.text().contains("bis zum Widerruf"));
        let value = json!(report);
        assert_eq!(value["authorization"], "revoked");
        assert!(value["expires_at"].is_null() && value.get("until_revoked").is_none());
        Ok(())
    }

    #[test]
    fn inspect_exposes_review_positions_only_for_a_matching_disclosure() -> TestResult {
        use super::super::inspect;
        use serde_json::json;

        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let directory = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        let (uia, member, send, now) = fixture().map_err(ctx("fixture authority"))?;
        let name = "calendar";
        let body = "Fixture appointment.\n";
        let mut row = test_fact_record(&uia, &member, &send, name, body, NonZeroU64::MIN)?;
        let code = CorrectionCode::generate().map_err(ctx("correction code"))?;
        row.enable_corrections(code.clone())
            .map_err(ctx("opt in"))?;
        publish(&instance, &path, None, &row, Some(body)).map_err(ctx("seed fact"))?;
        let binding = Some((send.revision, send.expires_at, "fixture-route"));
        let read = |grant, at| {
            inspect::project(&directory, &uia, &member, name, grant, at).map_err(ctx("inspect"))
        };
        let observation = |sequence: u64| Observation {
            sequence,
            user_message: harw_types::ItemId::new(),
            witness: ContentDigest::of(&sequence.to_le_bytes()),
        };
        let rate = |current: &MemoryRecord, source: &Observation| -> TestResult<MemoryRecord> {
            let next = some_or(
                current
                    .with_feedback(&code, current.revision, source, Feedback::Unhelpful)
                    .map_err(ctx("plan feedback"))?,
                "new feedback",
            )?;
            publish_feedback(&instance, &path, current, &next).map_err(ctx("publish feedback"))?;
            Ok(next)
        };

        // A rating can precede any correction. Zero is a valid transcript position.
        let rated = rate(&row, &observation(0))?;
        let first = json!(read(binding, now)?);
        assert!(first.get("correction_sequence").is_none());
        assert_eq!(first["feedback_sequence"], 0);
        let correction = observation(3);
        let confirmed = some_or(
            rated
                .corrected(&code, &correction, rated.fact_digest)
                .map_err(ctx("same value"))?,
            "new correction",
        )?;
        publish_correction(&instance, &path, &rated, &confirmed, body)
            .map_err(ctx("publish same value"))?;
        let same = json!(read(binding, now)?);
        assert_eq!(same["revision"], first["revision"]);
        assert_eq!(same["correction_sequence"], 3);
        assert!(same.get("feedback_sequence").is_none() && same.get("feedback").is_none());

        let assessment = observation(6);
        let latest = rate(&confirmed, &assessment)?;
        let report = read(binding, now)?;
        let text = report.text();
        assert!(text.contains("Sequenznummer 3") && text.contains("Sequenznummer 6"));
        assert!(text.contains("nicht hilfreich"));
        for source in [&correction, &assessment] {
            assert!(!text.contains(source.user_message.as_str()));
            assert!(!text.contains(&source.witness.to_string()));
        }
        assert!(!text.contains(body.trim()) && !text.contains(code.as_str()));
        assert_eq!(
            json!(report),
            json!({
                "version": 1, "action": "inspect", "instance": "fixture-personal-uia",
                "device": "fixture-device", "fact": name, "revision": 1,
                "expires_at": send.expires_at, "authorization": "matches",
                "corrections_opted_in": true, "local_artifacts": "present",
                "correction_sequence": 3, "feedback_sequence": 6, "feedback": "unhelpful"
            })
        );
        let hidden = |grant, at, status: &str| -> TestResult {
            let report = read(grant, at)?;
            let text = report.text();
            assert!(!text.contains("Sequenznummer") && !text.contains("hilfreich"));
            let value = json!(report);
            assert_eq!(value["authorization"], status);
            for field in ["correction_sequence", "feedback_sequence", "feedback"] {
                assert!(value.get(field).is_none());
            }
            Ok(())
        };
        hidden(None, now, "blocked")?;
        hidden(binding, latest.expires_at, "expired")?;
        let retired = latest.revoke(some_or(latest.revision.checked_add(1), "revocation")?);
        publish(&instance, &path, Some(&latest), &retired, None).map_err(ctx("revoke"))?;
        hidden(binding, now, "revoked")?;
        Ok(())
    }

    #[test]
    fn incomplete_forget_leaves_a_revoked_tombstone_and_can_be_retried() -> TestResult {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = root.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let body = "Fixture fact.\n";
        let record =
            test_fact_record(&uia, &member, &send, "resume-forget", body, NonZeroU64::MIN)?;
        publish(&instance, &path, None, &record, Some(body)).map_err(ctx("publish fixture"))?;
        let selected = open_fact_store(&path, &record)
            .map_err(ctx("selected store"))?
            .path_for(&record.fact_name)
            .map_err(ctx("selected file"))?;
        let outside = path.join("unrelated-fixture");
        std::fs::write(&outside, b"unrelated copy").map_err(ctx("unrelated fixture"))?;
        std::fs::remove_file(&selected).map_err(ctx("replace selected file"))?;
        symlink(&outside, &selected).map_err(ctx("install unrelated alias"))?;

        let next = record.revoke(some_or(record.revision.checked_add(1), "next revision")?);
        assert!(matches!(
            forget(&instance, &path, &record, &next),
            Err(HostError::Storage(_))
        ));
        assert!(
            load_at(&instance, &member.device, &record.fact_name)
                .map_err(ctx("read tombstone"))?
                .is_some_and(|row| row == next)
        );
        assert!(open_fact_store(&path, &record).is_err());
        assert_eq!(
            std::fs::read(&outside).map_err(ctx("unrelated body"))?,
            b"unrelated copy"
        );
        let inspect = || -> TestResult<serde_json::Value> {
            let mounted = RecallDirectory::new(
                path.clone(),
                Arc::new(open_private(&path).map_err(ctx("reopen fixture"))?),
            );
            let report = super::super::inspect::project(
                &mounted,
                &uia,
                &member,
                &record.fact_name,
                None,
                Timestamp::now(),
            )
            .map_err(ctx("inspect revoked row"))?;
            serde_json::to_value(report).map_err(ctx("inspect cleanup status"))
        };
        let interrupted = inspect()?;
        assert_eq!(interrupted["authorization"], "revoked");
        assert_eq!(interrupted["local_artifacts"], "present");
        // Even if a caller reviewed an empty slot first, recheck under the
        // exclusive lock before accepting an unchanged tombstone.
        assert!(matches!(
            forget(&instance, &path, &next, &next),
            Err(HostError::Revoked)
        ));
        std::fs::remove_file(&selected).map_err(ctx("clear alias"))?;
        let retry = next.revoke(some_or(next.revision.checked_add(1), "retry revision")?);
        forget(&instance, &path, &next, &retry).map_err(ctx("reconcile cleanup"))?;
        let done = inspect()?;
        assert_eq!(done["authorization"], "revoked");
        assert_eq!(done["local_artifacts"], "none_found");
        let facts = some_or(selected.parent(), "fact directory")?;
        std::fs::remove_dir(facts).map_err(ctx("remove empty facts folder"))?;
        std::fs::write(facts, b"wrong type").map_err(ctx("unreadable generation"))?;
        assert_eq!(inspect()?["local_artifacts"], "unknown");
        assert_eq!(
            std::fs::read(&outside).map_err(ctx("unrelated body"))?,
            b"unrelated copy"
        );
        Ok(())
    }

    fn test_fact_record(
        uia: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        send: &PersonalUiaGrantState,
        name: &str,
        body: &str,
        revision: NonZeroU64,
    ) -> TestResult<MemoryRecord> {
        MemoryRecord::grant(
            uia,
            member,
            send,
            super::super::GrantDetails {
                fact_name: name.to_owned(),
                fact_digest: fact_text_projection_digest(FACT_DESCRIPTION, body)
                    .map_err(ctx("digest"))?,
                processor_route: "fixture-route".to_owned(),
                expires_at: send.expires_at,
            },
            revision,
        )
        .map_err(ctx("fact fixture"))
    }

    #[test]
    fn persists_only_exact_authority_and_reads_without_creating_state() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = directory
            .path()
            .canonicalize()
            .map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, now) = fixture().map_err(ctx("fixture authority"))?;
        let name = "fixture-fact";
        assert!(
            load(&path, &member.device, name)
                .map_err(ctx("preview read"))?
                .is_none()
        );
        assert!(!path.join(DIR).exists());

        let body = "Fixture fact text.\n";
        let record = MemoryRecord::grant(
            &uia,
            &member,
            &send,
            super::super::GrantDetails {
                fact_name: name.to_owned(),
                fact_digest: fact_text_projection_digest(FACT_DESCRIPTION, body)
                    .map_err(ctx("digest"))?,
                processor_route: "fixture-route".to_owned(),
                expires_at: now
                    .checked_add(SignedDuration::from_secs(300))
                    .map_err(ctx("deadline"))?,
            },
            NonZeroU64::MIN,
        )
        .map_err(ctx("draft grant"))?;
        publish(&instance, &path, None, &record, Some(body)).map_err(ctx("publish grant"))?;
        let persisted = some_or(
            load(&path, &member.device, name).map_err(ctx("read grant"))?,
            "grant",
        )?;
        assert!(record == persisted);
        assert!(persisted.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        let wrong_revision = some_or(NonZeroU64::MIN.checked_add(1), "next revision")?;
        assert!(!persisted.permits(
            &uia,
            &member,
            wrong_revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        let mut replacement_member = member.clone();
        replacement_member.issued_revision += 1;
        assert!(!persisted.permits(
            &uia,
            &replacement_member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now,
        ));
        assert!(!persisted.permits(
            &uia,
            &member,
            send.revision,
            persisted.expires_at,
            "fixture-route",
            now,
        ));
        let mut other_member = member.clone();
        other_member.key_fingerprint = [3; 32];
        assert!(!persisted.permits(
            &uia,
            &other_member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        let mut other_conversation = uia.clone();
        other_conversation.canonical_session = SessionId::new();
        assert!(!persisted.permits(
            &other_conversation,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        assert!(!persisted.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "new-route",
            now
        ));
        assert!(!persisted.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            persisted.expires_at
        ));
        let mounted = RecallDirectory::new(
            path.clone(),
            Arc::new(
                instance
                    .try_clone()
                    .map_err(ctx("clone instance directory"))?,
            ),
        );
        let witnessed = mounted
            .with_current_disclosure(&member.device, name, |held| {
                assert!(held == &persisted);
                // The owner CLI must fail fast while a send-target authorization
                // holds the exact disclosure. It can retry after that decision.
                let revoke = held.revoke(wrong_revision);
                assert!(matches!(
                    publish(&instance, &path, Some(held), &revoke, None),
                    Err(HostError::Busy(_))
                ));
                Ok(())
            })
            .map_err(ctx("order exact memory read"))?;
        assert!(witnessed == persisted);
        let facts = mounted
            .open_facts(&persisted)
            .map_err(ctx("mount approved fact"))?;
        assert_eq!(
            fact_projection_digest(&record.binding_for_local_check(), &facts, name)
                .map_err(ctx("read approved fact"))?,
            record.fact_digest,
        );
        assert!(publish(&instance, &path, None, &record, Some(body)).is_err());
        let revoked = record.revoke(wrong_revision);
        publish(&instance, &path, Some(&record), &revoked, None)
            .map_err(ctx("revoke exact fact"))?;
        assert!(open_fact_store(&path, &record).is_err());
        assert!(open_fact_store(&path, &revoked).is_err());
        let retired = directory.path().join("retired-instance");
        let fixture = path.join("retarget-test");
        let original =
            private_child(&instance, "retarget-test").map_err(ctx("create retarget fixture"))?;
        let still_mounted = RecallDirectory::new(fixture.clone(), Arc::new(original));
        std::fs::rename(&fixture, &retired).map_err(ctx("retire original instance directory"))?;
        private_child(&instance, "retarget-test").map_err(ctx("install replacement fixture"))?;
        assert!(matches!(
            still_mounted.with_current_disclosure(&member.device, name, |_| {
                Err(HostError::Protocol(
                    "retargeted mount reached authority".into(),
                ))
            }),
            Err(HostError::Revoked)
        ));
        assert!(matches!(
            still_mounted.open_facts(&persisted),
            Err(HostError::Revoked)
        ));
        assert!(!revoked.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        Ok(())
    }

    fn categories(names: &[&str]) -> BTreeSet<String> {
        names.iter().copied().map(str::to_owned).collect()
    }

    fn standing_row(
        uia: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
    ) -> TestResult<StandingPersona> {
        StandingPersona::grant(
            uia,
            member,
            "fixture-route".to_owned(),
            BTreeSet::from([PreferenceScope::Converse, PreferenceScope::Plan]),
            categories(&["name", "language"]),
            revision,
        )
        .map_err(ctx("standing approval"))
    }

    #[test]
    fn standing_persona_covers_only_its_exact_purposes_fields_and_binding() -> TestResult {
        use PreferenceScope::{Converse, Explain, Instance, Plan};

        let (uia, member, _, _) = fixture().map_err(ctx("fixture authority"))?;
        let row = standing_row(&uia, &member, NonZeroU64::MIN)?;
        // The send grant is checked on every turn. Renewing it changes nothing here.
        let stored = serde_json::to_value(&row).map_err(ctx("encode approval"))?;
        for absent in ["send_revision", "send_expires_at", "expires_at"] {
            assert!(stored.get(absent).is_none());
        }
        let reviewed = categories(&["name", "language"]);
        let route = "fixture-route";
        assert!(row.permits(&uia, &member, route, Converse, &reviewed));
        assert!(row.permits(&uia, &member, route, Plan, &categories(&["name"])));
        for (purpose, fields) in [
            (Explain, reviewed.clone()),
            (Converse, categories(&["name", "humor"])),
            (Converse, BTreeSet::new()),
        ] {
            assert!(!row.permits(&uia, &member, route, purpose, &fields));
        }
        assert!(!row.permits(&uia, &member, "other-route", Converse, &reviewed));
        let mut renewed = member.clone();
        renewed.issued_revision += 1;
        assert!(!row.permits(&uia, &renewed, route, Converse, &reviewed));
        let mut changed = uia.clone();
        changed.definition.digest = ContentDigest::of(b"another definition");
        assert!(!row.permits(&changed, &member, route, Converse, &reviewed));
        let revoked = row.revoke(some_or(row.revision.checked_add(1), "next revision")?);
        assert!(!revoked.permits(&uia, &member, route, Converse, &reviewed));

        for (purposes, fields) in [
            (BTreeSet::new(), reviewed.clone()),
            (BTreeSet::from([Instance]), reviewed.clone()),
            (BTreeSet::from([Converse]), BTreeSet::new()),
        ] {
            assert!(
                StandingPersona::grant(
                    &uia,
                    &member,
                    route.to_owned(),
                    purposes,
                    fields,
                    NonZeroU64::MIN,
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn standing_persona_outlasts_a_pause_but_no_other_model_or_destination() -> TestResult {
        use PreferenceScope::{Converse, Plan};

        let (mut uia, member, _, _) = fixture().map_err(ctx("fixture authority"))?;
        let mut config = StandingContext::test_config().map_err(ctx("fixture configuration"))?;
        let route = |config: &harw_config::ResolvedConfig, uia: &PersonalUiaRecord| {
            let model = some_or(uia.model_route.as_ref(), "model route")?;
            processor_route_for_config(config, &model.provider, &model.model, uia.config_revision)
                .map_err(ctx("processor route"))
        };
        let reviewed = categories(&["name"]);
        let row = StandingPersona::grant(
            &uia,
            &member,
            route(&config, &uia)?,
            BTreeSet::from([Converse]),
            reviewed.clone(),
            NonZeroU64::MIN,
        )
        .map_err(ctx("standing approval"))?;

        // A pause and a resume are two revisions.
        uia.config_revision = some_or(uia.config_revision.checked_add(2), "later revision")?;
        let current = route(&config, &uia)?;
        assert!(!row.permits(&uia, &member, &current, Converse, &reviewed));
        assert!(row.permits_installed(&uia, &member, &config, &current, Converse, &reviewed));

        // The stored form stays as it was and works after a restart.
        let stored = serde_json::to_value(&row).map_err(ctx("encode approval"))?;
        let names = some_or(stored.as_object(), "stored approval")?;
        assert_eq!(names.len(), 17);
        let loaded: StandingPersona =
            serde_json::from_value(stored).map_err(ctx("decode approval"))?;
        assert!(loaded.permits_installed(&uia, &member, &config, &current, Converse, &reviewed));

        for (purpose, fields) in [
            (Plan, reviewed.clone()),
            (Converse, categories(&["name", "language"])),
            (Converse, BTreeSet::new()),
        ] {
            assert!(!row.permits_installed(&uia, &member, &config, &current, purpose, &fields));
        }
        // The passed route must be the current one of this configuration.
        let earlier = row.processor_route.as_str();
        assert!(!row.permits_installed(&uia, &member, &config, earlier, Converse, &reviewed));
        let revoked = row.revoke(some_or(row.revision.checked_add(1), "next revision")?);
        assert!(!revoked.permits_installed(&uia, &member, &config, &current, Converse, &reviewed));
        let mut other = member.clone();
        other.key_fingerprint = [9; 32];
        assert!(!row.permits_installed(&uia, &other, &config, &current, Converse, &reviewed));

        let mut changed = uia.clone();
        some_or(changed.model_route.as_mut(), "model route")?.model = ModelId::from("other-model");
        let moved = route(&config, &changed)?;
        assert!(!row.permits_installed(&changed, &member, &config, &moved, Converse, &reviewed));
        let provider = some_or(config.providers.get_mut("fixture-provider"), "provider")?;
        provider.base_url = "https://elsewhere.invalid/v1".to_owned();
        let moved = route(&config, &uia)?;
        assert!(!row.permits_installed(&uia, &member, &config, &moved, Converse, &reviewed));
        Ok(())
    }

    #[test]
    fn standing_persona_is_replaced_only_by_its_reviewed_successor() -> TestResult {
        let local = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = local.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let persona = crate::personal_uia_persona::current(&instance, &uia)
            .map_err(ctx("current Persona"))?;
        let row = standing_row(&uia, &member, NonZeroU64::MIN)?;
        let revoked = row.revoke(some_or(row.revision.checked_add(1), "next revision")?);
        let load = || load_standing(&instance, &member.device).map_err(ctx("load approval"));
        assert!(load()?.is_none());
        assert!(publish_standing(&instance, &path, Some(&row), &revoked).is_err());
        publish_standing(&instance, &path, None, &row).map_err(ctx("publish approval"))?;
        assert!(publish_standing(&instance, &path, None, &row).is_err());
        assert!(load()?.as_ref() == Some(&row));

        let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        let checks = std::cell::Cell::new(0);
        let held = |current: &StandingPersona| {
            assert!(current == &row);
            checks.set(checks.get() + 1);
            assert!(matches!(
                publish_standing(&instance, &path, Some(&row), &revoked),
                Err(HostError::Busy(_)),
            ));
            Ok(())
        };
        mounted
            .revalidate_standing_persona(&uia, &persona, &row, held)
            .map_err(ctx("held approval"))?;
        let mismatched = crate::personal_uia_persona::Snapshot {
            revision: persona.revision + 1,
            fields: persona.fields.clone(),
        };
        assert!(
            mounted
                .revalidate_standing_persona(&uia, &mismatched, &row, held)
                .is_err()
        );
        publish_standing(&instance, &path, Some(&row), &revoked)
            .map_err(ctx("withdraw approval"))?;
        assert!(load()?.as_ref() == Some(&revoked));
        for expected in [&row, &revoked] {
            assert!(
                mounted
                    .revalidate_standing_persona(&uia, &persona, expected, held)
                    .is_err()
            );
        }
        assert_eq!(checks.get(), 1);

        // A memory row has another shape and its slot name is refused.
        assert!(!valid_fact_name(PERSONA_STANDING_SLOT));
        assert!(slot_name(&member.device, PERSONA_STANDING_SLOT).is_err());
        let timed = MemoryRecord::grant(
            &uia,
            &member,
            &send,
            super::super::GrantDetails {
                fact_name: PERSONA_STANDING_SLOT.to_owned(),
                fact_digest: ContentDigest::of(b"fixture Persona"),
                processor_route: "fixture-route".to_owned(),
                expires_at: send.expires_at,
            },
            NonZeroU64::MIN,
        )
        .map_err(ctx("misplaced grant"))?;
        assert!(publish(&instance, &path, None, &timed, None).is_err());
        assert!(load_at(&instance, &member.device, PERSONA_STANDING_SLOT).is_err());
        assert!(load()?.as_ref() == Some(&revoked));

        let file = path
            .join(DIR)
            .join(standing_name(&member.device).map_err(ctx("standing slot"))?);
        std::fs::write(&file, b"{}").map_err(ctx("damage approval"))?;
        assert!(load_standing(&instance, &member.device).is_err());
        Ok(())
    }

    fn context_row(
        uia: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
    ) -> TestResult<StandingContext> {
        StandingContext::grant(
            uia,
            member,
            "fixture-route".to_owned(),
            BTreeSet::from([ContextField::Goals, ContextField::Work]),
            NonZeroU64::MIN,
        )
        .map_err(ctx("context approval"))
    }

    #[test]
    fn a_context_approval_is_replaced_only_by_its_reviewed_successor() -> TestResult {
        let local = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = local.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        let (uia, member, _, _) = fixture().map_err(ctx("fixture authority"))?;
        let device = &member.device;
        let load = || StandingContext::load(&instance, device).map_err(ctx("load approval"));
        let publish = |expected: Option<&StandingContext>, next: &StandingContext| {
            StandingContext::publish(&instance, &path, expected, next)
        };
        let after = |row: &StandingContext| some_or(row.revision.checked_add(1), "next revision");

        let row = context_row(&uia, &member)?;
        let off = row.switched(after(&row)?, true);
        assert!(load()?.is_none());
        assert!(publish(Some(&row), &off).is_err());
        publish(None, &row).map_err(ctx("publish approval"))?;
        assert!(load()?.as_ref() == Some(&row));
        // Neither the first revision again nor a skipped or repeated one.
        assert!(publish(None, &row).is_err());
        assert!(publish(Some(&row), &row.switched(row.revision, true)).is_err());
        assert!(publish(Some(&row), &row.switched(after(&off)?, true)).is_err());
        let mut elsewhere = off.clone();
        elsewhere.device = DeviceId::from_str("another-device");
        assert!(publish(Some(&row), &elsewhere).is_err());

        // A reply holds the approval, so a change is refused until it is stored.
        let held = mounted
            .with_current_context(device, |current| {
                assert!(current == &row);
                assert!(matches!(publish(Some(&row), &off), Err(HostError::Busy(_))));
                Ok(())
            })
            .map_err(ctx("held approval"))?;
        assert!(held == row);

        publish(Some(&row), &off).map_err(ctx("pause"))?;
        assert!(publish(Some(&row), &off).is_err());
        let on = off.switched(after(&off)?, false);
        publish(Some(&off), &on).map_err(ctx("resume"))?;
        let revoked = on.revoke(after(&on)?);
        publish(Some(&on), &revoked).map_err(ctx("revoke"))?;
        assert!(load()?.as_ref() == Some(&revoked));

        let file = path
            .join(DIR)
            .join(context_name(device).map_err(ctx("context slot"))?);
        std::fs::write(&file, b"{}").map_err(ctx("damage approval"))?;
        assert!(StandingContext::load(&instance, device).is_err());
        let checked = std::cell::Cell::new(false);
        assert!(
            mounted
                .with_current_context(device, |_| {
                    checked.set(true);
                    Ok(())
                })
                .is_err()
        );
        assert!(!checked.get());
        assert!(publish(None, &row).is_err());
        Ok(())
    }

    #[test]
    fn context_and_persona_approvals_never_stand_in_for_each_other() -> TestResult {
        let (uia, member, _, _) = fixture().map_err(ctx("fixture authority"))?;
        for persona_first in [true, false] {
            let local = tempfile::tempdir().map_err(ctx("fixture directory"))?;
            let path = local.path().canonicalize().map_err(ctx("fixture path"))?;
            let instance = Arc::new(open_private(&path).map_err(ctx("private directory"))?);
            let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));
            if persona_first {
                publish_test_standing(&instance, &path, &uia, &member)
                    .map_err(ctx("persona approval"))?;
            } else {
                StandingContext::publish(&instance, &path, None, &context_row(&uia, &member)?)
                    .map_err(ctx("context approval"))?;
            }
            let context = mounted.with_current_context(&member.device, |_| Ok(()));
            let persona = mounted.with_current_standing(&member.device, |_| Ok(()));
            assert_eq!(context.is_ok(), !persona_first);
            assert_eq!(persona.is_ok(), persona_first);
            for missing in [context.err(), persona.err()].into_iter().flatten() {
                assert!(matches!(missing, HostError::NotFound));
            }
        }
        assert!(!valid_fact_name(CONTEXT_SLOT));
        assert!(slot_name(&member.device, CONTEXT_SLOT).is_err());
        Ok(())
    }

    #[test]
    fn an_excluded_conversation_or_an_unreadable_choice_gives_no_context() -> TestResult {
        let local = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = local.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));
        let (uia, member, _, _) = fixture().map_err(ctx("fixture authority"))?;
        let row = context_row(&uia, &member)?;
        StandingContext::publish(&instance, &path, None, &row).map_err(ctx("approval"))?;
        let choose = |bytes: String| {
            write_atomic_at_with_outcome(
                instance.as_fd(),
                OsStr::new(".personal-conversation-memory.json"),
                bytes.as_bytes(),
                AtomicWriteOptions::private(),
            )
            .map(|_| ())
            .map_err(ctx("conversation choice"))
        };
        let excluded = |session: &SessionId| {
            serde_json::json!({ "version": 1, "excluded": [session] }).to_string()
        };
        for (choice, allowed) in [
            (excluded(&SessionId::new()), true),
            (excluded(&uia.canonical_session), false),
            ("{".to_owned(), false),
        ] {
            choose(choice)?;
            let checked = std::cell::Cell::new(false);
            let read = mounted.with_current_context(&member.device, |_| {
                checked.set(true);
                Ok(())
            });
            assert_eq!(read.is_ok(), allowed);
            assert_eq!(checked.get(), allowed);
        }
        Ok(())
    }

    #[test]
    fn a_setup_disclosure_has_its_own_place() -> TestResult {
        let device = DeviceId::from_str("owner-device");
        let own = slot_name(&device, SETUP_DISCLOSURE_SLOT).map_err(ctx("setup slot"))?;
        assert!(!valid_fact_name(SETUP_DISCLOSURE_SLOT));
        assert_ne!(
            own,
            slot_name(&device, PERSONA_DISCLOSURE_SLOT).map_err(ctx("persona slot"))?
        );
        assert_ne!(
            own,
            slot_name(&device, "calendar").map_err(ctx("fact slot"))?
        );
        Ok(())
    }

    #[test]
    fn persona_uses_an_exact_revocable_disclosure_without_fact_content() -> TestResult {
        let local = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = local.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, now) = fixture().map_err(ctx("fixture authority"))?;
        assert!(!valid_fact_name(PERSONA_DISCLOSURE_SLOT));
        let projection = ContentDigest::of(b"exact persona JSON");
        let record = MemoryRecord::grant(
            &uia,
            &member,
            &send,
            super::super::GrantDetails {
                fact_name: PERSONA_DISCLOSURE_SLOT.to_owned(),
                fact_digest: projection,
                processor_route: "fixture-route".to_owned(),
                expires_at: now
                    .checked_add(SignedDuration::from_secs(300))
                    .map_err(ctx("deadline"))?,
            },
            NonZeroU64::MIN,
        )
        .map_err(ctx("draft owner grant"))?;
        assert!(publish(&instance, &path, None, &record, Some("unreviewed input")).is_err());
        publish(&instance, &path, None, &record, None)
            .map_err(ctx("publish projection binding"))?;
        assert!(
            !path
                .join(DIR)
                .join(record.generation().map_err(ctx("reserved generation"))?)
                .exists()
        );
        assert!(open_fact_store(&path, &record).is_err());
        let reopened = RecallDirectory::new(
            path.clone(),
            Arc::new(instance.try_clone().map_err(ctx("directory"))?),
        );
        let snapshot = reopened
            .with_current_disclosure(&member.device, PERSONA_DISCLOSURE_SLOT, |row| {
                if row.fact_digest != projection
                    || !row.permits(
                        &uia,
                        &member,
                        send.revision,
                        send.expires_at,
                        "fixture-route",
                        now,
                    )
                {
                    return Err(HostError::Revoked);
                }
                Ok(())
            })
            .map_err(ctx("read exact projection binding"))?;
        assert!(snapshot == record);
        let revoked = record.revoke(some_or(record.revision.checked_add(1), "next revision")?);
        publish(&instance, &path, Some(&record), &revoked, None)
            .map_err(ctx("revoke projection"))?;
        assert!(
            reopened
                .with_current_disclosure(&member.device, PERSONA_DISCLOSURE_SLOT, |row| {
                    if row.permits(
                        &uia,
                        &member,
                        send.revision,
                        send.expires_at,
                        "fixture-route",
                        now,
                    ) {
                        Ok(())
                    } else {
                        Err(HostError::Revoked)
                    }
                })
                .is_err()
        );
        Ok(())
    }
}

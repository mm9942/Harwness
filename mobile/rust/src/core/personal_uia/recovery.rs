//! Platform-local process recovery for a confirmed selection and one lookup.

use std::sync::Arc;

use super::{
    MobilePersonalUiaReceipt, MobilePersonalUiaSelection, MobilePersonalUiaVisit, unavailable,
};
use crate::{MobileCore, MobileError, ServerProfile};

#[cfg(feature = "onion")]
use harw_node_transport::LocalNode;
#[cfg(feature = "onion")]
use harw_protocol::uia::{AssistantInstanceRef, AssistantThreadId, DefinitionRef};
#[cfg(feature = "onion")]
use harw_session_remote::AssistantReceiptRecoveryScope;
#[cfg(feature = "onion")]
use harw_types::{ContentDigest, ThreadId};
#[cfg(feature = "onion")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "onion")]
use std::num::NonZeroU64;

/// Freshly verified selection and optional read-only receipt after local recovery.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaRecovery {
    pub visit: Arc<MobilePersonalUiaVisit>,
    pub pending: Option<Arc<MobilePersonalUiaReceipt>>,
}

#[cfg(feature = "onion")]
const VERSION: u8 = 1;
#[cfg(feature = "onion")]
const MAX_RECOVERY_BYTES: usize = 8192;

#[cfg(feature = "onion")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u8,
    profile: ContentDigest,
    device: ContentDigest,
    source: ContentDigest,
    instance: AssistantInstanceRef,
    definition: DefinitionRef,
    config_revision: NonZeroU64,
    pending: Option<String>,
    /// The named conversation of `pending`. It only selects where the message
    /// belongs. An older app refuses a document that contains it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<AssistantThreadId>,
}

#[cfg(feature = "onion")]
impl Checkpoint {
    fn decode(
        bytes: &[u8],
        profile: ContentDigest,
        device: ContentDigest,
    ) -> Result<Self, MobileError> {
        if bytes.is_empty() || bytes.len() > MAX_RECOVERY_BYTES {
            return Err(unavailable());
        }
        let checkpoint: Self = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
        if checkpoint.version != VERSION
            || checkpoint.profile != profile
            || checkpoint.device != device
            || checkpoint.pending.as_ref().is_some_and(|pending| {
                pending.is_empty()
                    || pending.len() > AssistantReceiptRecoveryScope::MAX_CHECKPOINT_BYTES
            })
            || (checkpoint.thread.is_some() && checkpoint.pending.is_none())
        {
            return Err(unavailable());
        }
        checkpoint.instance.validate().map_err(|_| unavailable())?;
        checkpoint
            .definition
            .validate()
            .map_err(|_| unavailable())?;
        Ok(checkpoint)
    }

    fn selection_only(bytes: &[u8], profile: ContentDigest, device: ContentDigest) -> bool {
        let Ok(checkpoint) = Self::decode(bytes, profile, device) else {
            return false;
        };
        // Only the exact format emitted by the local encoder can be replaced
        // without recovery. In particular, serde also maps a missing field to None.
        checkpoint.pending.is_none()
            && serde_json::to_vec(&checkpoint).is_ok_and(|encoded| encoded.as_slice() == bytes)
    }

    fn instance_id(bytes: &[u8], profile: ContentDigest, device: ContentDigest) -> Option<String> {
        let checkpoint = Self::decode(bytes, profile, device).ok()?;
        Some(checkpoint.instance.key.instance_id.as_str().to_owned())
    }

    fn pending_thread(&self) -> Result<Option<ThreadId>, MobileError> {
        self.thread
            .as_ref()
            .map(|thread| ThreadId::try_from_str(thread.as_str()).map_err(|_| unavailable()))
            .transpose()
    }

    fn permits_epoch_reauthorization(&self, instance: &AssistantInstanceRef) -> bool {
        instance.key == self.instance.key
            && instance.coordinator.node == self.instance.coordinator.node
            && instance.coordinator.key_fingerprint == self.instance.coordinator.key_fingerprint
            && instance.coordinator.epoch > self.instance.coordinator.epoch
    }

    fn matches(
        &self,
        instance: &AssistantInstanceRef,
        definition: &DefinitionRef,
        config_revision: NonZeroU64,
        source: ContentDigest,
    ) -> bool {
        &self.instance == instance
            && &self.definition == definition
            && self.config_revision == config_revision
            && self.source == source
    }
}

#[cfg(feature = "onion")]
pub(super) fn device_digest(local: &LocalNode) -> ContentDigest {
    let identity = &local.identity;
    let key = ContentDigest::of(&identity.public_key);
    let mut bytes = b"harw.android.personal-uia.local-device/v1\0".to_vec();
    bytes.extend_from_slice(key.as_bytes());
    bytes.extend_from_slice(identity.node_id.as_str().as_bytes());
    ContentDigest::of(&bytes)
}

#[cfg(feature = "onion")]
pub(super) fn profile_digest(profile: &ServerProfile) -> Result<ContentDigest, MobileError> {
    let mut bytes = b"harw.android.personal-uia.local-profile/v1\0".to_vec();
    serde_json::to_writer(&mut bytes, profile).map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&bytes))
}

#[uniffi::export]
impl MobileCore {
    /// Local inspection only. This never opens a visit or authorizes a request.
    pub fn personal_uia_recovery_is_selection_only(
        &self,
        expected_profile: ServerProfile,
        document: Vec<u8>,
    ) -> bool {
        #[cfg(feature = "onion")]
        {
            profile_digest(&expected_profile).is_ok_and(|profile| {
                Checkpoint::selection_only(&document, profile, device_digest(&self.local))
            })
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, document);
            false
        }
    }

    /// Recorded assistant of a document for exactly this profile and device,
    /// also while a lookup is pending. Local inspection only: this opens no
    /// visit and grants nothing.
    pub fn personal_uia_recovery_instance_id(
        &self,
        expected_profile: ServerProfile,
        document: Vec<u8>,
    ) -> Option<String> {
        #[cfg(feature = "onion")]
        {
            let profile = profile_digest(&expected_profile).ok()?;
            Checkpoint::instance_id(&document, profile, device_digest(&self.local))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, document);
            None
        }
    }

    /// Encode locally reviewed state. The caller must seal it for this
    /// installation before writing it to disk, prior to dispatch if possible.
    pub fn encode_personal_uia_recovery(
        &self,
        expected_profile: ServerProfile,
        selection: Arc<MobilePersonalUiaSelection>,
        pending: Option<Arc<MobilePersonalUiaReceipt>>,
    ) -> Result<Vec<u8>, MobileError> {
        #[cfg(feature = "onion")]
        {
            let device = device_digest(&self.local);
            if selection.discovery_link.is_some()
                || selection.profile != expected_profile
                || selection.recovery_device != device
            {
                return Err(unavailable());
            }
            let thread = pending
                .as_ref()
                .and_then(|receipt| receipt.thread.as_ref())
                .map(|thread| AssistantThreadId::parse(thread.as_str()))
                .transpose()
                .map_err(|_| unavailable())?;
            let pending = pending
                .map(|receipt| {
                    if receipt.profile != expected_profile
                        || receipt.expected != selection.expected
                        || receipt.config_revision != selection.config_revision
                        || receipt.definition != selection.definition
                    {
                        return Err(unavailable());
                    }
                    let bytes = receipt
                        .handle
                        .encode_recovery_checkpoint(
                            &selection.expected,
                            selection.config_revision,
                            selection.recovery_source,
                        )
                        .map_err(|_| unavailable())?;
                    String::from_utf8(bytes).map_err(|_| unavailable())
                })
                .transpose()?;
            let bytes = serde_json::to_vec(&Checkpoint {
                version: VERSION,
                profile: profile_digest(&expected_profile)?,
                device,
                source: selection.recovery_source,
                instance: selection.expected.clone(),
                definition: selection.definition.clone(),
                config_revision: selection.config_revision,
                pending,
                thread,
            })
            .map_err(|_| unavailable())?;
            if bytes.len() > MAX_RECOVERY_BYTES {
                return Err(unavailable());
            }
            Ok(bytes)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection, pending);
            Err(unavailable())
        }
    }

    /// Restore only after a fresh authenticated presentation confirms the
    /// recorded coordinator, definition, configuration and route/device binding.
    pub async fn restore_personal_uia_recovery(
        &self,
        expected_profile: ServerProfile,
        document: Vec<u8>,
    ) -> Result<MobilePersonalUiaRecovery, MobileError> {
        #[cfg(feature = "onion")]
        {
            let checkpoint = Checkpoint::decode(
                &document,
                profile_digest(&expected_profile)?,
                device_digest(&self.local),
            )?;
            let visit = self
                .open_personal_uia_ref(expected_profile.clone(), checkpoint.instance.clone())
                .await?;
            if !visit.reader.current()
                || !checkpoint.matches(
                    &visit.reader.expected,
                    &visit.definition,
                    visit.config_revision,
                    visit.recovery_scope.binding_digest(),
                )
            {
                return Err(unavailable());
            }
            let pending = restore_pending(
                &expected_profile,
                &visit,
                checkpoint.pending.as_deref(),
                checkpoint.pending_thread()?,
            )?;
            Ok(MobilePersonalUiaRecovery { visit, pending })
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, document);
            Err(unavailable())
        }
    }

    /// Explicitly reverify the same pinned instance after a coordinator restart.
    /// Pending request identity is retained solely for an explicit status read.
    pub async fn reauthorize_personal_uia_recovery(
        &self,
        expected_profile: ServerProfile,
        document: Vec<u8>,
    ) -> Result<MobilePersonalUiaRecovery, MobileError> {
        #[cfg(feature = "onion")]
        {
            let checkpoint = Checkpoint::decode(
                &document,
                profile_digest(&expected_profile)?,
                device_digest(&self.local),
            )?;
            let epoch = self.shared.state().active()?.backend.host_epoch();
            let expected = super::refresh_personal_instance(&checkpoint.instance, epoch)?;
            if !checkpoint.permits_epoch_reauthorization(&expected) {
                return Err(unavailable());
            }
            let visit = self
                .open_personal_uia_ref(expected_profile.clone(), expected)
                .await?;
            if !visit.reader.current()
                || !checkpoint.permits_epoch_reauthorization(&visit.reader.expected)
                || checkpoint.source != visit.recovery_scope.binding_digest()
                || checkpoint.config_revision != visit.config_revision
                || checkpoint.definition != visit.definition
            {
                return Err(unavailable());
            }
            let pending = restore_pending(
                &expected_profile,
                &visit,
                checkpoint.pending.as_deref(),
                checkpoint.pending_thread()?,
            )?;
            Ok(MobilePersonalUiaRecovery { visit, pending })
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, document);
            Err(unavailable())
        }
    }

    /// Retain the original in-memory receipt after an explicit selection
    /// verification. The returned receipt is lookup-only and has no work export.
    pub fn reauthorize_personal_uia_receipt(
        &self,
        expected_profile: ServerProfile,
        visit: Arc<MobilePersonalUiaVisit>,
        pending: Arc<MobilePersonalUiaReceipt>,
    ) -> Result<Option<Arc<MobilePersonalUiaReceipt>>, MobileError> {
        #[cfg(feature = "onion")]
        {
            let current = &visit.reader.expected;
            if pending.expected == *current {
                return Ok(None);
            }
            if !visit.reader.current()
                || !pending.is_recoverable()
                || pending.profile != expected_profile
                || visit.reader.profile.profile != expected_profile
                || pending.expected.key != current.key
                || pending.expected.coordinator.node != current.coordinator.node
                || pending.expected.coordinator.key_fingerprint
                    != current.coordinator.key_fingerprint
                || pending.expected.coordinator.epoch >= current.coordinator.epoch
                || pending.config_revision != visit.config_revision
                || pending.definition != visit.definition
            {
                return Err(unavailable());
            }
            let bytes = pending
                .handle
                .encode_recovery_checkpoint(
                    &pending.expected,
                    pending.config_revision,
                    visit.recovery_scope.binding_digest(),
                )
                .map_err(|_| unavailable())?;
            let checkpoint = std::str::from_utf8(&bytes).map_err(|_| unavailable())?;
            restore_pending(
                &expected_profile,
                &visit,
                Some(checkpoint),
                pending.thread.clone(),
            )
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, visit, pending);
            Err(unavailable())
        }
    }
}

#[cfg(feature = "onion")]
fn restore_pending(
    profile: &ServerProfile,
    visit: &MobilePersonalUiaVisit,
    bytes: Option<&str>,
    thread: Option<ThreadId>,
) -> Result<Option<Arc<MobilePersonalUiaReceipt>>, MobileError> {
    let Some(bytes) = bytes else { return Ok(None) };
    let expected = &visit.reader.expected;
    let revision = visit.config_revision;
    let scope = &visit.recovery_scope;
    let handle = scope
        .restore(expected, revision, bytes.as_bytes())
        .or_else(|_| scope.restore_after_reselection(expected, revision, bytes.as_bytes()))
        .map_err(|_| unavailable())?;
    Ok(Some(Arc::new(MobilePersonalUiaReceipt {
        profile: profile.clone(),
        expected: expected.clone(),
        config_revision: revision,
        definition: visit.definition.clone(),
        handle,
        cycle: None,
        thread,
    })))
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn checkpoint_requires_exact_local_and_verified_configuration()
    -> Result<(), Box<dyn std::error::Error>> {
        let profile = ContentDigest::of(b"profile");
        let device = ContentDigest::of(b"device");
        let source = ContentDigest::of(b"managed route");
        let instance: AssistantInstanceRef = serde_json::from_value(json!({
            "key": {
                "scope": {
                    "issuer": "fixture",
                    "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "fixture-tenant",
                    "user_id": "fixture-owner",
                },
                "instance_id": "fixture-assistant",
            },
            "coordinator": {
                "node": "fixture",
                "key_fingerprint": vec![2; 32],
                "epoch": 1,
            },
        }))?;
        let definition = DefinitionRef {
            id: "fixture-definition".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"fixture definition"),
        };
        let revision = NonZeroU64::MIN;
        let checkpoint = Checkpoint {
            version: VERSION,
            profile,
            device,
            source,
            instance,
            definition,
            config_revision: revision,
            pending: None,
            thread: None,
        };
        let bytes = serde_json::to_vec(&checkpoint)?;
        assert!(Checkpoint::selection_only(&bytes, profile, device));
        assert!(!Checkpoint::selection_only(&bytes, device, profile));
        assert!(!Checkpoint::selection_only(
            &bytes[..bytes.len() - 1],
            profile,
            device
        ));
        let recorded = Some("fixture-assistant");
        assert_eq!(
            Checkpoint::instance_id(&bytes, profile, device).as_deref(),
            recorded
        );
        for (document, profile, device) in [
            (&bytes[..], ContentDigest::of(b"other profile"), device),
            (&bytes[..], profile, ContentDigest::of(b"other device")),
            (&bytes[..bytes.len() - 1], profile, device),
        ] {
            assert_eq!(Checkpoint::instance_id(document, profile, device), None);
        }
        let mut protected = Checkpoint::decode(&bytes, profile, device)?;
        protected.pending = Some("opaque-lookup".into());
        let pending = serde_json::to_vec(&protected)?;
        assert!(!Checkpoint::selection_only(&pending, profile, device));
        assert_eq!(
            Checkpoint::instance_id(&pending, profile, device).as_deref(),
            recorded
        );
        // A document without a named conversation keeps its earlier bytes.
        assert!(!std::str::from_utf8(&pending)?.contains("thread"));
        protected.thread = Some(AssistantThreadId::parse("fixture-thread")?);
        let threaded = serde_json::to_vec(&protected)?;
        assert!(!Checkpoint::selection_only(&threaded, profile, device));
        let named = Checkpoint::decode(&threaded, profile, device)?;
        assert_eq!(
            named.pending_thread()?.as_ref().map(ThreadId::as_str),
            Some("fixture-thread")
        );
        assert_eq!(serde_json::to_vec(&named)?, threaded);
        // A conversation without an open message is no known document.
        protected.pending = None;
        let orphan = serde_json::to_vec(&protected)?;
        assert!(Checkpoint::decode(&orphan, profile, device).is_err());
        let missing = std::str::from_utf8(&bytes)?.replace(",\"pending\":null", "");
        assert!(!Checkpoint::selection_only(
            missing.as_bytes(),
            profile,
            device
        ));
        let decoded = Checkpoint::decode(&bytes, profile, device)?;
        assert!(decoded.matches(
            &checkpoint.instance,
            &checkpoint.definition,
            revision,
            source
        ));
        assert!(Checkpoint::decode(&bytes, ContentDigest::of(b"other profile"), device).is_err());
        assert!(Checkpoint::decode(&bytes, profile, ContentDigest::of(b"other device")).is_err());
        assert!(Checkpoint::decode(&vec![b' '; MAX_RECOVERY_BYTES + 1], profile, device).is_err());
        assert!(!decoded.matches(
            &checkpoint.instance,
            &checkpoint.definition,
            revision,
            ContentDigest::of(b"pinned route")
        ));
        let mut changed_definition = checkpoint.definition.clone();
        changed_definition.digest = ContentDigest::of(b"replaced definition");
        assert!(!decoded.matches(&checkpoint.instance, &changed_definition, revision, source));
        let next = revision.checked_add(1).ok_or("next revision")?;
        assert!(!decoded.matches(&checkpoint.instance, &checkpoint.definition, next, source));
        let mut changed_instance = checkpoint.instance.clone();
        changed_instance.coordinator.epoch = next;
        assert!(!decoded.matches(&changed_instance, &checkpoint.definition, revision, source));
        assert!(decoded.permits_epoch_reauthorization(&changed_instance));
        changed_instance.coordinator.key_fingerprint = [9; 32];
        assert!(!decoded.permits_epoch_reauthorization(&changed_instance));
        changed_instance.coordinator.key_fingerprint =
            checkpoint.instance.coordinator.key_fingerprint;
        assert!(!decoded.permits_epoch_reauthorization(&checkpoint.instance));
        changed_instance.coordinator.epoch = revision;
        changed_instance.coordinator.key_fingerprint = [3; 32];
        assert!(!decoded.matches(&changed_instance, &checkpoint.definition, revision, source));
        let mut malformed = serde_json::to_value(&checkpoint)?;
        malformed["text"] = json!("unexpected raw content");
        assert!(Checkpoint::decode(&serde_json::to_vec(&malformed)?, profile, device).is_err());
        Ok(())
    }
}

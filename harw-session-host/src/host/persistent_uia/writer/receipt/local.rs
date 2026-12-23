//! Read a completed request from the local owner's canonical transcript.

use std::{fs::File, os::unix::fs::MetadataExt as _};

use harw_fsutil::{ensure_owned_directory, open_dir_nofollow};
use harw_session_store::TranscriptStore;
use harw_types::{ContentDigest, ItemId, SessionId, ThreadId};

use super::{
    MAX_TRANSCRIPT_BYTES, canonical_device_message_id, inspect, invalid_receipt, not_current,
    reader_permit,
};
use crate::{
    HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};

/// Exact originating send and completed pair. The text digest is over the
/// original submitted UTF-8 bytes.
#[derive(Clone, Copy)]
pub struct PersonalUiaReceiptRequest<'a> {
    pub client_request_id: &'a ItemId,
    pub user_message: &'a ItemId,
    pub assistant_message: &'a ItemId,
    pub text_digest: ContentDigest,
}

/// Stable checksum of one verified durable receipt and its exact local scope.
/// A separate live Owner decision is required to authorize a later effect.
pub struct CompletedPersonalUiaReceipt {
    witness_digest: ContentDigest,
    user_sequence: u64,
}

impl CompletedPersonalUiaReceipt {
    #[must_use]
    pub const fn witness_digest(&self) -> ContentDigest {
        self.witness_digest
    }

    /// The verified author item's durable transcript sequence.
    #[must_use]
    pub const fn user_sequence(&self) -> u64 {
        self.user_sequence
    }

    /// Like [`read_persistent_uia_completed_receipt`], for a send into a named
    /// conversation. Only a reserved session is read. The sequence counts in
    /// that conversation, and the witness also covers its session.
    ///
    /// # Errors
    /// As for the main conversation. A conversation without a reserved session
    /// is not found.
    pub fn read_in_thread(
        catalog: &PersonalUiaCatalog,
        record: &PersonalUiaRecord,
        transcripts: &TranscriptStore,
        owner: &VerifiedUserMembership,
        thread: &ThreadId,
        request: PersonalUiaReceiptRequest<'_>,
    ) -> Result<Self, HostError> {
        let session = catalog
            .thread_session(record, thread)?
            .ok_or(HostError::NotFound)?;
        read_completed(
            (catalog, record),
            transcripts,
            owner,
            Some(&session),
            request,
        )
    }
}

/// Verify an explicitly named completed send for the mounted local owner.
/// The trusted caller supplies the exact current catalog record, the private
/// transcript store for that instance and live authenticated membership.
/// Call this under the local Owner and profile fences and retain those fences
/// for a subsequent effect. This function validates provenance only.
///
/// # Errors
/// Rejects a different device, request, message pair, text, catalog revision,
/// or unconfirmed transcript. An incomplete receipt confers no authority.
pub fn read_persistent_uia_completed_receipt(
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    transcripts: &TranscriptStore,
    owner: &VerifiedUserMembership,
    request: PersonalUiaReceiptRequest<'_>,
) -> Result<CompletedPersonalUiaReceipt, HostError> {
    read_completed((catalog, record), transcripts, owner, None, request)
}

/// `named` is the session of a named conversation, None the main one.
fn read_completed(
    (catalog, record): (&PersonalUiaCatalog, &PersonalUiaRecord),
    transcripts: &TranscriptStore,
    owner: &VerifiedUserMembership,
    named: Option<&SessionId>,
    request: PersonalUiaReceiptRequest<'_>,
) -> Result<CompletedPersonalUiaReceipt, HostError> {
    let scope = &record.instance.scope;
    if owner.user_id != scope.user_id
        || owner.issued_revision == 0
        || scope.issuer != record.coordinator_node
        || scope.issuer_key_fingerprint != record.coordinator_key
        || catalog.read(&record.instance)?.as_ref() != Some(record)
    {
        return Err(HostError::Revoked);
    }
    let user = canonical_device_message_id(
        &record.instance,
        &owner.tenant,
        &owner.device,
        &owner.node,
        owner.key_fingerprint,
        request.client_request_id,
    )?;
    if &user != request.user_message {
        return Err(HostError::Revoked);
    }

    let _permit = reader_permit()?;
    let directory = private_store_directory(transcripts)?;
    let session = named.unwrap_or(&record.canonical_session);
    let mut snapshot = transcripts.snapshot_reader(session, MAX_TRANSCRIPT_BYTES)?;
    let inspection = inspect(session, &user, snapshot.by_ref())?;
    let marker = inspection
        .matched
        .and_then(|row| row.completion)
        .ok_or(HostError::NotFound)?;
    if &marker.assistant_message != request.assistant_message
        || marker.config_revision != record.config_revision
        || marker.text_digest != request.text_digest
    {
        return Err(HostError::Revoked);
    }
    if !transcripts.confirm_snapshot_durable(session, &snapshot)? {
        return Err(not_current());
    }
    let pinned = directory.metadata()?;
    let current = private_store_directory(transcripts)?.metadata()?;
    if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino())
        || catalog.read(&record.instance)?.as_ref() != Some(record)
    {
        return Err(HostError::Revoked);
    }

    let user_sequence = marker.user_sequence;
    let bytes = match named {
        None => serde_json::to_vec(&(
            "harw.personal-uia.completed-owner-request.v1",
            record,
            &owner.device,
            &owner.node,
            owner.key_fingerprint,
            owner.issued_revision,
            request.client_request_id,
            marker,
        )),
        Some(session) => serde_json::to_vec(&(
            "harw.personal-uia.completed-owner-thread-request.v1",
            record,
            session,
            &owner.device,
            &owner.node,
            owner.key_fingerprint,
            owner.issued_revision,
            request.client_request_id,
            marker,
        )),
    }
    .map_err(|_| invalid_receipt())?;
    Ok(CompletedPersonalUiaReceipt {
        witness_digest: ContentDigest::of(&bytes),
        user_sequence,
    })
}

fn private_store_directory(transcripts: &TranscriptStore) -> Result<File, HostError> {
    let directory = File::from(open_dir_nofollow(transcripts.root())?);
    ensure_owned_directory(&directory)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        return Err(HostError::Revoked);
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use std::{fs::Permissions, num::NonZeroU64, os::unix::fs::PermissionsExt as _};

    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    };
    use harw_session_store::{RecordKind, TranscriptRecord};
    use harw_types::{DeviceId, NodeId, TenantId, ThreadRef};
    use jiff::Timestamp;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_named_conversation_has_its_own_receipt_and_needs_a_reserved_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let private = || {
            tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o700))
                .tempdir()
        };
        let (catalog_root, transcript_root) = (private()?, private()?);
        let catalog = PersonalUiaCatalog::open(catalog_root.path())?;
        let transcripts = TranscriptStore::new(transcript_root.path());
        let owner = VerifiedUserMembership {
            user_id: "owner-user".into(),
            tenant: TenantId::try_from_str("example-tenant")?,
            device: DeviceId::try_from_str("owner-device")?,
            node: NodeId::try_from_str("owner-client")?,
            key_fingerprint: [5; 32],
            issued_revision: 3,
        };
        let coordinator = NodeId::try_from_str("private-coordinator")?;
        let first = NonZeroU64::MIN;
        let binding = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: coordinator.clone(),
                    issuer_key_fingerprint: [8; 32],
                    tenant: owner.tenant.clone(),
                    user_id: owner.user_id.clone(),
                },
                instance_id: AssistantInstanceId::parse("fixture-assistant")?,
            },
            coordinator_node: coordinator,
            coordinator_key: [8; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "fixture".into(),
                revision: first,
                digest: ContentDigest::of(b"fixture definition"),
            },
            config_revision: first,
            model_route: None,
        };
        catalog.compare_and_set(None, &binding)?;

        let client_id = ItemId::try_from_str("request-42")?;
        let user = canonical_device_message_id(
            &binding.instance,
            &owner.tenant,
            &owner.device,
            &owner.node,
            owner.key_fingerprint,
            &client_id,
        )?;
        let reply = ItemId::try_from_str("assistant-42")?;
        let request = PersonalUiaReceiptRequest {
            client_request_id: &client_id,
            user_message: &user,
            assistant_message: &reply,
            text_digest: ContentDigest::of(b"hello"),
        };
        // The same exchange stands in both conversations.
        let write = |session: &SessionId| -> Result<(), Box<dyn std::error::Error>> {
            let rows = [
                (
                    RecordKind::Item,
                    json!({"type": "user_message", "id": user,
                        "content": [{"type": "text", "text": "hello"}]}),
                ),
                (
                    RecordKind::Item,
                    json!({"type": "assistant_message", "id": reply, "phase": "final_answer",
                        "content": [{"type": "text", "text": "hi"}]}),
                ),
                (
                    RecordKind::Lifecycle,
                    json!({"marker": "personal_uia_submit_complete", "version": 1,
                        "config_revision": first, "user_sequence": 0, "user_message": user,
                        "assistant_message": reply, "text_digest": request.text_digest}),
                ),
            ];
            for (sequence, (kind, payload)) in (0_u64..).zip(rows) {
                transcripts.append(&TranscriptRecord {
                    session_id: session.clone(),
                    thread: ThreadRef::try_from_str(session.as_str())?,
                    sequence,
                    recorded_at: Timestamp::UNIX_EPOCH,
                    kind,
                    payload,
                })?;
            }
            Ok(())
        };
        let thread = ThreadId::from_str("thread-1");
        let named = || {
            CompletedPersonalUiaReceipt::read_in_thread(
                &catalog,
                &binding,
                &transcripts,
                &owner,
                &thread,
                request,
            )
        };

        write(&binding.canonical_session)?;
        assert!(matches!(named(), Err(HostError::NotFound)));
        write(&catalog.reserve_thread_session(&binding, &thread)?)?;
        let main = read_persistent_uia_completed_receipt(
            &catalog,
            &binding,
            &transcripts,
            &owner,
            request,
        )?;
        assert_ne!(named()?.witness_digest(), main.witness_digest());
        assert_eq!(named()?.witness_digest(), named()?.witness_digest());
        assert_eq!(named()?.user_sequence(), 0);
        Ok(())
    }
}

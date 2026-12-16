//! Read a completed request from the local owner's canonical transcript.

use std::{fs::File, os::unix::fs::MetadataExt as _};

use harw_fsutil::{ensure_owned_directory, open_dir_nofollow};
use harw_session_store::TranscriptStore;
use harw_types::{ContentDigest, ItemId};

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
    let session = &record.canonical_session;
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
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.completed-owner-request.v1",
        record,
        &owner.device,
        &owner.node,
        owner.key_fingerprint,
        owner.issued_revision,
        request.client_request_id,
        marker,
    ))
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

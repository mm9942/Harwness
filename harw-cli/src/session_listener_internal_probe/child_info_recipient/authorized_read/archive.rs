//! Local recipient setup for the authorized receipt lookup. No route is open yet.

use std::path::Path;

use harw_core::{ConversationHistory, StateStore, TranscriptStateStore};
use harw_protocol::{TurnItem, e2ee::child_info::SealedChildInfo, items::BackgroundResultItem};
use harw_session_remote::endpoint_credentials::{
    ChildInfoDestination, ChildInfoTranscriptReference, SealedDeliveryLedger,
    authenticate_child_info,
};
use harw_session_store::{HolderKind, RecordKind, TranscriptStore};
use harw_types::{
    TurnId,
    background_result::{BackgroundResult, BackgroundSource},
};

use super::super::{Grant, RECEIPT_GRACE_MS, resolve_credentials};
use super::{Paths, TestResult, credentials::Materials};

fn transcript(target: &Path) -> TranscriptStore {
    TranscriptStore::new(&target.join("sessions")).with_writer_kind(HolderKind::Gateway)
}

fn archive(target: &Path) -> TranscriptStateStore {
    TranscriptStateStore::new(transcript(target), crate::session_serve::cli_session_thread)
}

/// Like HarwCoreRuntime::has_committed_child_info, consult the parent's
/// durable archive independently of both the ledger and the live history.
pub(super) async fn committed(
    path: &Path,
    grant: &Grant,
    proof: &ChildInfoTranscriptReference,
) -> TestResult<bool> {
    Ok(archive(path)
        .has_archived_child_info(
            &grant.recipient.session,
            &grant.sender.session,
            &proof.item,
            proof.result_digest,
        )
        .await?)
}

fn correlate(
    ledger: &SealedDeliveryLedger,
    credentials: &Materials,
    wire: &[u8],
    now_ms: u64,
) -> TestResult<(ChildInfoTranscriptReference, TurnItem)> {
    let grant = &credentials.grant;
    let (sender, recipient) = resolve_credentials(grant, &credentials.keys, now_ms)?;
    let context = grant.context();
    let destination = ChildInfoDestination {
        child: &grant.sender.session,
        parent: &grant.recipient.session,
        sender: &sender,
        recipient: &recipient,
        context: &context,
    };
    let frame = authenticate_child_info(wire, &destination, now_ms)?;
    let expires = frame.frame().header().expires_at_ms;
    let retain_until = grant
        .valid_until_ms
        .get()
        .min(sender.credential().not_after_ms)
        .min(recipient.credential().not_after_ms)
        .min(expires.saturating_add(RECEIPT_GRACE_MS));
    let clear = frame
        .open_staged_child_info(
            &credentials.keys.recipient,
            now_ms,
            || grant.matches_work() && now_ms < expires.min(retain_until),
            ledger,
            false,
        )
        .map_err(|_| "failed to reserve and open the enrolled ChildInfo frame")?;
    let info = SealedChildInfo::decode(clear.as_bytes()).map_err(|_| "invalid ChildInfo body")?;
    let id = info
        .delivery_id(destination.child, destination.parent)
        .map_err(|_| "invalid ChildInfo delivery identity")?;
    let result = BackgroundResult::capture_with_id(
        id,
        destination.parent.clone(),
        BackgroundSource::ChildMessage {
            child: destination.child.clone(),
            question: false,
        },
        info.text().to_owned(),
    )
    .ok_or("invalid ChildInfo result")?;
    ledger.record_child_info_reference(
        wire,
        result.id().clone(),
        result.digest(),
        now_ms,
        retain_until,
    )?;
    let proof = ledger
        .child_info_reference(wire, now_ms)?
        .ok_or("missing ChildInfo correlation")?;
    let item = TurnItem::BackgroundResult(BackgroundResultItem {
        turn: TurnId::new(),
        result,
    });
    Ok((proof, item))
}

/// Commit two valid results in one context. A refusal of the second frame
/// must therefore depend on the exact selection, even after compaction.
pub(super) async fn stage(
    paths: &Paths,
    credentials: &Materials,
    now_ms: u64,
) -> TestResult<ChildInfoTranscriptReference> {
    let grant = &credentials.grant;
    let parent = &grant.recipient.session;
    let scope = grant
        .context()
        .commitment()
        .map_err(|_| "invalid recipient scope")?;
    let ledger = SealedDeliveryLedger::provision(&grant.journal, &grant.checkpoint_floor, scope)?;
    let store = archive(&paths.target);
    for wire in [&credentials.frame, &credentials.other_frame] {
        let (proof, item) = correlate(&ledger, credentials, wire, now_ms)?;
        assert!(!committed(&paths.target, grant, &proof).await?);
        assert!(store.save_background_result(parent, &item).await?);
        assert!(committed(&paths.target, grant, &proof).await?);
        ledger.retire_child_info_ciphertext(&proof, now_ms)?;
    }
    assert_eq!(store.load_history(parent).await?.items().len(), 2);
    store
        .save_history(parent, &ConversationHistory::new())
        .await?;
    drop(store);
    let reopened = archive(&paths.target);
    assert!(reopened.load_history(parent).await?.items().is_empty());

    let selected = ledger
        .child_info_reference(&credentials.frame, now_ms)?
        .ok_or("missing selected ChildInfo reference")?;
    let other = ledger
        .child_info_reference(&credentials.other_frame, now_ms)?
        .ok_or("missing second ChildInfo reference")?;
    assert_ne!(selected.item, other.item);
    assert!(committed(&paths.target, grant, &selected).await?);
    assert!(committed(&paths.target, grant, &other).await?);
    let mut mismatch = selected.clone();
    mismatch.result_digest = other.result_digest;
    assert!(committed(&paths.target, grant, &mismatch).await.is_err());
    drop(ledger);
    verify_unchanged(paths, credentials, now_ms)?;
    Ok(selected)
}

/// Count the committed rows even when history replacement hides them.
pub(super) fn verify_unchanged(
    paths: &Paths,
    credentials: &Materials,
    now_ms: u64,
) -> TestResult<()> {
    let grant = &credentials.grant;
    let parent = &grant.recipient.session;
    let scope = grant
        .context()
        .commitment()
        .map_err(|_| "invalid recipient scope")?;
    let ledger = SealedDeliveryLedger::reopen(&grant.journal, &grant.checkpoint_floor, scope)?;
    let store = transcript(&paths.target);
    let mut snapshot = store.snapshot_reader(parent, 128 * 1024)?;
    let mut expected = [&credentials.frame, &credentials.other_frame].into_iter();
    for row in snapshot.by_ref() {
        let row = row?;
        if row.kind != RecordKind::Item {
            continue;
        }
        let wire = expected
            .next()
            .ok_or("unexpected additional archive item")?;
        let proof = ledger
            .child_info_reference(wire, now_ms)?
            .ok_or("archive item lost its delivery reference")?;
        let item: TurnItem = serde_json::from_value(row.payload)?;
        let TurnItem::BackgroundResult(item) = item else {
            return Err("unexpected recipient transcript item".into());
        };
        assert_eq!(item.result.id(), &proof.item);
        assert_eq!(item.result.digest(), proof.result_digest);
    }
    assert!(expected.next().is_none());
    assert!(store.confirm_snapshot_durable(parent, &snapshot)?);
    Ok(())
}

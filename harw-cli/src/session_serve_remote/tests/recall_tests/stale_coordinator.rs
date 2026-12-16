//! A prepared write must not carry over to a reselected coordinator.

use harw_session_host::{
    AssistantGrantAuthority as _, HostError, PersonalUiaReceiptRequest,
    read_persistent_uia_completed_receipt,
};
use harw_session_remote::{AssistantSubmissionError, AssistantSubmitIntent};
use harw_session_store::{TranscriptHead, TranscriptReader};

use super::*;
use crate::personal_uia_grant::Target;

const TEXT: &str = "Check the selected coordinator.";

pub(super) struct PeerWrite {
    owner: Target,
    grant: PersonalUiaGrantState,
    while_read_only: AssistantSubmitIntent,
    after_regrant: AssistantSubmitIntent,
}

pub(super) async fn prepare_peer(
    connection: &mut AssistantConversationConnection,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    home: &Path,
    node: &NodeId,
    cancel: &ConnectCancellation,
) -> TestResult<PeerWrite> {
    let device = DeviceId::try_from_str(node.as_str())?;
    let owner = Target::open(home, &device, Some(instance.key.instance_id.as_str())).await?;
    let grant = owner.with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
        if record.instance != instance.key || epoch != instance.coordinator.epoch {
            return Err(HostError::Revoked);
        }
        owner.current_send_grant()
    })?;
    let page = connection
        .history(instance, revision, None, NonZeroU16::MIN, cancel)
        .await?;
    assert!(page.can_submit);
    // Each attempt consumes its intent. Both originate on the same live
    // visit with the original send grant and the same newest-page proof.
    Ok(PeerWrite {
        owner,
        grant,
        while_read_only: connection.prepare_submit(instance, revision, TEXT)?,
        after_regrant: connection.prepare_submit(instance, revision, TEXT)?,
    })
}

async fn reject_old(
    connection: &mut AssistantConversationConnection,
    intent: AssistantSubmitIntent,
    cancel: &ConnectCancellation,
) {
    let receipt = intent.receipt_handle();
    assert!(matches!(
        connection.submit_prepared(intent, cancel).await,
        Err(AssistantSubmissionError::Unavailable)
    ));
    assert!(!receipt.is_recoverable() && !receipt.has_owner_work_reference());
}

pub(super) struct Pending<'a> {
    intent: AssistantSubmitIntent,
    previous: &'a AssistantInstanceRef,
    before: BeforeRestart<'a>,
}

struct BeforeRestart<'a> {
    record: &'a PersonalUiaRecord,
    transcripts: &'a TranscriptStore,
    head: TranscriptHead,
    snapshot: TranscriptReader,
}

pub(super) async fn prepare<'a>(
    connection: &mut AssistantConversationConnection,
    previous: &'a AssistantInstanceRef,
    record: &'a PersonalUiaRecord,
    transcripts: &'a TranscriptStore,
    head: TranscriptHead,
    cancel: &ConnectCancellation,
) -> TestResult<Pending<'a>> {
    let revision = record.config_revision;
    let page = connection
        .history(previous, revision, None, NonZeroU16::MIN, cancel)
        .await?;
    assert!(page.can_submit);
    let intent = connection.prepare_submit(previous, revision, TEXT)?;
    let snapshot = transcripts.snapshot_reader(&record.canonical_session, head.len)?;
    Ok(Pending {
        intent,
        previous,
        before: BeforeRestart {
            record,
            transcripts,
            head,
            snapshot,
        },
    })
}

impl BeforeRestart<'_> {
    fn unchanged(&self, requests: &mut mpsc::Receiver<Value>) -> TestResult {
        let session = &self.record.canonical_session;
        assert!(
            self.transcripts
                .confirm_snapshot_durable(session, &self.snapshot)?
        );
        assert_eq!(
            harw_session_store::head(self.transcripts, session)?,
            self.head
        );
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        Ok(())
    }
}

impl Pending<'_> {
    pub(super) async fn check_peer(
        &self,
        peer: PeerWrite,
        connection: &mut AssistantConversationConnection,
        current: &AssistantInstanceRef,
        requests: &mut mpsc::Receiver<Value>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        use AssistantCapability::{Discover, ReadConversation};

        let revision = self.before.record.config_revision;
        let owner = peer.owner;
        let member = owner.member();
        let old = peer.grant;
        let grants = PersonalUiaGrantStore::from_directory(
            open_private(&owner.instance_dir().join("grants"))?,
            current.clone(),
            Arc::new(Registry::open(owner.remote_dir().to_owned())?),
        )?;
        let read_only = grants
            .current_grant(current, member)?
            .ok_or("missing peer read grant")?;
        assert_eq!(
            read_only.capabilities.as_slice(),
            [Discover, ReadConversation]
        );
        assert!(read_only.revision > old.revision);
        assert_eq!(read_only.expires_at, old.expires_at);

        // Check the host's actual commit gate independently of local refusal.
        // Keep the expiry fixed so a regrant changes only the grant revision.
        let denied = |instance: &AssistantInstanceRef, grant| {
            let mut committed = false;
            let result =
                grants.with_current_send(instance, member, grant, old.expires_at, &mut || {
                    committed = true;
                    Ok(())
                });
            assert!(matches!(result, Err(HostError::Revoked)));
            assert!(!committed);
        };
        denied(current, old.revision);
        reject_old(connection, peer.while_read_only, cancel).await;
        assert!(!connection.can_submit());
        self.before.unchanged(requests)?;

        let replace = |previous, capabilities: &[AssistantCapability]| {
            grants.grant(member, Some(previous), old.expires_at, capabilities)
        };
        let renewed = replace(read_only.revision, &old.capabilities)?;
        assert!(renewed > read_only.revision);
        denied(current, old.revision);
        denied(self.previous, renewed);
        grants.with_current_send(current, member, renewed, old.expires_at, &mut || Ok(()))?;
        assert!(matches!(
            connection.prepare_submit(current, revision, TEXT),
            Err(AssistantSubmissionError::HistoryRequired)
        ));
        let page = connection
            .history(current, revision, None, NonZeroU16::MIN, cancel)
            .await?;
        assert!(page.can_submit);
        reject_old(connection, peer.after_regrant, cancel).await;
        assert!(connection.can_submit());
        self.before.unchanged(requests)?;

        // Withdraw and restore send between review and dispatch on this
        // same Onion visit. Only the revision differs when the request
        // reaches the host, so the stale proof must fail there.
        let reviewed = connection.prepare_submit(current, revision, TEXT)?;
        let receipt = reviewed.receipt_handle();
        let withdrawn = replace(renewed, &read_only.capabilities)?;
        let restored = replace(withdrawn, &old.capabilities)?;
        denied(current, renewed);
        assert!(matches!(
            connection.submit_prepared(reviewed, cancel).await?,
            AssistantSubmitOutcome::RefreshRequired
        ));
        assert!(receipt.is_recoverable() && !receipt.has_owner_work_reference());
        let fresh = connection
            .history(current, revision, None, NonZeroU16::MIN, cancel)
            .await?;
        assert!(fresh.can_submit);
        assert!(fresh.history.messages == page.history.messages);
        replace(restored, &read_only.capabilities)?;
        self.before.unchanged(requests)
    }

    pub(super) async fn check_after_reselection(
        self,
        connection: &mut AssistantConversationConnection,
        current: &AssistantInstanceRef,
        home: &Path,
        node: &NodeId,
        requests: &mut mpsc::Receiver<Value>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        let before = self.before;
        let session = &before.record.canonical_session;
        let revision = before.record.config_revision;
        assert!(current.key == self.previous.key);
        assert!(current.coordinator.epoch > self.previous.coordinator.epoch);
        assert_eq!(
            current.coordinator.epoch.get(),
            connection.coordinator_epoch()
        );

        // Obtain a genuinely live one-use proof before trying the old intent.
        // Neither the old selection nor its previously authorized message may
        // consume the proof acquired by the reconnected device.
        let page = connection
            .history(current, revision, None, NonZeroU16::MIN, cancel)
            .await?;
        assert!(page.can_submit);
        assert!(matches!(
            connection.prepare_submit(self.previous, revision, TEXT),
            Err(AssistantSubmissionError::Unavailable)
        ));
        reject_old(connection, self.intent, cancel).await;
        assert!(connection.can_submit());
        before.unchanged(requests)?;

        // Explicitly prepare the same text anew. The canonical store must
        // contain just the user row, the reply and the completed receipt.
        let intent = connection.prepare_submit(current, revision, TEXT)?;
        let receipt = intent.receipt_handle();
        let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = connection.submit_prepared(intent, cancel).await?
        else {
            return Err("current coordinator did not complete the reviewed turn".into());
        };
        assert!(!connection.can_submit());
        assert!(
            next_request(requests).await?["messages"]
                .to_string()
                .contains(TEXT)
        );
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let written = receipt.export_owner_work_reference()?;
        assert!(&written.instance == current);
        assert_eq!(written.user_message, user_message);
        assert_eq!(written.assistant_message, assistant_message);
        assert_eq!(written.config_revision, revision);
        assert_eq!(written.text_digest, ContentDigest::of(TEXT.as_bytes()));
        let device = DeviceId::try_from_str(node.as_str())?;
        let owner = Target::open(home, &device, Some(current.key.instance_id.as_str())).await?;
        assert_eq!(
            owner.instance_dir().join("transcripts"),
            before.transcripts.root()
        );
        let completed =
            owner.with_current_work_directory_at_live_epoch(|_, catalog, record, epoch| {
                if record != before.record || epoch != current.coordinator.epoch {
                    return Err(HostError::Revoked);
                }
                owner.current_send_grant()?;
                read_persistent_uia_completed_receipt(
                    catalog,
                    record,
                    before.transcripts,
                    owner.member(),
                    PersonalUiaReceiptRequest {
                        client_request_id: &written.client_request_id,
                        user_message: &written.user_message,
                        assistant_message: &written.assistant_message,
                        text_digest: written.text_digest,
                    },
                )
            })?;
        assert_eq!(completed.user_sequence(), before.head.next_sequence);
        assert_eq!(
            harw_session_store::head(before.transcripts, session)?.next_sequence,
            before.head.next_sequence + 3
        );
        let pair = NonZeroU16::new(2).ok_or("invalid history limit")?;
        let page = connection
            .history(current, revision, None, pair, cancel)
            .await?;
        let [user, answer] = page.history.messages.as_slice() else {
            return Err("missing current coordinator's exact turn".into());
        };
        assert_eq!(user.id, user_message);
        assert_eq!(user.role, AssistantHistoryRole::User);
        assert_eq!(user.text, TEXT);
        assert_eq!(answer.id, assistant_message);
        assert_eq!(answer.role, AssistantHistoryRole::Assistant);
        assert_eq!(answer.text, MODEL_REPLY);
        assert!(!user.truncated && !answer.truncated);
        Ok(())
    }
}

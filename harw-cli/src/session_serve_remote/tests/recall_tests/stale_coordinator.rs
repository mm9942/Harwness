//! A prepared write must not carry over to a reselected coordinator.

use harw_session_host::{
    HostError, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
};
use harw_session_remote::{AssistantSubmissionError, AssistantSubmitIntent};
use harw_session_store::{TranscriptHead, TranscriptReader};

use super::*;
use crate::personal_uia_grant::Target;

const TEXT: &str = "Check the selected coordinator.";

pub(super) struct Pending<'a> {
    intent: AssistantSubmitIntent,
    previous: &'a AssistantInstanceRef,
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
        record,
        transcripts,
        head,
        snapshot,
    })
}

impl Pending<'_> {
    pub(super) async fn check_after_reselection(
        self,
        connection: &mut AssistantConversationConnection,
        current: &AssistantInstanceRef,
        home: &Path,
        node: &NodeId,
        requests: &mut mpsc::Receiver<Value>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        let session = &self.record.canonical_session;
        let revision = self.record.config_revision;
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
        let old_receipt = self.intent.receipt_handle();
        assert!(matches!(
            connection.submit_prepared(self.intent, cancel).await,
            Err(AssistantSubmissionError::Unavailable)
        ));
        assert!(!old_receipt.is_recoverable() && !old_receipt.has_owner_work_reference());
        assert!(connection.can_submit());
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

        // Explicitly prepare the same text anew. The canonical store must
        // contain just the user row, the reply and the completed receipt.
        let intent = connection.prepare_submit(current, revision, TEXT)?;
        let receipt = intent.receipt_handle();
        assert!(matches!(
            connection.submit_prepared(intent, cancel).await?,
            AssistantSubmitOutcome::Completed { .. }
        ));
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
        assert_eq!(written.config_revision, revision);
        assert_eq!(written.text_digest, ContentDigest::of(TEXT.as_bytes()));
        let device = DeviceId::try_from_str(node.as_str())?;
        let owner = Target::open(home, &device, Some(current.key.instance_id.as_str())).await?;
        assert_eq!(
            owner.instance_dir().join("transcripts"),
            self.transcripts.root()
        );
        let completed =
            owner.with_current_work_directory_at_live_epoch(|_, catalog, record, epoch| {
                if record != self.record || epoch != current.coordinator.epoch {
                    return Err(HostError::Revoked);
                }
                owner.current_send_grant()?;
                read_persistent_uia_completed_receipt(
                    catalog,
                    record,
                    self.transcripts,
                    owner.member(),
                    PersonalUiaReceiptRequest {
                        client_request_id: &written.client_request_id,
                        user_message: &written.user_message,
                        assistant_message: &written.assistant_message,
                        text_digest: written.text_digest,
                    },
                )
            })?;
        assert_eq!(completed.user_sequence(), self.head.next_sequence);
        assert_eq!(
            harw_session_store::head(self.transcripts, session)?.next_sequence,
            self.head.next_sequence + 3
        );
        Ok(())
    }
}

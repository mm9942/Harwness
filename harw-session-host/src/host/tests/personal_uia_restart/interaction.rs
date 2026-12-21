//! Use the same host, roster, catalog, durable grants and journal as chat.

use harw_protocol::uia::{AssistantPresentationSnapshot, is_personal_interaction_item_id};
use jiff::Timestamp;

use super::*;
use crate::{AssistantInteractionCheck, AssistantPresentationProvider};

struct MountedPresentation;

impl AssistantPresentationProvider for MountedPresentation {
    fn read_presentation(
        &self,
        _: &AssistantInstanceRef,
        _: &VerifiedUserMembership,
        _: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
        Ok(None)
    }
}

#[tokio::test]
async fn standalone_opening_survives_restart_and_remains_one_assistant_item_on_both_devices()
-> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let readers = [member("reader", "owner", "tenant", 57)?];
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (writer, first, grants) =
        mount(&fx.host, root.path(), &record, gate.clone(), &readers).await?;
    fx.host
        .install_persistent_uia_presentation(Arc::new(MountedPresentation))?;
    let sender = writer
        .admit_persistent_uia(first.key.instance_id.clone(), SendMessage)
        .await?;
    grants.grant(&readers[0], None, Timestamp::MAX, &[ReadConversation])?;
    drop(writer);
    let check = AssistantInteractionCheck {
        instance: &first,
        record: &record,
        member: sender.member(),
        grant_revision: sender.grant_revision(),
        grant_expiry: sender.expires_at(),
        occurrence: ContentDigest::of(b"owner approved topic"),
    };
    let initial = fx.host.inspect_persistent_uia_interaction(&check)?;
    assert!(initial.available() && initial.last_activity.is_none());
    let text = "Wie lief es mit der Zeichnung?";
    let receipt =
        fx.host
            .publish_persistent_uia_interaction(&check, &initial, text, Timestamp::MAX)?;
    assert!(is_personal_interaction_item_id(&receipt.id));
    assert_eq!(receipt.sequence, 0);
    assert_eq!(receipt.text_digest, ContentDigest::of(text.as_bytes()));
    assert!(
        fx.host
            .publish_persistent_uia_interaction(&check, &initial, text, Timestamp::MAX)
            .is_err()
    );

    // Restart before the publishing coordinator saves its own receipt.
    let next = SessionHost::open(
        HostConfig::new(fx._dir.path().to_owned()),
        fx.driver.clone(),
        fx.driver.transcripts.clone(),
        fx.driver.approvals.clone(),
    )?;
    let (author, second, _) = mount(&next, root.path(), &record, gate.clone(), &readers).await?;
    next.install_persistent_uia_presentation(Arc::new(MountedPresentation))?;
    assert!(fx.host.inspect_persistent_uia_interaction(&check).is_err());
    assert!(next.inspect_persistent_uia_interaction(&check).is_err());
    let current = AssistantInteractionCheck {
        instance: &second,
        ..check
    };
    let recovered = next.inspect_persistent_uia_interaction(&current)?;
    assert!(!recovered.available());
    assert_eq!(recovered.receipt, Some(receipt.clone()));
    let reader = visit(&next, &readers[0], 835, gate).await?;
    for device in [&reader, &author] {
        let page = device
            .read_persistent_uia_history(AssistantHistoryRequest {
                instance_id: record.instance.instance_id.clone(),
                config_revision: record.config_revision,
                before: None,
                limit: NonZeroU16::MIN,
            })
            .await?;
        let [message] = page.messages.as_slice() else {
            return Err("expected exactly one opening".into());
        };
        assert_eq!(message.id, receipt.id);
        assert!(message.role == AssistantHistoryRole::Assistant && page.next.is_none());
        assert_eq!(message.text, text);
    }
    assert!(matches!(
        author
            .read_persistent_uia_submit_status(&second, record.config_revision, &receipt.id,)
            .await?,
        AssistantSubmitStatus::Unknown
    ));
    let other = AssistantInteractionCheck {
        occurrence: ContentDigest::of(b"unrelated opening"),
        ..current
    };
    assert!(!next.inspect_persistent_uia_interaction(&other)?.available());

    let request = ItemId::new();
    let (turn, user, reply) = write_pair(&author, &record, &request, 1).await?;
    assert!(matches!(
        next.inspect_persistent_uia_interaction(&other),
        Err(HostError::Busy(_))
    ));
    turn.complete_foreground_receipt(&user, &reply, ContentDigest::of(b"hello"))?;
    drop(turn);
    assert!(next.inspect_persistent_uia_interaction(&other)?.available());
    assert!(
        author
            .read_persistent_uia_submit_status(&second, record.config_revision, &request,)
            .await?
            == AssistantSubmitStatus::Completed {
                user_message: user,
                assistant_message: reply
            }
    );
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test]
async fn foreground_wins_and_changed_grant_scope_deadline_and_epoch_refuse_publication()
-> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (writer, instance, grants) = mount(&fx.host, root.path(), &record, gate, &[]).await?;
    fx.host
        .install_persistent_uia_presentation(Arc::new(MountedPresentation))?;
    let sender = writer
        .admit_persistent_uia(instance.key.instance_id.clone(), SendMessage)
        .await?;
    let check = AssistantInteractionCheck {
        instance: &instance,
        record: &record,
        member: sender.member(),
        grant_revision: sender.grant_revision(),
        grant_expiry: sender.expires_at(),
        occurrence: ContentDigest::of(b"approved source"),
    };
    let original = fx.host.inspect_persistent_uia_interaction(&check)?;
    let publish = |expected, deadline| {
        fx.host.publish_persistent_uia_interaction(
            &check,
            expected,
            "Wie war das Konzert?",
            deadline,
        )
    };
    assert!(publish(&original, Timestamp::UNIX_EPOCH).is_err());
    let foreign = VerifiedUserMembership {
        user_id: "another owner".into(),
        ..sender.member().clone()
    };
    assert!(
        fx.host
            .inspect_persistent_uia_interaction(&AssistantInteractionCheck {
                member: &foreign,
                ..check
            })
            .is_err()
    );
    let other = AssistantInteractionCheck {
        occurrence: ContentDigest::of(b"other"),
        ..check
    };
    assert!(
        fx.host
            .publish_persistent_uia_interaction(&other, &original, "Andere Frage?", Timestamp::MAX,)
            .is_err()
    );
    let (turn, user, reply) = write_pair(&writer, &record, &ItemId::new(), 0).await?;
    turn.complete_foreground_receipt(&user, &reply, ContentDigest::of(b"hello"))?;
    drop(turn);
    assert!(publish(&original, Timestamp::MAX).is_err());
    let changed = fx.host.inspect_persistent_uia_interaction(&check)?;
    assert!(changed.available());
    grants.revoke(&sender.member().device, sender.grant_revision())?;
    assert!(publish(&changed, Timestamp::MAX).is_err());
    let transcripts = TranscriptStore::new(&root.path().join("transcript"));
    assert_eq!(
        harw_session_store::head(&transcripts, &record.canonical_session)?.next_sequence,
        3
    );
    Ok(())
}

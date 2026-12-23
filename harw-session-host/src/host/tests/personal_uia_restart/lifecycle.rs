//! Transfer preserves exactly one transcript and issuer. A host loses the
//! ability to publish a reply before its successor can start sending.

use std::sync::atomic::AtomicBool;

use super::*;
use crate::uia_catalog::LifecycleChange::{Accept, Pause, Release, Resume};

#[tokio::test]
async fn paused_handover_keeps_the_canonical_turn_and_rechecks_local_custody() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let home = root.path().join("catalog");
    let catalog = PersonalUiaCatalog::open(&home)?;
    let gate: AssistantSendGate = Arc::new(|effect| effect());
    let (old, first, _) = mount(&fx.host, root.path(), &record, gate.clone(), &[]).await?;
    let first_epoch = first.coordinator.epoch;
    let request = ItemId::new();
    let digest = ContentDigest::of(b"hello");
    let (writer, user, reply) = write_pair(&old, &record, &request, 0).await?;
    writer.complete_foreground_receipt(&user, &reply, digest)?;
    let (_, delayed) = old
        .read_persistent_uia_submit_status_guarded(
            &first,
            record.config_revision,
            &request,
            Some(digest),
        )
        .await?;
    let paused = catalog.change_lifecycle(&record, Pause, first_epoch, None)?;
    assert!(matches!(writer.revalidate(), Err(HostError::Revoked)));
    drop(writer);

    // In production the CLI additionally takes the session lock and computes
    // this commitment from the live store, beyond this catalog transition.
    let recipient = ContentDigest::of(b"second installation");
    let checkpoint = ContentDigest::of(b"committed session");
    let released = catalog.change_lifecycle(
        &paused,
        Release {
            recipient,
            checkpoint,
        },
        first_epoch,
        Some(ContentDigest::of(b"first installation")),
    )?;
    assert!(catalog.read_for_coordinator(&first)?.is_none());
    let mut deliveries = 0;
    assert!(
        delayed
            .release(&mut || {
                deliveries += 1;
                Ok(())
            })
            .is_err()
    );
    assert_eq!(deliveries, 0);

    let next = SessionHost::open(
        HostConfig::new(fx._dir.path().to_owned()),
        fx.driver.clone(),
        fx.driver.transcripts.clone(),
        fx.driver.approvals.clone(),
    )?;
    let epoch = NonZeroU64::new(next.epoch()).ok_or("missing successor epoch")?;
    let received =
        catalog.change_lifecycle(&released, Accept { checkpoint }, epoch, Some(recipient))?;
    assert!(!received.is_active());
    let custody = Arc::new(AtomicBool::new(true));
    let live = Arc::clone(&custody);
    let at_receiver = Arc::new(PersonalUiaCatalog::open(&home)?);
    at_receiver.install_custody_guard(move |row| {
        row.lifecycle.host == Some(recipient) && live.load(Ordering::Acquire)
    })?;
    let current = at_receiver.change_lifecycle(&received, Resume, epoch, Some(recipient))?;
    let (fresh, second, _) =
        mount_catalog(&next, root.path(), &current, gate, &[], at_receiver.clone()).await?;
    assert!(second.key == first.key);
    assert!(second.coordinator.node == first.coordinator.node);
    assert_eq!(
        second.coordinator.key_fingerprint,
        first.coordinator.key_fingerprint
    );
    assert!(current.canonical_session == record.canonical_session);
    assert!(catalog.read_for_coordinator(&second)?.is_none());
    assert!(at_receiver.read_for_coordinator(&first)?.is_none());
    let history = fresh
        .read_persistent_uia_history(AssistantHistoryRequest {
            instance_id: current.instance.instance_id.clone(),
            config_revision: current.config_revision,
            before: None,
            limit: NonZeroU16::new(2).ok_or("missing history limit")?,
        })
        .await?;
    let [question, answer] = history.messages.as_slice() else {
        return Err("handover must keep one committed pair".into());
    };
    assert!(question.id == user && answer.id == reply);

    let (writer, user, reply) = write_pair(&fresh, &current, &ItemId::new(), 3).await?;
    writer.complete_foreground_receipt(&user, &reply, digest)?;
    drop(writer);
    let (writer, user, reply) = write_pair(&fresh, &current, &ItemId::new(), 6).await?;
    at_receiver.with_exact_records(&[&current], || Ok(()))?;
    custody.store(false, Ordering::Release);
    assert!(matches!(
        at_receiver.with_exact_records(&[&current], || Ok(())),
        Err(HostError::Revoked)
    ));
    let mut stale_settings = current.clone();
    stale_settings.config_revision = current.config_revision.checked_add(1).ok_or("revision")?;
    assert!(matches!(
        at_receiver.compare_and_set(Some(current.config_revision), &stale_settings),
        Err(HostError::Revoked)
    ));
    assert!(at_receiver.read_for_coordinator(&second)?.is_none());
    assert!(
        writer
            .complete_foreground_receipt(&user, &reply, digest)
            .is_err()
    );
    let transcripts = TranscriptStore::new(&root.path().join("transcript"));
    assert_eq!(
        harw_session_store::head(&transcripts, &record.canonical_session)?.next_sequence,
        8
    );
    assert_eq!(fx.driver.turns.load(Ordering::Acquire), 0);
    Ok(())
}

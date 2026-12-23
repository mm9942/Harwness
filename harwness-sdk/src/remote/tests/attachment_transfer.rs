use harw_protocol::items::UserMessageItem;
use harw_protocol::media::{ImageFormat, MediaRef};
use harw_protocol::session_wire::features;
use harw_session_client::AttachmentGrants;

use super::attachments::{AttachmentRights, OutgoingAttachment};
use super::*;

fn everything() -> AttachmentRights {
    let all = AttachmentGrants {
        files: true,
        images: true,
        media: true,
    };
    AttachmentRights {
        send: all,
        read: all,
    }
}

/// A session on `port` whose host granted attachments.
fn offering(port: ScriptPort) -> RemoteSession {
    let mut session = scripted(Vec::new(), Vec::new(), Cursor::default());
    session.source = Some(Box::new(QueueSource(Arc::clone(&port.queue))));
    let port: Arc<dyn SessionPort> = Arc::new(port);
    session.link = renewal::fixed(Arc::clone(&port));
    session.port = port;
    session.attachment_rights = everything();
    session
}

fn answering(files: &Arc<HostFiles>) -> ScriptPort {
    ScriptPort {
        after_submit: Mutex::new(vec![at(0, 0, 1, done())]),
        files: Arc::clone(files),
        ..ScriptPort::default()
    }
}

fn submits(files: &HostFiles) -> Vec<SubmitParams> {
    files
        .submits
        .lock()
        .map(|submits| submits.clone())
        .unwrap_or_default()
}

/// The chunk offsets of every upload the host knows.
fn chunks(files: &HostFiles) -> Vec<Vec<u64>> {
    files
        .uploads
        .lock()
        .map(|uploads| uploads.iter().map(|upload| upload.chunks.clone()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn files_and_images_are_uploaded_before_the_one_submit() -> TestResult {
    let files = Arc::new(HostFiles::default());
    let mut session = offering(answering(&files));
    let mut attachments = vec![
        OutgoingAttachment::from_bytes("notes.txt", *b"hello"),
        OutgoingAttachment::from_bytes("empty.bin", Vec::new()),
    ];
    // More than a message may carry inline: only the host limits uploads.
    let images = harw_protocol::session_wire::MAX_SUBMIT_IMAGES + 1;
    for number in 0..images {
        let mut image = b"\x89PNG\r\n\x1a\n".to_vec();
        image.extend(number.to_le_bytes());
        attachments.push(OutgoingAttachment::from_bytes(
            format!("{number}.png"),
            image,
        ));
    }
    let report = tokio::time::timeout(
        Duration::from_secs(5),
        session.send_with_attachments("look", attachments),
    )
    .await??;
    assert_eq!(report.status, TurnStatus::Completed);
    let submits = submits(&files);
    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0].text, "look");
    assert_eq!(submits[0].files, ["f-0", "f-1"]);
    assert_eq!(submits[0].images.len(), images);
    let mut expected = vec![vec![0]; images + 2];
    expected[1].clear();
    assert_eq!(chunks(&files), expected);
    Ok(())
}

#[tokio::test]
async fn nothing_is_sent_without_the_grant_or_above_the_count() {
    let files = Arc::new(HostFiles::default());
    let mut session = offering(answering(&files));
    let file = || OutgoingAttachment::from_bytes("a.txt", *b"a");
    let many = std::iter::repeat_with(file).take(17).collect();
    assert!(matches!(
        session.send_with_attachments("go", many).await,
        Err(SdkError::InvalidInput { .. })
    ));
    let renamed = OutgoingAttachment::from_bytes("a\nb.txt", *b"a");
    assert!(matches!(
        session.send_with_attachments("go", vec![renamed]).await,
        Err(SdkError::InvalidInput { .. })
    ));
    session.attachment_rights.send.images = false;
    let image = OutgoingAttachment::from_bytes("a.gif", *b"GIF89a");
    assert!(matches!(
        session.send_with_attachments("go", vec![image]).await,
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
    ));
    session.attachment_rights = AttachmentRights::default();
    assert!(matches!(
        session.send_with_attachments("go", vec![file()]).await,
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
    ));
    assert!(chunks(&files).is_empty());
    assert!(submits(&files).is_empty());
}

#[tokio::test]
async fn an_upload_continues_on_the_successor_where_the_host_stands() -> TestResult {
    let files = Arc::new(HostFiles::default());
    let next: Arc<dyn SessionPort> = Arc::new(ScriptPort {
        attach_epoch: Some(0),
        ..answering(&files)
    });
    let mut session = offering(answering(&files));
    let (publish, link) = tokio::sync::watch::channel(Arc::clone(&session.port));
    session.link = link;
    // The first chunk is stored, but its answer is lost with the connection.
    let successor = Arc::clone(&next);
    if let Ok(mut lose) = files.lose_chunk.lock() {
        *lose = Some(Box::new(move || {
            publish.send_replace(successor);
        }));
    }
    let attachment = OutgoingAttachment::from_bytes("notes.txt", *b"hello");
    let report = tokio::time::timeout(
        Duration::from_secs(5),
        session.send_with_attachments("go", vec![attachment]),
    )
    .await??;
    assert_eq!(report.status, TurnStatus::Completed);
    assert!(Arc::ptr_eq(&session.port, &next));
    assert_eq!(chunks(&files), [[0]], "no byte is stored twice");
    let submits = submits(&files);
    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0].files, ["f-0"]);
    Ok(())
}

#[tokio::test]
async fn a_lost_upload_without_a_successor_sends_no_prompt() {
    let files = Arc::new(HostFiles::default());
    if let Ok(mut lose) = files.lose_chunk.lock() {
        *lose = Some(Box::new(|| {}));
    }
    let mut session = offering(answering(&files));
    let attachment = OutgoingAttachment::from_bytes("notes.txt", *b"hello");
    assert!(matches!(
        session.send_with_attachments("go", vec![attachment]).await,
        Err(SdkError::Turn { .. })
    ));
    assert_eq!(chunks(&files), [[0]]);
    assert!(submits(&files).is_empty());
}

#[tokio::test]
async fn a_replayed_reference_is_listed_once_and_read_within_the_limit() -> TestResult {
    let message = TurnEvent::ItemAdded {
        turn_id: TurnId::from_str("t"),
        item: TurnItem::UserMessage(UserMessageItem {
            files: vec![SessionFileRef {
                file_id: "f-0".to_owned(),
                name: "notes.txt".to_owned(),
                mime: "text/plain".to_owned(),
                size_bytes: 5,
                sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
                    .to_owned(),
            }],
            file_context: String::new(),
            id: harw_types::ItemId::from_str("m"),
            content: vec![ContentPart::Media {
                media: MediaRef::new(
                    harw_types::ContentDigest::of(b"hello"),
                    ImageFormat::Png,
                    5,
                    1,
                    1,
                )?,
                detail: None,
            }],
        }),
    };
    let head = Cursor {
        generation: 0,
        durable: 5,
        live: 0,
    };
    let files = Arc::new(HostFiles::default());
    let mut session = offering(ScriptPort {
        // The first copy is history from before the attachment.
        queue: Arc::new(Mutex::new(
            vec![at(0, 3, 0, message.clone()), at(0, 5, 1, message)].into(),
        )),
        files: Arc::clone(&files),
        ..ScriptPort::default()
    });
    session.observed = head;
    session.tracker = StreamTracker::new(head);
    let listed = session.attachments().await?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].name(), Some("notes.txt"));
    assert!(!listed[0].is_image() && listed[1].is_image());
    assert!(!format!("{listed:?}").contains("2cf24d"));
    for attachment in &listed {
        assert!(matches!(
            session.read_attachment(attachment, 4).await,
            Err(SdkError::InvalidInput { .. })
        ));
        assert_eq!(session.read_attachment(attachment, 5).await?, b"hello");
    }
    assert_eq!(files.reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    Ok(())
}

#[test]
fn rights_need_the_request_and_the_matching_capability() {
    let mut ack = HelloAck {
        wire_minor: 0,
        features: harw_session_client::attachment_features()
            .map(str::to_owned)
            .to_vec(),
        host_epoch: 1,
        granted: ClientCaps::ALL,
    };
    let full = AttachmentRights::negotiated(true, &ack);
    assert!(full.send.files && full.send.images && full.read.media);
    let unasked = AttachmentRights::negotiated(false, &ack);
    assert!(!unasked.send.files && !unasked.read.files);
    ack.granted.steer = false;
    let observer = AttachmentRights::negotiated(true, &ack);
    assert!(!observer.send.files && observer.read.files);
    ack.features
        .retain(|name| name != features::STAGED_IMAGES_V1);
    ack.granted.steer = true;
    let plain = AttachmentRights::negotiated(true, &ack);
    assert!(plain.send.files && !plain.send.images);
}

#[test]
fn only_a_regular_file_is_opened() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("notes.txt");
    std::fs::write(&path, "hello")?;
    let shown = format!("{:?}", OutgoingAttachment::from_file(&path)?);
    assert!(shown.contains("notes.txt") && shown.contains('5'));
    assert!(!shown.contains("hello"));
    assert!(OutgoingAttachment::from_file(directory.path()).is_err());
    assert!(OutgoingAttachment::from_file(directory.path().join("none")).is_err());
    #[cfg(unix)]
    {
        let link = directory.path().join("link.txt");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(OutgoingAttachment::from_file(link).is_err());
    }
    Ok(())
}

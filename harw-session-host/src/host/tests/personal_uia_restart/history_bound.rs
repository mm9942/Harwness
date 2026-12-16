//! Every successful personal append must remain within the history reader's budget.

use std::io::Write as _;

use harw_session_store::{RecordKind, TranscriptRecord, head, reader::MAX_RECORD_BYTES};
use harw_types::ThreadRef;
use jiff::Timestamp;

use super::*;

const LIMIT: usize = 16 * 1024 * 1024;
// Avoid occupying three of the four shared history readers with full-size
// fixtures while unrelated tests are issuing their own short reads.
static LARGE_SNAPSHOTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn answer(text: String) -> TurnItem {
    TurnItem::AssistantMessage(AssistantMessageItem {
        id: ItemId::new(),
        content: vec![ContentPart::Text { text }],
        phase: Some(MessagePhase::FinalAnswer),
    })
}

fn question(id: ItemId) -> TurnItem {
    TurnItem::UserMessage(UserMessageItem {
        id,
        content: vec![ContentPart::Text {
            text: "hello".into(),
        }],
        files: Vec::new(),
        file_context: String::new(),
    })
}

fn line(session: &SessionId, sequence: u64, item: &TurnItem) -> TestResult<String> {
    Ok(TranscriptRecord {
        session_id: session.clone(),
        thread: ThreadRef::try_from_str(session.as_str())?,
        sequence,
        recorded_at: Timestamp::MAX,
        kind: RecordKind::Item,
        payload: serde_json::to_value(item)?,
    }
    .to_jsonl_line()?)
}

// Valid legacy whitespace counts against the file limit even though canonical
// replay ignores it. End with a real record for the reverse head scan.
fn fill(store: &TranscriptStore, session: &SessionId, remaining: usize) -> TestResult {
    let last = line(session, 0, &answer("earlier".into()))?;
    let mut padding = LIMIT - remaining - last.len();
    let mut file = std::fs::File::create(store.transcript_path(session)?)?;
    let mut block = vec![b' '; MAX_RECORD_BYTES];
    while padding > 0 {
        let size = padding.min(block.len());
        block[size - 1] = b'\n';
        file.write_all(&block[..size])?;
        padding -= size;
    }
    file.write_all(last.as_bytes())?;
    file.sync_all()?;
    assert_eq!(
        usize::try_from(head(store, session)?.len)?,
        LIMIT - remaining
    );
    Ok(())
}

async fn writer(
    author: &Arc<HostConnection>,
    record: &PersonalUiaRecord,
    durable: u64,
) -> TestResult<AssistantTurnWriter> {
    let grant = author
        .admit_persistent_uia(record.instance.instance_id.clone(), SendMessage)
        .await?;
    let target = AssistantTurnTarget {
        instance: grant.instance().clone(),
        canonical_session: record.canonical_session.clone(),
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        model_route: record.model_route.clone().ok_or("missing route")?,
        expected_head: Cursor {
            durable,
            ..Cursor::default()
        },
    };
    Ok(author.acquire_persistent_uia_writer(grant, target)?)
}

#[tokio::test]
async fn reply_without_receipt_space_preserves_the_committed_user_for_retry() -> TestResult {
    let _serial = LARGE_SNAPSHOTS.lock().await;
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let (author, instance, _) = mount(
        &fx.host,
        root.path(),
        &record,
        Arc::new(|effect| effect()),
        &[],
    )
    .await?;
    let store = TranscriptStore::new(&root.path().join("transcript"));
    let session = &record.canonical_session;
    fill(&store, session, 4096)?;
    let request = ItemId::new();
    let user =
        canonical_persistent_uia_user_message_id(&record.instance, author.identity(), &request)?;
    let turn = writer(&author, &record, 1).await?;
    turn.append_turn(&question(user.clone()))?;
    let snapshot = store.snapshot_reader(session, u64::try_from(LIMIT)?)?;
    let remaining = LIMIT - usize::try_from(head(&store, session)?.len)?;
    // The full escaped reply fits on its own. Its completion would not.
    let width = remaining - line(session, 2, &answer(String::new()))?.len() - 64;
    let reply = answer(format!("ok{}", "\n".repeat((width - 2) / 2)));
    assert!(line(session, 2, &reply)?.len() <= remaining);
    let mut attempted = false;
    let result = turn.append_disclosed_reply(&reply, |append| {
        attempted = true;
        append()
    });
    assert!(matches!(result, Err(HostError::Storage(_))));
    assert!(!attempted);
    assert!(matches!(turn.append_turn(&reply), Err(HostError::Revoked)));
    assert!(
        turn.complete_foreground_receipt(&user, reply.id(), ContentDigest::of(b"hello"))
            .is_err()
    );
    drop(turn);
    assert!(store.snapshot_is_current(session, &snapshot)?);
    let status = author
        .read_persistent_uia_submit_status(&instance, record.config_revision, &request)
        .await?;
    assert_eq!(
        status,
        AssistantSubmitStatus::UserCommitted {
            user_message: user.clone()
        }
    );
    assert!(writer(&author, &record, 1).await.is_err());
    // This is the exact canonical history consulted by the runtime's duplicate
    // request check before it starts a model turn.
    let retry = writer(&author, &record, 2).await?;
    let history = retry.read_history(NonZeroU64::MAX)?;
    assert_eq!(history.iter().filter(|item| item.id() == &user).count(), 1);
    assert!(history.iter().all(|item| item.id() != reply.id()));
    assert!(store.snapshot_is_current(session, &snapshot)?);
    Ok(())
}

#[tokio::test]
async fn long_completed_turn_stays_readable_when_no_further_turn_fits() -> TestResult {
    let _serial = LARGE_SNAPSHOTS.lock().await;
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let (author, instance, _) = mount(
        &fx.host,
        root.path(),
        &record,
        Arc::new(|effect| effect()),
        &[],
    )
    .await?;
    let store = TranscriptStore::new(&root.path().join("transcript"));
    let session = &record.canonical_session;
    fill(&store, session, 64 * 1024)?;
    let request = ItemId::new();
    let user =
        canonical_persistent_uia_user_message_id(&record.instance, author.identity(), &request)?;
    let turn = writer(&author, &record, 1).await?;
    turn.append_turn(&question(user.clone()))?;
    let remaining = LIMIT - usize::try_from(head(&store, session)?.len)?;
    let width = remaining - line(session, 2, &answer(String::new()))?.len() - 1100;
    let reply = answer("⚓".repeat(width / 3));
    turn.append_turn(&reply)?;
    turn.complete_foreground_receipt(&user, reply.id(), ContentDigest::of(b"hello"))?;
    drop(turn);
    let snapshot = store.snapshot_reader(session, u64::try_from(LIMIT)?)?;
    let pending = ItemId::new();
    let id =
        canonical_persistent_uia_user_message_id(&record.instance, author.identity(), &pending)?;
    let input = question(id);
    // The user line alone fits, but there is no room for even a minimal pair.
    let remaining = LIMIT - usize::try_from(head(&store, session)?.len)?;
    assert!(line(session, 4, &input)?.len() <= remaining);
    for _ in 0..2 {
        let turn = writer(&author, &record, 4).await?;
        assert!(turn.append_turn(&input).is_err());
        assert!(store.snapshot_is_current(session, &snapshot)?);
    }
    let status = author
        .read_persistent_uia_submit_status(&instance, record.config_revision, &pending)
        .await?;
    assert_eq!(status, AssistantSubmitStatus::Unknown);
    let status = author
        .read_persistent_uia_submit_status(&instance, record.config_revision, &request)
        .await?;
    assert_eq!(
        status,
        AssistantSubmitStatus::Completed {
            user_message: user,
            assistant_message: reply.id().clone(),
        }
    );
    let page = author
        .read_persistent_uia_history(AssistantHistoryRequest {
            instance_id: record.instance.instance_id.clone(),
            config_revision: record.config_revision,
            before: None,
            limit: NonZeroU16::MIN,
        })
        .await?;
    let mut next = page.part_cursors().pop();
    assert!(next.is_some());
    let mut joined = page.messages.first().ok_or("missing reply")?.text.clone();
    while let Some(cursor) = next {
        let part = author.read_persistent_uia_history_part(&cursor).await?;
        joined.push_str(&part.part.text);
        next = part.next;
    }
    assert_eq!(joined, "⚓".repeat(width / 3));
    Ok(())
}

#[tokio::test]
async fn receipt_rechecks_the_current_file_length_even_when_sequence_is_unchanged() -> TestResult {
    let _serial = LARGE_SNAPSHOTS.lock().await;
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let record = create_record(root.path())?;
    let (author, instance, _) = mount(
        &fx.host,
        root.path(),
        &record,
        Arc::new(|effect| effect()),
        &[],
    )
    .await?;
    let store = TranscriptStore::new(&root.path().join("transcript"));
    let session = &record.canonical_session;
    fill(&store, session, 4096)?;
    let request = ItemId::new();
    let (turn, user, reply) = write_pair(&author, &record, &request, 1).await?;
    // Simulate a changed file between the reply and the terminal witness.
    // Blank lines are valid, count as bytes, and never advance the sequence.
    let bytes = LIMIT - usize::try_from(head(&store, session)?.len)?;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(store.transcript_path(session)?)?;
    file.write_all(&vec![b'\n'; bytes])?;
    file.sync_all()?;
    drop(file);
    assert_eq!(head(&store, session)?.next_sequence, 3);
    let snapshot = store.snapshot_reader(session, u64::try_from(LIMIT)?)?;
    assert!(matches!(
        turn.complete_foreground_receipt(&user, &reply, ContentDigest::of(b"hello")),
        Err(HostError::Storage(_))
    ));
    drop(turn);
    assert!(store.snapshot_is_current(session, &snapshot)?);
    let status = author
        .read_persistent_uia_submit_status(&instance, record.config_revision, &request)
        .await?;
    assert_eq!(
        status,
        AssistantSubmitStatus::UserCommitted { user_message: user }
    );
    Ok(())
}

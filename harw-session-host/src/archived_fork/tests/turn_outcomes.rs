use super::*;
use harw_protocol::items::{
    ANSWERED_IMAGES_NOTICE, ARCHIVED_IMAGE_ANSWER_NOTICE, CANCELLED_TURN_NOTICE,
    REJECTED_IMAGES_NOTICE, ResultTrust, ToolCallItem, ToolCallResult, ToolResultItem,
};

fn notice(name: &str, message: &str, retryable: bool) -> TurnItem {
    TurnItem::Error(ErrorItem {
        id: id(name),
        message: message.into(),
        retryable,
    })
}

fn tool_pair() -> [TurnItem; 2] {
    let call_id = harw_types::ToolCallId::from_str("private-call-id");
    [
        TurnItem::ToolCall(ToolCallItem {
            id: id("call-record"),
            call_id: call_id.clone(),
            tool_name: "hidden-tool".into(),
            arguments: json!({"query":"private-argument"}),
        }),
        TurnItem::ToolResult(ToolResultItem {
            id: id("result-record"),
            call_id,
            result: ToolCallResult::success(json!("unpublished-output")),
            duration_ms: 1,
            trust: ResultTrust::Untrusted,
        }),
    ]
}

fn export(
    items: Vec<TurnItem>,
    clicked: usize,
) -> TestResult<Result<ArchivedPrefixV1, ArchivedForkError>> {
    let dir = tempfile::tempdir()?;
    let store = TranscriptStore::new(dir.path());
    let sid = SessionId::new();
    let clicked = ArchivedRowV1 {
        sequence: u64::try_from(clicked)? + 1,
        id: items[clicked].id().clone(),
    };
    let count = items.len();
    let mut records = vec![mark(&sid, 0, START, count)];
    for (index, row) in items.into_iter().enumerate() {
        records.push(item(&sid, u64::try_from(index)? + 1, row));
    }
    records.push(mark(&sid, u64::try_from(count)? + 1, END, count));
    store.append_group(&records)?;
    let checkpoint =
        capture_checkpoint_v1(&store, &sid, checkpoint_next(u64::try_from(count)? + 2))
            .expect("committed source");
    Ok(export_prefix(&store, &sid, &checkpoint, &clicked))
}

#[test]
fn refused_media_keeps_the_outcome_on_its_row_and_on_a_later_fork() -> TestResult {
    let photo = fixture_media("refused");
    let rows = vec![
        user("photo", "this one", Some(photo.clone())),
        notice("ordinary", "private provider detail", false),
        notice("refused", REJECTED_IMAGES_NOTICE, false),
        user("next", "a different question", None),
        assistant("answer", "a reply"),
        user("future", "outside", Some(fixture_media("later"))),
        notice("future-error", REJECTED_IMAGES_NOTICE, false),
    ];
    for (clicked, visible) in [(0, 1), (3, 3)] {
        let prefix = export(rows.clone(), clicked)?.expect("visible row");
        assert_eq!(prefix.rows.len(), visible);
        assert_eq!(prefix.media_refs().collect::<Vec<_>>(), [&photo]);
        let encoded = serde_json::to_string(&prefix)?;
        for absent in ["private provider detail", "outside", REJECTED_IMAGES_NOTICE] {
            assert!(!encoded.contains(absent));
        }
        let mut seed = prefix.into_seed();
        assert_eq!(seed.len(), visible + 1);
        assert_eq!(seed.next().expect("user").1.id(), &id("photo"));
        assert!(matches!(seed.next(), Some((when, TurnItem::Error(error)))
            if when == time(3) && error.id == id("refused") &&
               error.message == REJECTED_IMAGES_NOTICE && !error.retryable));
        assert_eq!(seed.len(), visible - 1);
    }
    assert_eq!(export(rows, 2)?, Err(ArchivedForkError::ClickNotVisible));
    Ok(())
}

#[test]
fn a_withdrawal_follows_the_partial_reply_but_never_an_unseen_request() -> TestResult {
    let rows = vec![
        user("stopped", "unfinished", None),
        assistant("partial", "part"),
        notice("withdrawal", CANCELLED_TURN_NOTICE, false),
        user("later", "hello", None),
    ];
    let prefix = export(rows.clone(), 3)?.expect("later row");
    assert_eq!(
        prefix
            .into_seed()
            .map(|(_, item)| item.id().clone())
            .collect::<Vec<_>>(),
        [id("stopped"), id("partial"), id("withdrawal"), id("later")]
    );
    let mut partial = export(rows, 1)?.expect("partial reply");
    assert_eq!(partial.clone().into_seed().len(), 3);
    let shown = DisplayedForkRowV1 {
        item_id: "partial".into(),
        role: DisplayedForkRoleV1::Assistant,
        body_digest: *blake3::hash(&harw_protocol::session_wire::displayed_fork_body_v1(
            "part",
            &[],
        )?)
        .as_bytes(),
    };
    let proof = ArchivedDisplayedPrefixV1 {
        row_count: 1,
        digest: *blake3::hash(&archived_displayed_prefix_v1(&[shown])?).as_bytes(),
    };
    partial.restrict_to_displayed(&proof).expect("exact suffix");
    assert_eq!(
        partial
            .into_seed()
            .map(|(_, item)| item.id().clone())
            .collect::<Vec<_>>(),
        [id("partial")]
    );
    Ok(())
}

#[test]
fn retain_only_exact_applicable_nonretryable_outcomes() -> TestResult {
    let rows = vec![
        user("photo", CANCELLED_TURN_NOTICE, Some(fixture_media("old"))),
        notice("transient", REJECTED_IMAGES_NOTICE, true),
        assistant("reply", REJECTED_IMAGES_NOTICE),
        notice("too-late", REJECTED_IMAGES_NOTICE, false),
        user("another", "more", None),
        notice("no-image", REJECTED_IMAGES_NOTICE, false),
        notice("quoted", &format!("quoted: {CANCELLED_TURN_NOTICE}"), false),
        notice("older", ANSWERED_IMAGES_NOTICE, false),
        user("stop", "withdraw", None),
        notice("empty-stream", CANCELLED_TURN_NOTICE, false),
    ];
    let seed = export(rows, 8)?.expect("last request").into_seed();
    let notices = seed
        .filter_map(|(_, item)| match item {
            TurnItem::Error(error) => Some(error.message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(notices, [ANSWERED_IMAGES_NOTICE, CANCELLED_TURN_NOTICE]);
    Ok(())
}

#[test]
fn a_tool_only_reply_can_prove_older_images_were_answered_without_exporting_the_tool() -> TestResult
{
    let [call, result] = tool_pair();
    let mut rows = vec![
        user("photo", "inspect", Some(fixture_media("seen"))),
        call,
        result,
        user("next", "go on", None),
    ];
    let plain = export(rows.clone(), 3)?.expect("no limit");
    assert_eq!(plain.into_seed().len(), 2);
    rows.push(notice("limit", ANSWERED_IMAGES_NOTICE, false));
    let seed: Vec<_> = export(rows, 3)?
        .expect("older limit")
        .into_seed()
        .map(|(_, item)| item)
        .collect();
    assert!(matches!(seed.as_slice(), [
        TurnItem::UserMessage(_),
        TurnItem::Error(answer),
        TurnItem::UserMessage(_),
        TurnItem::Error(limit),
    ] if answer.message == ARCHIVED_IMAGE_ANSWER_NOTICE && !answer.retryable
        && limit.message == ANSWERED_IMAGES_NOTICE));
    let encoded = serde_json::to_string(&seed)?;
    for private in [
        "private-call-id",
        "hidden-tool",
        "private-argument",
        "unpublished-output",
    ] {
        assert!(!encoded.contains(private));
    }
    let again: Vec<_> = export(seed, 2)?
        .expect("fork of a fork")
        .into_seed()
        .map(|(_, item)| item)
        .collect();
    assert_eq!(serde_json::to_string(&again)?, encoded);
    Ok(())
}

#[test]
fn a_selected_request_keeps_withdrawal_after_a_tool_round_only_until_the_next_message() -> TestResult
{
    let [call, result] = tool_pair();
    let rows = vec![
        user("stopped", "withdraw me", None),
        call,
        result,
        notice("first", CANCELLED_TURN_NOTICE, false),
        user("later", "outside", None),
        notice("second", CANCELLED_TURN_NOTICE, false),
    ];
    let seed = export(rows, 0)?.expect("selected request").into_seed();
    assert_eq!(
        seed.map(|(_, item)| item.id().clone()).collect::<Vec<_>>(),
        [id("stopped"), id("first")]
    );
    Ok(())
}

#[test]
fn rejecting_one_photo_does_not_drop_the_answer_to_an_earlier_one() -> TestResult {
    let [call, result] = tool_pair();
    let rows = vec![
        user("old", "first", Some(fixture_media("seen"))),
        user("new", "second", Some(fixture_media("refused"))),
        notice("refuse-new", REJECTED_IMAGES_NOTICE, false),
        user("retry", "please proceed", None),
        call,
        result,
        user("another", "follow-up", None),
        notice("limit", ANSWERED_IMAGES_NOTICE, false),
    ];
    let notices = export(rows, 6)?
        .expect("newest row")
        .into_seed()
        .filter_map(|(_, item)| match item {
            TurnItem::Error(error) => Some(error.message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        notices,
        [
            REJECTED_IMAGES_NOTICE,
            ARCHIVED_IMAGE_ANSWER_NOTICE,
            ANSWERED_IMAGES_NOTICE
        ]
    );
    Ok(())
}

#[test]
fn outcomes_also_count_against_the_export_limit() -> TestResult {
    let mut rows = vec![user("one", "request", None)];
    for n in 0..MAX_EXPORT_ROWS {
        rows.push(notice(&format!("notice-{n}"), CANCELLED_TURN_NOTICE, false));
    }
    assert_eq!(export(rows, 0)?, Err(ArchivedForkError::ExceedsLimit));
    Ok(())
}

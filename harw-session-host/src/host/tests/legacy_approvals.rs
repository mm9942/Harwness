//! A pending row alone grants no authority and must not strand a different turn.

use std::{fs, path::Path};

use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_types::ToolCallId;

use super::*;
use crate::approvals::ApprovalBackend as _;
use crate::host::UNBOUND_APPROVAL_NOTICE;

#[derive(Default)]
struct Roster {
    requests: Vec<ApprovalRequest>,
    unbound: usize,
    incomplete: bool,
}

async fn roster(frames: &mut Box<dyn FrameSource>, session: &SessionId) -> TestResult<Roster> {
    let mut result = Roster::default();
    for _ in 0..64 {
        let frame = next_frame(frames).await?;
        assert_eq!(&frame.session_id, session);
        match frame.frame {
            SessionFrame::ApprovalRequested(request) => result.requests.push(request),
            SessionFrame::Session(SessionEvent::SessionError {
                session_id,
                message,
                retryable,
            }) if message == UNBOUND_APPROVAL_NOTICE => {
                assert_eq!(&session_id, session);
                assert!(!retryable);
                result.unbound += 1;
            }
            SessionFrame::Session(SessionEvent::SessionError { message, .. })
                if message == APPROVAL_REPLAY_INCOMPLETE_NOTICE =>
            {
                result.incomplete = true
            }
            SessionFrame::Presence { .. } => return Ok(result),
            _ => {}
        }
    }
    Err("missing attachment boundary".into())
}

fn durable_host(
    root: &Path,
    transcripts: Arc<MemoryTranscripts>,
    identity: &ClientIdentity,
) -> TestResult<(SessionHost, Arc<FakeDriver>)> {
    let backend = Arc::new(crate::DurableApprovals::open(root)?);
    let mut driver = FakeDriver::new(Arc::clone(&transcripts), Arc::new(MemoryApprovals::new()));
    driver.park = true;
    driver.durable_approvals = Some((Arc::clone(&backend), identity.actor.clone()));
    let driver = Arc::new(driver);
    let host = SessionHost::open(
        HostConfig::new(root.to_path_buf()),
        driver.clone(),
        transcripts,
        backend,
    )?;
    Ok((host, driver))
}

fn row(session: &SessionId, id: ItemId, identity: &ClientIdentity) -> ApprovalRecord {
    ApprovalRecord {
        request: id,
        session: session.clone(),
        call_id: ToolCallId::new(),
        actor: identity.actor.clone(),
        issued_at: jiff::Timestamp::now(),
        tenant: None,
    }
}

async fn live_request(frames: &mut Box<dyn FrameSource>) -> TestResult<ApprovalRequest> {
    let frame = wait_for(frames, |frame| {
        matches!(frame, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let SessionFrame::ApprovalRequested(request) = frame.frame else {
        return Err("missing live approval".into());
    };
    Ok(request)
}

#[tokio::test]
async fn restart_preserves_unbound_record_and_replays_only_the_new_parked_request() -> TestResult {
    let answer = serde_json::json!({
        "answers": [{"question": "Which report?", "selected": ["Weekly"]}]
    })
    .to_string();
    for (prompt, decision, reason) in [
        (
            "structured question",
            ReviewDecision::Approved,
            Some(answer),
        ),
        ("permission request", ReviewDecision::Rejected, None),
    ] {
        let fx = fixture_with(|driver| driver.park = true)?;
        let identity = local(1, PermissionTier::Operator);
        let first = connect(&fx.host, identity.clone()).await?;
        let session = first.create(CreateParams::default()).await?.session_id;
        let (_, mut frames) = first.attach(attach(&session, None)).await?;
        first
            .submit(submit(&session, "old", "old", Cursor::default()))
            .await?;
        let old = live_request(&mut frames).await?;
        let root = fx._dir.path();
        let store = ApprovalStore::new(root);
        let legacy = row(&session, ItemId::try_from_str(old.id.as_str())?, &identity);
        store.issue(&legacy)?;
        let pending = store
            .root()
            .join(session.as_str())
            .join(format!("{}.pending.json", old.id.as_str()));
        let original = fs::read(&pending)?;
        drop(frames);

        let (host, driver) = durable_host(root, Arc::clone(&fx.driver.transcripts), &identity)?;
        let phone = connect(&host, identity).await?;
        let (ack, mut frames) = phone.attach(attach(&session, None)).await?;
        assert_eq!(ack.session.state, HostedState::Interrupted);
        let initial = roster(&mut frames, &session).await?;
        assert_eq!(initial.unbound, 1);
        assert!(!initial.incomplete && initial.requests.is_empty());
        let stale = ApprovalRespondParams {
            request_id: old.id,
            decision: ReviewDecision::Approved,
            reason: None,
        };
        assert!(matches!(
            phone.respond_sync(&stale),
            Err(HostError::Denied(_))
        ));
        phone.resume(session.clone()).await?;
        phone
            .submit(submit(&session, prompt, "new", ack.head))
            .await?;
        let active = live_request(&mut frames).await?;
        let id = ItemId::try_from_str(active.id.as_str())?;
        store.mark_hosted_turn(&session, &id)?;
        phone.detach(session.clone()).await?;
        let (_, mut replay) = phone.attach(attach(&session, None)).await?;
        let current = roster(&mut replay, &session).await?;
        assert_eq!(current.unbound, 1);
        assert!(!current.incomplete);
        assert_eq!(current.requests.len(), 1);
        assert_eq!(
            serde_json::to_value(current.requests.first())?,
            serde_json::to_value(&active)?
        );
        let params = ApprovalRespondParams {
            request_id: active.id,
            decision,
            reason,
        };
        assert_eq!(
            phone.respond(params.clone()).await?,
            RespondResult::Resolved
        );
        wait_idle(&phone, &session).await?;
        assert!(matches!(
            phone.respond(params.clone()).await?,
            RespondResult::AlreadyResolved { .. }
        ));
        let decision = store
            .resolution(&session, &id)?
            .ok_or("missing new decision")?;
        assert_eq!(decision.decision, params.decision);
        assert_eq!(decision.comment, params.reason);
        assert_eq!(driver.approval_resumes.load(Ordering::SeqCst), 1);
        assert_eq!(fx.driver.approval_resumes.load(Ordering::SeqCst), 0);
        let (_, mut replay) = phone.attach(attach(&session, None)).await?;
        let done = roster(&mut replay, &session).await?;
        assert_eq!(done.unbound, 1);
        assert!(!done.incomplete && done.requests.is_empty());
        assert_eq!(fs::read(&pending)?, original);
        assert!(store.payload(&session, &legacy.request)?.is_none());
        assert!(store.resolution(&session, &legacy.request)?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn running_turn_keeps_unmarked_request_incomplete_until_identity_is_known() -> TestResult {
    let root = tempfile::tempdir()?;
    let identity = local(1, PermissionTier::Operator);
    let transcripts = Arc::new(MemoryTranscripts::new());
    let gate = Arc::new(Notify::new());
    let mut driver = FakeDriver::new(Arc::clone(&transcripts), Arc::new(MemoryApprovals::new()));
    driver.gate = Some(Arc::clone(&gate));
    let host = SessionHost::open(
        HostConfig::new(root.path().to_path_buf()),
        Arc::new(driver),
        transcripts,
        Arc::new(crate::DurableApprovals::open(root.path())?),
    )?;
    let phone = connect(&host, identity.clone()).await?;
    let session = phone.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = phone.attach(attach(&session, None)).await?;
    phone
        .submit(submit(&session, "hold", "active", Cursor::default()))
        .await?;
    wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))
    })
    .await?;

    // Reattach between the core's issue and the bridge's mark, bind and publish.
    let store = ApprovalStore::new(root.path());
    let id = ItemId::new();
    store.issue(&row(&session, id.clone(), &identity))?;
    let (ack, mut replay) = phone.attach(attach(&session, None)).await?;
    let current = roster(&mut replay, &session).await?;
    gate.notify_one();
    wait_idle(&phone, &session).await?;

    assert_eq!(ack.session.state, HostedState::Running);
    assert!(current.incomplete && current.requests.is_empty());
    assert_eq!(current.unbound, 0);
    assert!(store.payload(&session, &id)?.is_none());
    assert!(store.resolution(&session, &id)?.is_none());
    Ok(())
}

#[tokio::test]
async fn missing_active_payload_never_becomes_a_legacy_notice() -> TestResult {
    let root = tempfile::tempdir()?;
    let identity = local(1, PermissionTier::Operator);
    let (host, driver) = durable_host(root.path(), Arc::new(MemoryTranscripts::new()), &identity)?;
    let phone = connect(&host, identity).await?;
    let session = phone.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = phone.attach(attach(&session, None)).await?;
    phone
        .submit(submit(
            &session,
            "permission request",
            "active",
            Cursor::default(),
        ))
        .await?;
    let active = live_request(&mut frames).await?;
    let id = ItemId::try_from_str(active.id.as_str())?;
    let store = ApprovalStore::new(root.path());
    let payload = store
        .root()
        .join(session.as_str())
        .join(format!("{id}.payload.json"));
    fs::remove_file(payload)?;
    let (_, mut frames) = phone.attach(attach(&session, None)).await?;
    let current = roster(&mut frames, &session).await?;
    assert_eq!(current.unbound, 0);
    assert!(current.incomplete && current.requests.is_empty());
    assert!(matches!(
        phone.respond_sync(&ApprovalRespondParams {
            request_id: active.id,
            decision: ReviewDecision::Approved,
            reason: None,
        }),
        Err(HostError::Storage(_))
    ));
    assert!(store.resolution(&session, &id)?.is_none());
    assert_eq!(driver.approval_resumes.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn only_unambiguous_unmarked_missing_payloads_are_candidates() -> TestResult {
    let identity = local(1, PermissionTier::Operator);
    for failure in [
        "missing",
        "corrupt",
        "linked",
        "directory",
        "marked",
        "ambiguous",
        "bad-marker",
        "wrong-key",
    ] {
        let root = tempfile::tempdir()?;
        let store = ApprovalStore::new(root.path());
        let backend = crate::DurableApprovals::open(root.path())?;
        let session = SessionId::new();
        let id = ItemId::new();
        store.issue(&row(&session, id.clone(), &identity))?;
        let dir = store.root().join(session.as_str());
        let payload = dir.join(format!("{id}.payload.json"));
        match failure {
            "missing" => {}
            "corrupt" => fs::write(&payload, b"{")?,
            "linked" => std::os::unix::fs::symlink(dir.join("missing-target"), &payload)?,
            "directory" => fs::create_dir(&payload)?,
            "marked" => store.mark_hosted_turn(&session, &id)?,
            "ambiguous" => store.issue(&row(&SessionId::new(), id.clone(), &identity))?,
            "bad-marker" | "wrong-key" => {
                let pending = dir.join(format!("{id}.pending.json"));
                let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&pending)?)?;
                if failure == "bad-marker" {
                    value["hosted_turn"] = serde_json::json!("untrusted");
                } else {
                    value["request"] = serde_json::json!("another-id");
                }
                fs::write(pending, serde_json::to_vec(&value)?)?;
            }
            _ => return Err("unknown fixture".into()),
        }
        assert!(
            matches!(backend.pending(&session), Err(HostError::Storage(_))),
            "{failure}"
        );
        if failure == "wrong-key" {
            let request = ApprovalId::try_from_str(id.as_str())?;
            assert!(matches!(
                backend.is_pending_hosted_turn(&session, &request),
                Err(HostError::Storage(_))
            ));
            assert!(backend.pending_for_attachment(&session).is_err());
            assert!(store.resolution(&session, &id)?.is_none());
            continue;
        }
        assert!(
            backend.pending_for_attachment(&session)?.incomplete,
            "{failure}"
        );
        let (replay, unbound) = backend.pending_with_unbound_ids(&session)?;
        assert!(replay.requests.is_empty());
        if failure == "missing" {
            assert_eq!(unbound, vec![ApprovalId::try_from_str(id.as_str())?]);
            assert!(!replay.incomplete);
        } else {
            assert!(unbound.is_empty() && replay.incomplete, "{failure}");
        }
        assert!(store.resolution(&session, &id)?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn legacy_notice_cannot_clear_a_second_unreadable_request_or_a_stale_epoch() -> TestResult {
    let root = tempfile::tempdir()?;
    let identity = local(1, PermissionTier::Operator);
    let transcripts = Arc::new(MemoryTranscripts::new());
    let (host, _) = durable_host(root.path(), Arc::clone(&transcripts), &identity)?;
    let phone = connect(&host, identity.clone()).await?;
    let session = phone.create(CreateParams::default()).await?.session_id;
    let store = ApprovalStore::new(root.path());
    let older = row(&session, ItemId::new(), &identity);
    store.issue(&older)?;
    let other = row(&session, ItemId::new(), &identity);
    store.issue_with_payload(&other, &serde_json::json!({"unexpected": "field"}))?;

    let (_, mut frames) = phone.attach(attach(&session, None)).await?;
    let mixed = roster(&mut frames, &session).await?;
    assert_eq!(mixed.unbound, 1);
    assert!(mixed.incomplete && mixed.requests.is_empty());
    let (_replacement, _) = durable_host(root.path(), transcripts, &identity)?;
    let (_, mut frames) = phone.attach(attach(&session, None)).await?;
    let retired = roster(&mut frames, &session).await?;
    assert_eq!(retired.unbound, 0);
    assert!(retired.incomplete && retired.requests.is_empty());
    assert!(store.resolution(&session, &older.request)?.is_none());
    assert!(store.resolution(&session, &other.request)?.is_none());
    Ok(())
}

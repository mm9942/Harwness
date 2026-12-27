use std::cell::Cell;

use harw_protocol::uia::{
    AssistantMemoryCandidateDraft as Draft, AssistantMemoryCandidateSource as CandidateSource,
    AssistantSensitivity,
};

use super::*;

fn draft() -> Draft {
    Draft {
        fact: "tea".into(),
        text: "I prefer green tea in the morning.".into(),
        sensitivity: AssistantSensitivity::Unspecified,
        valid_until: None,
    }
}

fn remember(id: ContentDigest) -> CandidateRequest {
    CandidateRequest::Remember {
        source: CandidateSource::Candidate { id },
        space: "a".into(),
        selection: 1,
        expected: 0,
        draft: draft(),
    }
}

fn edit(id: ContentDigest) -> CandidateRequest {
    CandidateRequest::Keep {
        source: CandidateSource::Candidate { id },
        expected: 1,
        draft: draft(),
    }
}

// Use a real sealed store. Change only the availability of the original
// source, including after the action is staged but before atomic publication.
fn decide(
    fixture: &ScanFixture,
    action: CandidateRequest,
    allowed: impl Fn() -> bool,
) -> TestResult<ResultView> {
    let context = fixture.rig.f.context(true);
    let namespace = fixture.rig.f.namespace()?;
    let mut store = store::Store::existing(context.instance, &namespace, true)?;
    let mut state = store.read()?;
    let enrollment = state.clients[&context.identity.slot()?].clone();
    let grant = context.send.ok_or("grant")?;
    let request = AssistantMemoryRequest {
        instance: fixture.source.instance.clone(),
        definition: context.record().definition.clone(),
        config_revision: context.record().config_revision,
        grant_revision: grant.revision,
        sharing_revision: Some(enrollment.revision),
        action: Request::Candidates { action },
    };
    request.validate()?;
    let mut deadline = enrollment.deadline(&context, grant.expires_at)?;
    let check = |origin: &learning::ReviewSource| {
        assert!(origin == &example_source(&context));
        allowed().then_some(()).ok_or(HostError::Revoked)
    };
    let review = candidates::ReviewGuard::new(&check);
    let (result, commit) = enrollment.stage(
        &context,
        &mut state,
        &request,
        store.head(),
        &mut deadline,
        &review,
    )?;
    if commit {
        store.commit(&state, deadline, || review.recheck())?;
    }
    Ok(result)
}

#[test]
fn withdrawal_blocks_edits_and_saves_but_allows_dismissal() -> TestResult {
    let fixture = ScanFixture::new()?;
    let (_, id) = publish_waiting(&fixture)?;
    let before = digest(&fixture.rig.f.state()?)?;
    assert!(decide(&fixture, edit(id), || false).is_err());
    assert!(decide(&fixture, remember(id), || false).is_err());
    let active = Cell::new(true);
    assert!(decide(&fixture, remember(id), || active.replace(false)).is_err());
    assert!(!active.get());
    assert_eq!(before, digest(&fixture.rig.f.state()?)?);
    decide(
        &fixture,
        CandidateRequest::Dismiss { id, expected: 1 },
        || false,
    )?;
    let state = fixture.rig.f.state()?;
    assert!(state.candidates.is_empty() && state.spaces["a"].records.is_empty());
    Ok(())
}

#[test]
fn an_edit_cannot_replace_the_source_and_a_receipt_needs_no_history() -> TestResult {
    let fixture = ScanFixture::new()?;
    let (_, id) = publish_waiting(&fixture)?;
    assert!(matches!(
        decide(&fixture, edit(id), || true)?,
        ResultView::Changed { replay: false, .. }
    ));
    assert!(matches!(
        decide(&fixture, edit(id), || false)?,
        ResultView::Changed { replay: true, .. }
    ));
    assert!(decide(&fixture, remember(id), || false).is_err());
    let checks = Cell::new(0);
    let first = decide(&fixture, remember(id), || {
        checks.set(checks.get() + 1);
        true
    })?;
    assert!(matches!(first, ResultView::Changed { replay: false, .. }));
    assert_eq!(checks.get(), 2);
    let saved = digest(&fixture.rig.f.state()?)?;
    assert!(matches!(
        decide(&fixture, remember(id), || false)?,
        ResultView::Changed { replay: true, .. }
    ));
    assert_eq!(saved, digest(&fixture.rig.f.state()?)?);
    Ok(())
}

#[test]
fn a_waiting_review_cannot_be_redirected_to_a_different_space() -> TestResult {
    let fixture = ScanFixture::new()?;
    let (_, id) = publish_waiting(&fixture)?;
    fixture.rig.f.select(&["a", "b"], "b", 1)?;
    assert!(decide(&fixture, edit(id), || true).is_err());
    let mut redirected = remember(id);
    if let CandidateRequest::Remember {
        space, selection, ..
    } = &mut redirected
    {
        *space = "b".into();
        *selection = 2;
    }
    assert!(decide(&fixture, redirected, || true).is_err());
    fixture.rig.f.select(&["a", "b"], "a", 2)?;
    assert!(decide(&fixture, edit(id), || true).is_err());
    let mut returned = remember(id);
    if let CandidateRequest::Remember { selection, .. } = &mut returned {
        *selection = 3;
    }
    assert!(decide(&fixture, returned, || true).is_err());
    let state = fixture.rig.f.state()?;
    assert_eq!(state.candidates.len(), 1);
    assert!(state.spaces["a"].records.is_empty() && state.spaces["b"].records.is_empty());
    Ok(())
}

fn legacy_id(context: &Context<'_>, state: &State) -> Result<ContentDigest, HostError> {
    digest(&(
        "uia-chat-review-candidate/v1",
        &state.namespace,
        &context.identity,
        "a",
        ContentDigest::of(EXCERPT.as_bytes()),
    ))
}

#[test]
fn old_batch_without_source_expires_even_after_an_edit_and_needs_fresh_review() -> TestResult {
    let fixture = ScanFixture::new()?;
    let context = fixture.rig.f.context(true);
    let namespace = fixture.rig.f.namespace()?;
    let old = {
        let mut store = store::Store::existing(context.instance, &namespace, true)?;
        let mut state = store.read()?;
        let id = legacy_id(&context, &state)?;
        // The pre-release format put a general look-back origin on an
        // edited row. Only the batch had a receipt, no individual notice.
        let old_origin = serde_json::from_str(r#"{"kind":"look_back"}"#)?;
        let revision = NonZeroU64::new(2).ok_or("revision")?;
        state.hold(
            &context,
            learning::Notice {
                id,
                origin: old_origin,
                space: Some("a".into()),
                selection: 1,
                reason: AssistantMemoryCandidateReason::LookBack,
                created: context.now,
                revision,
            },
            &draft(),
        )?;
        let batch = ContentDigest::of(b"batch receipt without individual source");
        let next = mutations::increment(state.revision)?;
        state.settle_candidate(
            batch.to_string(),
            batch,
            next,
            NonZeroU64::MIN,
            store.head(),
        )?;
        store.commit(&state, Timestamp::MAX, || Ok(()))?;
        id
    };
    let state = fixture.rig.f.state()?;
    assert!(state.candidates_due(context.now));
    assert!(
        state
            .waiting(&context.identity, &old, context.now)
            .is_none()
    );
    assert!(decide(&fixture, remember(old), || true).is_err());
    let (_, fresh) = publish_waiting(&fixture)?;
    assert_ne!(old, fresh);
    assert!(decide(&fixture, remember(old), || true).is_err());
    assert!(decide(&fixture, remember(fresh), || false).is_err());
    let state = fixture.rig.f.state()?;
    assert_eq!(state.candidates.len(), 1);
    assert!(state.spaces["a"].records.is_empty());
    assert!(matches!(
        decide(&fixture, remember(fresh), || true)?,
        ResultView::Changed { replay: false, .. }
    ));
    Ok(())
}

#[test]
fn previous_owner_decisions_survive_the_change_in_review_ids() -> TestResult {
    let fixture = ScanFixture::new()?;
    let context = fixture.rig.f.context(true);
    for fence in [learning::Fence::Saved, learning::Fence::Dismissed] {
        let mut state = fixture.rig.f.state()?;
        let old = legacy_id(&context, &state)?;
        let key = state.fence_key(fence, &context.identity, &old)?;
        let next = mutations::increment(state.revision)?;
        state.settle_candidate(key, old, next, NonZeroU64::MIN, None)?;
        assert!(learning::review_id(&context, &state, "a", EXCERPT)?.is_none());
    }
    Ok(())
}

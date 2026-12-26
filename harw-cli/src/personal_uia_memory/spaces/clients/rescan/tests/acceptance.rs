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

//! End-to-end source fixture. Real owner CLI, Onion SDK and mounted evidence
//! readers share only the synthetic conversation in this temporary profile.
use super::*;
use harwness_sdk::{
    AssistantLearningAction as Action, AssistantLearningResult as Outcome,
    AssistantLearningScope as Scope, AssistantLearningValue as Choice, AssistantPresentationClient,
    PersonalUiaSelection,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor for two separately authenticated Owner devices"]
async fn learning_requires_verified_turn_specific_owner_policy_and_consumes_review_once()
-> TestResult {
    tokio::time::timeout(
        Duration::from_secs(720),
        Box::pin(run_fixture(FixtureScenario::LearningClients)),
    )
    .await?
}

pub(super) async fn exercise(
    fixture: &persona_revision::Fixture<'_>,
    a: &AssistantPresentationClient,
    b: &AssistantPresentationClient,
    phone_grant: NonZeroU64,
    peer_grant: NonZeroU64,
) -> TestResult {
    let home = fixture.root.join("home");
    let id = fixture.instance.key.instance_id.as_str();
    let grant_a = memory_clients::grant(fixture, fixture.phone, phone_grant)?;
    let grant_b = memory_clients::grant(fixture, fixture.peer, peer_grant)?;
    let mut selected = PersonalUiaSelection::default();
    selected.select(a.presentation(&fixture.instance).await?)?;
    let mut other = PersonalUiaSelection::default();
    other.select(b.presentation(&fixture.instance).await?)?;
    assert!(a.learning(&selected, grant_a, Action::List).await.is_err());
    let expiry = Timestamp::now()
        .checked_add(SignedDuration::from_secs(900))?
        .to_string();
    let configure = [
        "--instance",
        id,
        "learning",
        "configure",
        "--scope",
        "explain",
        "--field",
        "communication-style",
        "--learning-mode",
        "propose",
        "--allow-remote-review",
        "--expires-at",
        &expiry,
        "--interval-seconds",
        "1",
    ];
    let preview = persona::owner_cli(&home, &fixture.phone.id, &configure).await?;
    let approval = preview["confirmation"]
        .as_str()
        .ok_or("missing policy preview")?;
    let confirmed = [configure.as_slice(), &["--confirm", approval]].concat();
    let stored = persona::owner_cli(&home, &fixture.phone.id, &confirmed).await?;
    let directive = stored["directive"]
        .as_str()
        .ok_or("missing issued directive")?
        .replace("<value>", "concise");
    assert!(b.learning(&other, grant_b, Action::List).await.is_err());
    let initial = a.learning(&selected, grant_a, Action::List).await?;
    assert!(matches!(initial.result,Outcome::Pending{rows} if rows.is_empty()));
    {
        let mut conversation = a.open_conversation(&selected).await?;
        conversation.page(None, NonZeroU16::MIN).await?;
        assert!(conversation.can_submit());
        let reply = conversation
            .submit(&directive)
            .await
            .map_err(|_| "fixture message unavailable")?;
        assert!(matches!(reply, AssistantSubmitOutcome::Completed { .. }));
    }
    let pending = a.learning(&selected, grant_a, Action::List).await?;
    let exposed = serde_json::to_string(&pending)?;
    assert!(!exposed.contains("/prefer") && !exposed.contains(MODEL_REPLY));
    assert_eq!(pending.persona_revision, 0);
    let Outcome::Pending { rows } = pending.result else {
        return Err("pending observation required".into());
    };
    let [proposal] = rows.as_slice() else {
        return Err("exactly one proposal required".into());
    };
    assert_eq!(proposal.value, Choice::Concise);
    assert_eq!(proposal.scope, Scope::Explain);
    assert!(proposal.prior.is_none() && !proposal.correction);
    let decide = Action::Approve {
        review: proposal.review.clone(),
    };
    let applied = a.learning(&selected, grant_a, decide.clone()).await?;
    assert!(matches!(applied.result, Outcome::Applied));
    assert_eq!(applied.persona_revision, 1);
    assert!(a.learning(&selected, grant_a, decide).await.is_err());
    let status = persona::owner_cli(
        &home,
        &fixture.phone.id,
        &["--instance", id, "learning", "status"],
    )
    .await?;
    assert_eq!(status["persona_revision"], 1);
    assert_eq!(status["learning"]["observations"], 1);
    assert_eq!(status["learning"]["pending"], json!([]));
    let rotated = memory_clients::grant(fixture, fixture.phone, grant_a)?;
    assert!(a.learning(&selected, grant_a, Action::List).await.is_err());
    assert!(a.learning(&selected, rotated, Action::List).await.is_err());
    Ok(())
}

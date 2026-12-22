//! The ordinary Session channel must not negotiate any private owner review.
//! The separate ignored scenario exercises the real SDK, Owner CLI and mount.

use harw_protocol::{
    ClientCaps,
    channel::AssistantReview,
    uia::{AssistantMemoryAction as Operation, AssistantMemoryResult as ResultView},
};
use harwness_sdk::{AssistantPresentationClient, RemoteCallErrorKind, SdkError};

use super::*;

const PROJECT_FACT: &str = "The project milestone is in August.";

async fn project_source(
    fixture: &persona_revision::Fixture<'_>,
    expiry: &str,
) -> TestResult<std::path::PathBuf> {
    use harw_memory::{Fact, FactScope, FactStore, FactType};
    let repo = fixture.root.join("device-project");
    let source = FactStore::open(repo.join(".harw/memories"), FactScope::Project)?;
    let now = time::OffsetDateTime::now_utc();
    source.write(&Fact {
        name: "deadline".into(),
        description: "fixture milestone".into(),
        fact_type: FactType::Fact,
        scope: FactScope::Project,
        created: now,
        updated: now,
        confidence: 1.0,
        sources: Vec::new(),
        tags: Vec::new(),
        body: PROJECT_FACT.into(),
    })?;
    harw_home::trust_project(&fixture.root.join("home"), &repo)?;
    let project = harw_home::project_key(&repo);
    change(
        fixture,
        "project-source",
        &[
            "mount",
            "--space",
            "project",
            "--fact",
            "deadline",
            "--project-key",
            &project,
            "--expected-revision",
            "0",
        ],
        "",
    )
    .await?;
    change(
        fixture,
        "project-reader",
        &[
            "grant",
            "--right",
            "read",
            "--space",
            "project",
            "--fact",
            "deadline",
            "--expires-at",
            expiry,
        ],
        "",
    )
    .await?;
    Ok(repo)
}

pub(super) async fn reject_session(
    ingress: &RemoteIngress,
    gateway: &TestNode,
    device: &TestNode,
) -> TestResult {
    let verifier = TranscriptWrappedVerifier::new(pinned(&gateway.identity)?);
    for kind in AssistantReview::ALL {
        let mut options = ConnectOptions::new("regular session");
        options.requested_caps = Some(ClientCaps {
            observe: true,
            steer: true,
            ..ClientCaps::NONE
        });
        options.features = vec![kind.feature().to_owned()];
        let result = connect_node(
            NodeEndpoint {
                addr: ingress.addr().ok_or("loopback")?,
                expected_node: gateway.id.clone(),
            },
            &device.local,
            &verifier,
            options,
        )
        .await;
        if let Ok(connection) = result {
            assert!(
                connection
                    .hello_ack()
                    .features
                    .iter()
                    .all(|feature| AssistantReview::from_feature(feature).is_none())
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor for two separately authenticated Owner devices"]
async fn live_onion_only_enrolled_owner_can_view_and_revoke_a_memory_grant() -> TestResult {
    tokio::time::timeout(
        Duration::from_secs(720),
        Box::pin(run_fixture(FixtureScenario::MemoryClients)),
    )
    .await?
}

async fn change(
    fixture: &persona_revision::Fixture<'_>,
    id: &str,
    tail: &[&str],
    body: &str,
) -> TestResult {
    let home = fixture.root.join("home");
    let device = fixture.phone.id.as_str().to_owned();
    let instance = fixture.instance.key.instance_id.as_str().to_owned();
    let argv: Vec<String> = ["spaces", "--mutation-id", id]
        .into_iter()
        .chain(tail.iter().copied())
        .map(str::to_owned)
        .collect();
    let body = body.to_owned();
    tokio::task::spawn_blocking(move || -> TestResult {
        let args: Vec<_> = argv.iter().map(String::as_str).collect();
        let preview = owner_recall::command(&home, &device, &instance, &args, &body, None)?;
        let token = preview["confirmation"]
            .as_str()
            .ok_or("memory preview missing")?;
        let committed =
            owner_recall::command(&home, &device, &instance, &args, &body, Some(token))?;
        assert_eq!(committed["state"], "applied");
        Ok(())
    })
    .await?
}

pub(super) fn grant(
    fixture: &persona_revision::Fixture<'_>,
    device: &TestNode,
    previous: NonZeroU64,
) -> TestResult<NonZeroU64> {
    let registry = Arc::new(Registry::open(fixture.remote.to_owned())?);
    let id = DeviceId::try_from_str(device.id.as_str())?;
    let member = registry.owner_provisioning_membership(&id)?;
    let store = PersonalUiaGrantStore::from_directory(
        open_private(&fixture.remote.join(STORE).join("grants"))?,
        fixture.instance.clone(),
        registry,
    )?;
    Ok(store.grant(
        &member,
        Some(previous),
        Timestamp::now().checked_add(SignedDuration::from_secs(1800))?,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?)
}

pub(super) async fn exercise(
    fixture: &persona_revision::Fixture<'_>,
    a: &AssistantPresentationClient,
    b: &AssistantPresentationClient,
    phone_grant: NonZeroU64,
    peer_grant: NonZeroU64,
) -> TestResult {
    let selected = Box::pin(fixture.select(a, persona::PERSONA_NAME)).await?;
    let peer = Box::pin(fixture.select(b, persona::PERSONA_NAME)).await?;
    let grant_a = grant(fixture, fixture.phone, phone_grant)?;
    let grant_b = grant(fixture, fixture.peer, peer_grant)?;
    let expiry = Timestamp::now()
        .checked_add(SignedDuration::from_secs(900))?
        .to_string();
    change(fixture, "create", &["create", "--space", "ideas"], "").await?;
    let repo = project_source(fixture, &expiry).await?;
    change(
        fixture,
        "select",
        &[
            "select",
            "--read",
            "ideas,project",
            "--write",
            "ideas",
            "--expected-revision",
            "0",
        ],
        "",
    )
    .await?;
    change(
        fixture,
        "writer",
        &[
            "grant",
            "--right",
            "write",
            "--space",
            "ideas",
            "--expires-at",
            &expiry,
        ],
        "",
    )
    .await?;
    change(
        fixture,
        "label",
        &[
            "write",
            "--space",
            "ideas",
            "--fact",
            "label",
            "--expected-revision",
            "0",
        ],
        APPROVED_BODY,
    )
    .await?;
    change(
        fixture,
        "reader",
        &[
            "grant",
            "--right",
            "read",
            "--space",
            "ideas",
            "--fact",
            "label",
            "--expires-at",
            &expiry,
        ],
        "",
    )
    .await?;
    change(
        fixture,
        "share",
        &[
            "clients",
            "share",
            "--spaces",
            "ideas",
            "--project-records",
            "project:deadline",
            "--view",
            "--revoke",
            "--expires-at",
            &expiry,
        ],
        "",
    )
    .await?;
    let list = Operation::Search {
        query: "label".into(),
        offset: 0,
    };
    let reply = Box::pin(a.memory(&selected, grant_a, None, list.clone())).await?;
    let sharing = Some(reply.sharing_revision);
    assert!(!serde_json::to_string(&reply)?.contains(APPROVED_BODY));
    let ResultView::Records { rows, .. } = reply.result else {
        return Err("memory page".into());
    };
    let [row] = rows.as_slice() else {
        return Err("single authorized fact".into());
    };
    assert_eq!(row.fact, "label");
    let get = Operation::Get {
        space: row.space.clone(),
        fact: row.fact.clone(),
    };
    assert!(matches!(
        Box::pin(b.memory(&peer, grant_b, sharing, get.clone())).await,
        Err(SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityDenied
                | RemoteCallErrorKind::AuthorityRevoked
                | RemoteCallErrorKind::NotFound
        ))
    ));
    let read = Box::pin(a.memory(&selected, grant_a, sharing, get)).await?;
    assert!(matches!(read.result,ResultView::Record{text,..} if text.trim()==APPROVED_BODY));
    let operation = Operation::Revoke {
        space: row.space.clone(),
        fact: row.fact.clone(),
        expected: row.read_revision,
        right: harw_protocol::uia::AssistantMemoryRight::Read,
    };
    let reply = Box::pin(a.memory(&selected, grant_a, sharing, operation)).await?;
    assert!(matches!(
        reply.result,
        ResultView::Changed { replay: false, .. }
    ));
    let reply = Box::pin(a.memory(&selected, grant_a, sharing, list)).await?;
    assert!(matches!(reply.result,ResultView::Records{rows,..} if rows.is_empty()));
    let project = Operation::Get {
        space: "project".into(),
        fact: "deadline".into(),
    };
    let approved = Box::pin(a.memory(&selected, grant_a, sharing, project.clone())).await?;
    assert!(matches!(approved.result, ResultView::Record { row, text }
        if row.project && !row.can_save && text.trim() == PROJECT_FACT));
    assert!(matches!(
        Box::pin(b.memory(&peer, grant_b, sharing, project.clone())).await,
        Err(SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityDenied
                | RemoteCallErrorKind::AuthorityRevoked
                | RemoteCallErrorKind::NotFound
        ))
    ));
    harw_home::untrust_project(&fixture.root.join("home"), &repo)?;
    assert!(matches!(
        Box::pin(a.memory(&selected, grant_a, sharing, project)).await,
        Err(SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityDenied
                | RemoteCallErrorKind::AuthorityRevoked
                | RemoteCallErrorKind::NotFound
        ))
    ));
    change(
        fixture,
        "unproject",
        &[
            "clients",
            "unproject",
            "--space",
            "project",
            "--fact",
            "deadline",
        ],
        "",
    )
    .await?;
    let fresh = Box::pin(a.memory(&selected, grant_a, None, Operation::Overview)).await?;
    assert_ne!(Some(fresh.sharing_revision), sharing);
    let sharing = Some(fresh.sharing_revision);
    change(fixture, "close", &["clients", "revoke"], "").await?;
    assert!(matches!(
        Box::pin(a.memory(&selected, grant_a, sharing, Operation::Overview)).await,
        Err(SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityDenied
                | RemoteCallErrorKind::AuthorityRevoked
                | RemoteCallErrorKind::NotFound
        ))
    ));
    Ok(())
}

//! Exercise the installed Client supervisor with a managed SDK visit and a
//! separate authenticated predecessor visit. Use no standing gateway state.

use super::*;
use crate::{
    admin::membership::Registry, attach_cmd::hosted::FixtureCheckpoint,
    onion_rollover::SupervisedRoutes, personal_uia_cycle::integration_tests::owner_fixture,
};
use harw_node_transport::node_key_fingerprint;
use harw_onion::rotation::LocatorGeneration;
use harw_protocol::{
    SessionPort,
    channel::CLIENT_ONION_SERVICE,
    onion_rollover::{RolloverPlane, RouteScope},
    session_wire::CreateParams,
};
use harw_session_remote::{
    ConnectOptions, RemotePort, RoutePolicy,
    rollover::{PinMount, RolloverEnrollment, RolloverPhase},
};
use harw_session_ws::codec::{CloseReason, peer_close_error};
use tokio::time::{Instant as Deadline, timeout, timeout_at};

#[test]
#[ignore = "requires HARW_TEST_LIVE_CLIENT_OPERATOR=1 and two disposable Tor publishers"]
fn supervised_client_rotation_keeps_the_same_personal_assistant() -> TestResult {
    if std::env::var("HARW_TEST_LIVE_CLIENT_OPERATOR").as_deref() != Ok("1") {
        return Err("supervised Client network exercise must be explicitly enabled".into());
    }
    let root = tempfile::tempdir()?;
    let root = root.path().canonicalize()?;
    let mut fixture = owner_fixture(&root)?;
    let home = &fixture.home;
    let profile = &fixture.profile;
    let remote = &fixture.remote;
    let runtime = &fixture.authhub;
    let record = &mut fixture.record;
    install_definition(
        home,
        profile,
        &harw_home::active_profile_name(home),
        &remote.join(STORE),
        record,
    )?;
    let host = runtime.block_on(FixtureHost::open(home, profile, remote, None))?;
    let epoch = HostRecords::new(&remote.join("host")).durable_epoch()?;
    let selected = instance(record, epoch);
    let device = DeviceId::try_from_str(ORIGIN)?;
    let target = runtime.block_on(Target::open(
        home,
        &device,
        Some(record.instance.instance_id.as_str()),
    ))?;
    target.apply_fixture_grant(
        Timestamp::now().checked_add(SignedDuration::from_secs(3600))?,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
        ],
    )?;
    let member = target.member().clone();
    let roster: Value =
        serde_json::from_slice(&fs::read(remote.join("user-device-membership-v1.json"))?)?;
    let scope = RouteScope {
        deployment: "supervised-client".into(),
        service: CLIENT_ONION_SERVICE.into(),
        plane: RolloverPlane::Client,
        node: host.node.identity.node_id.to_string(),
        transport_fingerprint: node_key_fingerprint(&host.node.identity.public_key)
            .ok_or("missing gateway pin")?,
        tenant: member.tenant.to_string(),
        recipient_node: member.node.to_string(),
        recipient_fingerprint: member.key_fingerprint,
        enrollment_revision: member.issued_revision,
        policy_revision: roster["revision"]
            .as_u64()
            .ok_or("missing roster revision")?,
        authority_id: "supervised-client-locator".into(),
        authority_version: 1,
    };
    let registry = Registry::open(remote.to_path_buf())?;
    let checkpoint = root.join("recipient-floor");
    DirBuilder::new().mode(0o700).create(&checkpoint)?;
    let floor = FixtureCheckpoint::open(&checkpoint, &scope, true, move || {
        registry
            .owner_provisioning_membership(&member.device)
            .is_ok_and(|current| current == member)
    })?;
    let recipient = host.phone.identity.clone();
    let (mut routes, locator, authority) =
        SupervisedRoutes::provision(&root, scope.clone(), &recipient)?;
    let (enrolled, connector) = {
        let _entered = runtime.enter();
        dialer(&root, &host.node, host.phone, &locator)?
    };
    let enrollment = RolloverEnrollment::from_trusted_profile(
        scope,
        &enrolled,
        &recipient,
        authority,
        LocatorGeneration::FIRST,
    )?;
    let client = Arc::new(connector.mount_rollover(
        &root.join("recipient"),
        enrollment,
        Arc::new(floor),
        PinMount::ProvisionIfAbsent,
    )?);
    let cancel = ConnectCancellation::new();
    let verifier = host.verifier.as_ref();
    let identity = &host.node.identity;
    runtime.block_on(async {
        let outcome: TestResult = async {
            routes
                .start(identity, verifier, remote, host.ingress.intake())
                .await?;
            let deadline = Deadline::now() + Duration::from_secs(1_200);
            timeout_at(deadline, async {
                let first = client
                    .connect_assistant_presentation(deadline, &cancel)
                    .await?;
                let before = first.presentation(&selected, &cancel).await?;
                assert!(before.instance == selected && before.definition == record.definition);
                routes.offer(deadline).await?;
                let predecessor = RemotePort::new(
                    connector
                        .connect(
                            &enrolled,
                            RoutePolicy::OnionOnly,
                            ConnectOptions::new("supervised Client predecessor"),
                            &cancel,
                        )
                        .await?,
                );
                predecessor.create(CreateParams::default()).await?;
                let stage = client.synchronize_before(deadline, &cancel).await?;
                assert_eq!(stage.active_generation, LocatorGeneration::FIRST);
                assert_eq!(stage.phase, RolloverPhase::Staged);
                routes.commit(deadline).await?;
                let denied = predecessor.create(CreateParams::default()).await;
                assert_eq!(
                    denied.err(),
                    Some(peer_close_error(Some(
                        CloseReason::Draining.to_close_frame()
                    ))),
                );
                drop(predecessor);
                drop(first);
                let current = client
                    .connect_assistant_presentation(deadline, &cancel)
                    .await?;
                let after = current.presentation(&selected, &cancel).await?;
                assert!(after.instance == before.instance);
                assert!(after.definition == before.definition);
                assert_eq!(after.config_revision, before.config_revision);
                let status = client.status().await?;
                assert_eq!(status.phase, RolloverPhase::Committed);
                assert_eq!(status.active_generation.get(), 2);
                assert!(status.commit_confirmed);
                drop(current);
                routes.retired(deadline).await?;
                let final_visit = client
                    .connect_assistant_presentation(deadline, &cancel)
                    .await?;
                assert!(final_visit.presentation(&selected, &cancel).await?.instance == selected);
                Ok::<_, Box<dyn std::error::Error>>(())
            })
            .await?
        }
        .await;
        cancel.cancel();
        drop(client);
        timeout(Duration::from_secs(90), async {
            tokio::join!(routes.stop(), host.ingress.shutdown());
        })
        .await?;
        outcome?;
        routes.verify_reopen(identity, verifier)
    })
}

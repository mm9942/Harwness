use super::personal_uia_discovery::{member, phone_identity};
use super::*;
use harw_protocol::channel::{ClientChannel, PROJECT_MEMORY_VISITS_V1};
use harw_protocol::session_wire::{FileBeginParams, FileChunkParams, SESSION_WIRE_MINOR, features};
use std::sync::atomic::AtomicBool;

fn hello_for(caps: ClientCaps, names: &[&str]) -> HelloParams {
    HelloParams {
        requested_caps: Some(caps),
        features: names.iter().map(|name| (*name).to_owned()).collect(),
        client_label: "test".into(),
        wire_minor: SESSION_WIRE_MINOR,
    }
}

#[tokio::test]
async fn visit_needs_current_enrolled_peer_and_rejects_broader_hello() -> TestResult {
    let f = fixture()?;
    let owner = member("device", "owner", "tenant", 11)?;
    let query = ClientChannel::SessionQuery;
    for identity in [
        local(1, PermissionTier::Owner),
        ClientIdentity {
            authenticated_key_fingerprint: None,
            ..phone_identity(&owner, 1)
        },
        ClientIdentity {
            authenticated_key_fingerprint: Some([0; 32]),
            ..phone_identity(&owner, 1)
        },
        ClientIdentity {
            agent: crate::identity::test_identity::uia(1, &[]).agent,
            ..phone_identity(&owner, 1)
        },
    ] {
        assert!(
            f.host
                .connect_client_domain(identity, query, Arc::new(|write| write()))
                .is_err()
        );
    }
    let live = Arc::new(AtomicBool::new(true));
    let pin = Arc::clone(&live);
    let mut visit = f.host.connect_client_domain(
        phone_identity(&owner, 1),
        query,
        Arc::new(|write| write()),
    )?;
    visit.bind_transport_admission(Arc::new(move || pin.load(Ordering::Acquire)));
    visit.bind_client_domain_carrier(Arc::new(|write| write()));
    for minor in [0, SESSION_WIRE_MINOR - 1, SESSION_WIRE_MINOR + 1] {
        let mut unsupported = hello_for(ClientCaps::OBSERVE, &[]);
        unsupported.wire_minor = minor;
        assert!(visit.hello(unsupported).await.is_err());
    }
    assert!(
        visit
            .hello(hello_for(ClientCaps::OPERATE, &[]))
            .await
            .is_err()
    );
    assert!(
        visit
            .hello(hello_for(
                ClientCaps::OBSERVE,
                &[features::SESSION_FILES_V1]
            ))
            .await
            .is_err()
    );
    let ack = visit.hello(hello_for(ClientCaps::OBSERVE, &[])).await?;
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert!(visit.list().await?.is_empty());
    assert!(visit.create(CreateParams::default()).await.is_err());
    live.store(false, Ordering::Release);
    assert!(!visit.client_domain_current());
    assert!(visit.list().await.is_err());
    Ok(())
}

/// This host shares no profile, so it has no projects with their own memory.
#[tokio::test]
async fn unavailable_project_memory_is_left_out_and_never_opens_a_visit() -> TestResult {
    let f = fixture()?;
    let owner = member("device", "owner", "tenant", 11)?;
    let open = |channel| {
        let mut visit = f.host.connect_client_domain(
            phone_identity(&owner, 1),
            channel,
            Arc::new(|write| write()),
        )?;
        visit.bind_transport_admission(Arc::new(|| true));
        visit.bind_client_domain_carrier(Arc::new(|write| write()));
        Ok::<_, HostError>(visit)
    };

    let query = ClientChannel::SessionQuery;
    let visit = open(query)?;
    let ack = visit
        .hello(hello_for(
            query.domain_caps(),
            &[features::PROJECTS, PROJECT_MEMORY_VISITS_V1],
        ))
        .await?;
    assert_eq!(ack.features, [features::PROJECTS]);
    assert!(visit.list().await?.is_empty());

    for (channel, names) in [
        (ClientChannel::Attachments, &[PROJECT_MEMORY_VISITS_V1][..]),
        (
            ClientChannel::JobEvents,
            &[features::OVERVIEW, PROJECT_MEMORY_VISITS_V1][..],
        ),
    ] {
        let refused = open(channel)?
            .hello(hello_for(channel.domain_caps(), names))
            .await;
        assert!(matches!(refused, Err(PortError::Denied(_))));
    }
    Ok(())
}

#[tokio::test]
async fn uploads_revalidate_actor_generation_and_both_gates_before_publication() -> TestResult {
    let f = fixture()?;
    let owner = member("device", "owner", "tenant", 11)?;
    let peer = member("peer", "owner", "tenant", 12)?;
    let control = connect(&f.host, phone_identity(&owner, 1)).await?;
    let session = control.create(CreateParams::default()).await?.session_id;
    let policy = Arc::new(AtomicBool::new(true));
    let socket = Arc::new(AtomicBool::new(true));
    let policy_guard = Arc::clone(&policy);
    let socket_guard = Arc::clone(&socket);
    let channel = ClientChannel::Attachments;
    let mut files = f.host.connect_client_domain(
        phone_identity(&owner, 1),
        channel,
        Arc::new(move |write| {
            if !policy_guard.load(Ordering::Acquire) {
                return Err(PortError::Revoked);
            }
            write()
        }),
    )?;
    files.bind_transport_admission(Arc::new(|| true));
    files.bind_client_domain_carrier(Arc::new(move |write| {
        if !socket_guard.load(Ordering::Acquire) {
            return Err(PortError::Revoked);
        }
        write()
    }));
    files
        .hello(hello_for(
            channel.domain_caps(),
            &[features::SESSION_FILES_V1],
        ))
        .await?;
    let binding = files.upload_binding(&session, 7)?;
    assert_eq!(binding, control.upload_binding(&session, 7)?);
    assert_ne!(binding, files.upload_binding(&session, 8)?);
    let other = connect(&f.host, phone_identity(&peer, 1)).await?;
    assert_ne!(binding, other.upload_binding(&session, 7)?);
    let params = FileBeginParams {
        session_id: session.clone(),
        name: "test.txt".into(),
        mime: "text/plain".into(),
        size_bytes: 1,
        sha256: "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb".into(),
    };
    let state = files.file_begin(params.clone()).await?;
    let chunk = FileChunkParams {
        session_id: session,
        file_id: state.file_id,
        offset: 0,
        data_b64: "YQ==".into(),
    };
    for flag in [&policy, &socket] {
        flag.store(false, Ordering::Release);
        assert!(files.file_chunk(chunk.clone()).await.is_err());
        flag.store(true, Ordering::Release);
        assert_eq!(files.file_begin(params.clone()).await?.offset, 0);
    }
    assert_eq!(files.file_chunk(chunk).await?.offset, 1);
    Ok(())
}

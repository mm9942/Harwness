//! Exercise ordinary profile access on the same gateway as private UIA turns.

use harw_protocol::{
    ClientCaps,
    session_wire::{AttachParams, PageParams, ProjectsParams, RowOrigin, features},
};
use harw_session_remote::{RemoteConnection, RoutePolicy};

use super::*;

const SESSION: &str = "shared-profile-fixture";
const MARKER: &str = "ordinary profile message";

pub(super) async fn seed(config: &mut RemoteServeConfig, tenant: &TenantId) -> TestResult {
    config.share = SharePlan {
        mode: ShareMode::Continue,
        tenant: Some(tenant.clone()),
        ..SharePlan::off()
    };
    private_dir(&config.cwd.join("sessions"))?;
    let sessions = crate::runtime_entry::profile_sessions_root(&config.home)?;
    let project = project_dir(&config.cwd, "shared-project")?;
    let id = SessionId::try_from_str(SESSION)?;
    seed_tui_session(&sessions, &id, &project, MARKER).await?;
    Ok(())
}

fn observe() -> ConnectOptions {
    let mut options = ConnectOptions::new("profile observer");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = vec![features::PROJECTS.to_owned()];
    options
}

pub(super) async fn check_loopback(
    ingress: &RemoteIngress,
    gateway: &TestNode,
    device: &TestNode,
    private: &SessionId,
    epoch: NonZeroU64,
) -> TestResult {
    let verifier = TranscriptWrappedVerifier::new(pinned(&gateway.identity)?);
    let connection = connect_node(
        NodeEndpoint {
            addr: ingress.addr().ok_or("fixture loopback listener missing")?,
            expected_node: gateway.id.clone(),
        },
        &device.local,
        &verifier,
        observe(),
    )
    .await?;
    check_profile(connection, private, epoch).await
}

pub(super) async fn check_onion(
    connector: OnionConnector,
    profile: &ConnectionProfile,
    private: &SessionId,
    epoch: NonZeroU64,
    cancel: &ConnectCancellation,
) -> TestResult {
    let connection = connector
        .connect(profile, RoutePolicy::OnionOnly, observe(), cancel)
        .await?;
    check_profile(connection, private, epoch).await
}

async fn check_profile(
    connection: RemoteConnection,
    private: &SessionId,
    epoch: NonZeroU64,
) -> TestResult {
    let hello = connection.hello_ack();
    assert_eq!(hello.host_epoch, epoch.get());
    assert_eq!(hello.granted, ClientCaps::OBSERVE);
    assert!(hello.features.iter().any(|name| name == features::PROJECTS));
    let port = RemotePort::new(connection);
    let projects = port.projects(ProjectsParams::default()).await?;
    assert_eq!(projects.share.mode, ShareMode::Continue);
    let page = port
        .page(PageParams {
            include_archived: true,
            ..PageParams::default()
        })
        .await?;
    let [ordinary] = page.sessions.as_slice() else {
        return Err("expected exactly the seeded profile chat".into());
    };
    assert!(page.next_cursor.is_none());
    assert_eq!(ordinary.session_id.as_str(), SESSION);
    assert_eq!(ordinary.origin, RowOrigin::Profile);
    assert_eq!(ordinary.first_message.as_deref(), Some(MARKER));
    assert!(!ordinary.continuable);
    let hosted = port.list().await?;
    assert!(hosted.iter().all(|row| &row.session_id != private));
    let attach = |id: &SessionId| AttachParams {
        session_id: id.clone(),
        from: None,
        profile: Default::default(),
        tail_items: 10,
    };
    let (ack, _frames) = port.attach(attach(&ordinary.session_id)).await?;
    assert!(ack.head.durable > 0);
    assert!(matches!(
        port.attach(attach(private)).await,
        Err(PortError::NotFound)
    ));
    Ok(())
}

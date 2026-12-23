//! Exercise the operator command across separate selections and a lost result.
//! Only the read-only NetSec response is synthetic. All stores are private.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use harw_cloud_gateway::owner_directory::OwnerDirectory;
use harw_protocol::HostedState;
use harw_session_host::record::{
    CreatorExecutionBinding, CreatorExecutionRequest, HostedSessionRecord, RecordStore,
};
use harw_types::{
    ApprovalActor, AuthStrength, DeviceId, IngressSurface, NodeId, PermissionTier, PrincipalKind,
    SessionId, TenantId, TrustZone,
};
use serde_json::json;
use tokio::net::UnixListener;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SESSIONS: [&str; 4] = ["one", "two", "three", "four"];

fn private(path: &Path, data: impl AsRef<[u8]>) -> TestResult {
    harw_fsutil::write_atomic(
        path,
        data.as_ref(),
        harw_fsutil::AtomicWriteOptions::private(),
    )?;
    Ok(())
}

fn enroll(home: &Path) -> TestResult<[u8; 32]> {
    private(
        &home.join("config.toml"),
        "[session_listener]\nenabled = true\nnode_id = \"owner-node\"\n",
    )?;
    let remote = crate::session_serve_remote::remote_state_dir_for_profile(home, "default")?;
    crate::session_serve::private_dir(&remote)?;
    let key = [7; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
    let fingerprint = *blake3::hash(&key).as_bytes();
    private(
        &remote.join("node-peers.conf"),
        format!("phone-node|{}\n", data_encoding::HEXLOWER.encode(&key)),
    )?;
    private(
        &remote.join("node-devices.conf"),
        "phone-node|phone|tenant|operator|active|phone\n",
    )?;
    private(&remote.join("user-device-membership-v1.lock"), b"")?;
    private(
        &remote.join("user-device-membership-v1.json"),
        serde_json::to_vec(&json!({
            "version": 1, "revision": 1,
            "bindings": [{
                "user": "u_10000000000000000000000000000000",
                "device": {"node": "phone-node", "device": "phone", "tenant": "tenant",
                           "fingerprint": fingerprint},
                "issued_revision": 1, "revoked_revision": null
            }]
        }))?,
    )?;
    let store = RecordStore::new(&remote.join("host"));
    let host_epoch = store.next_epoch()?;
    let created = jiff::Timestamp::from_second(1)?;
    for session in SESSIONS {
        store.save(&HostedSessionRecord {
            session_id: SessionId::try_from_str(session)?,
            tenant: Some(TenantId::try_from_str("tenant")?),
            owner_principal: "device:phone".into(),
            fresh_human_origin: true,
            creator_execution: Some(CreatorExecutionRequest {
                binding: Some(CreatorExecutionBinding {
                    kind: PrincipalKind::Human,
                    surface: IngressSurface::Gateway,
                    device: Some(DeviceId::try_from_str("phone")?),
                    authenticated_node: Some(NodeId::try_from_str("phone-node")?),
                    authenticated_key_fingerprint: Some(fingerprint),
                    zone: TrustZone::Remote,
                    strength: AuthStrength::MutualTls,
                }),
                maximum_tier: PermissionTier::Operator,
                approval_actor: ApprovalActor::Operator {
                    id: "device:phone".into(),
                },
            }),
            manual_cloud_work_receipt: None,
            exact_rewrites: Vec::new(),
            workspace: None,
            title: None,
            created_at: created,
            updated_at: created,
            state: HostedState::Idle,
            host_epoch,
            generation: 9,
            owner_agent: None,
            tool_agents: Vec::new(),
            agent: None,
        })?;
    }
    Ok(fingerprint)
}

async fn prepare(
    home: &Path,
    socket: &UnixListener,
    session: &str,
    active: u64,
    lose_output: bool,
) -> TestResult<Result<Vec<u8>, String>> {
    let path = home.join("selection.toml");
    private(
        &path,
        format!(
            r#"version = 1
profile = "default"
device = "phone"
session = "{session}"
owner_node = "owner-node"
owner_instance = "owner-a"
owner_directory = {:?}
netsec_socket = {:?}
netsec_peer_uid = {}
"#,
            home.join("owners"),
            home.join("epoch.sock"),
            rustix::process::geteuid().as_raw(),
        ),
    )?;
    let home = home.to_owned();
    let mut command = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        let mut full: &mut [u8] = &mut [];
        let writer: &mut dyn std::io::Write = if lose_output { &mut full } else { &mut bytes };
        super::prepare_session_to(Some(home), &path, writer).map(|()| bytes)
    });
    let stream = tokio::select! {
        completed = &mut command => {
            let result = completed?;
            assert!(result.is_err(), "every replay must check the live activation");
            return Ok(result);
        }
        accepted = socket.accept() => accepted?.0,
    };
    let reply = hyper::service::service_fn(
        move |request: http::Request<hyper::body::Incoming>| async move {
            assert_eq!(request.method(), &http::Method::GET);
            assert_eq!(request.uri().path(), "/v1/owner-epochs/owner-node");
            let body = json!({"state": "active", "node": "owner-node", "epoch": active});
            let bytes = bytes::Bytes::from(body.to_string());
            http::Response::builder()
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(http_body_util::Full::new(bytes))
        },
    );
    hyper::server::conn::http1::Builder::new()
        .keep_alive(false)
        .serve_connection(hyper_util::rt::TokioIo::new(stream), reply)
        .await?;
    Ok(command.await?)
}

#[tokio::test]
async fn v1_replays_a_partial_batch_without_reassigning_or_expanding_grants() -> TestResult {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let root_path = root.path().canonicalize()?;
    let home = root_path.as_path();
    let key = enroll(home)?;
    let socket = UnixListener::bind(home.join("epoch.sock"))?;
    let first = prepare(home, &socket, "one", 2, false).await??;
    assert!(matches!(
        prepare(home, &socket, "two", 2, true).await?,
        Err(message) if message.contains("output failed after preparation")
    ));

    let owners = home.join("owners");
    let directory = OwnerDirectory::open(&owners)?;
    assert!(directory.current("tenant", "two")?.is_some());
    assert!(directory.current("tenant", "three")?.is_none());
    let saved = fs::File::open(owners.join("owners.yaml"))?;
    assert!(prepare(home, &socket, "one", 3, false).await?.is_err());
    assert!(prepare(home, &socket, "three", 3, false).await?.is_err());
    assert_eq!(first, prepare(home, &socket, "one", 2, false).await??);

    for session in SESSIONS {
        let output = prepare(home, &socket, session, 2, false).await??;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output)?,
            json!({
                "owner_epoch": 2,
                "report_assignment": {"tenant": "tenant", "session": session, "generation": 1},
                "observe_grant": {
                    "tenant": "tenant", "session": session, "device": "phone",
                    "node": "phone-node", "key_fingerprint": key, "membership_revision": 1
                }
            })
        );
        if session == "two" {
            // OwnerDirectory persists every change by atomic replacement.
            let current = fs::metadata(owners.join("owners.yaml"))?;
            assert_eq!(saved.metadata()?.ino(), current.ino());
        }
    }
    for session in SESSIONS {
        let row = directory
            .current("tenant", session)?
            .ok_or("missing assignment")?;
        assert_eq!((row.owner_epoch, row.generation.get()), (2, 1));
        assert_eq!(row.node_id, "owner-node");
        assert_eq!(row.host_instance, "owner-a");
    }
    let remote = crate::session_serve_remote::remote_state_dir_for_profile(home, "default")?;
    private(
        &remote.join("node-devices.conf"),
        "phone-node|phone|tenant|operator|revoked|phone\n",
    )?;
    assert!(prepare(home, &socket, "one", 2, false).await?.is_err());
    assert_eq!(
        RecordStore::new(&remote.join("host"))
            .durable_epoch()?
            .get(),
        1
    );
    Ok(())
}

//! Cold setup through the public CLI with a synthetic profile, enrolled peers,
//! a public-key-only coordinator fixture and a local durable host epoch.
#![cfg(all(target_os = "linux", feature = "onion"))]
#![forbid(unsafe_code)]

use std::{
    fmt::Write as _, fs, os::unix::fs::DirBuilderExt as _, path::Path, process::Output,
    time::Duration,
};

use data_encoding::HEXLOWER;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
use harw_session_host::record::RecordStore;
use harw_types::{DeviceId, NodeId, PermissionTier, TenantId};
use http_body_util::Full;
use hyper::{
    Method, Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::{net::UnixListener, process::Command, task::JoinHandle, time::timeout};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DESK: &str = "setup-desk";
const PHONE: &str = "setup-phone";
const STUDIO: &str = "harwness.agent.setup-studio@1";
const REVIEW: &str = "harwness.agent.setup-reviewer@1";

async fn cli(home: &Path, args: &[&str]) -> TestResult<Output> {
    Ok(timeout(
        Duration::from_secs(30),
        Command::new(env!("CARGO_BIN_EXE_harw"))
            .env_clear()
            .env("HOME", home)
            .current_dir(home)
            .arg("--home")
            .arg(home)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await??)
}

async fn uia(home: &Path, args: &[&str]) -> TestResult<Value> {
    let output = cli(home, &[&["--json", "uia"][..], args].concat()).await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

async fn refused(home: &Path, args: &[&str], reason: &str) -> TestResult {
    let output = cli(home, &[&["--json", "uia"][..], args].concat()).await?;
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{error}");
    assert!(output.stdout.is_empty());
    assert!(error.contains(reason), "{error}");
    Ok(())
}

async fn confirmed(home: &Path, args: &[&str]) -> TestResult<Value> {
    let preview = uia(home, args).await?;
    assert_eq!(preview["state"], "preview");
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing confirmation")?;
    let applied = uia(home, &[args, &["--confirm", token]].concat()).await?;
    assert_eq!(applied["instance_id"], preview["instance_id"]);
    assert!(applied.get("confirmation").is_none());
    Ok(applied)
}

// This isolated AuthHub substitute can return one public key only.
fn coordinator(home: &Path) -> TestResult<JoinHandle<()>> {
    let socket = home.join("fixture.sock");
    let listener = UnixListener::bind(&socket)?;
    fs::write(
        home.join("config.toml"),
        format!(
            "[session_listener]\nenabled = true\nonion = true\nonion_only = true\n\
             node_id = 'setup-gateway'\n[infrastructure]\nauth_socket = {socket:?}\n"
        ),
    )?;
    let public = Bytes::from(vec![7; ML_DSA_65_PUBLIC_KEY_LEN]);
    let path = "/v1/keys/harw.node-identity/setup-gateway/public";
    Ok(tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let public = public.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let allowed = request.method() == Method::GET && request.uri().path() == path;
                    let body = if allowed {
                        public.clone()
                    } else {
                        Bytes::new()
                    };
                    async move {
                        Response::builder()
                            .status(if allowed { 200 } else { 404 })
                            .header("content-type", "application/octet-stream")
                            .body(Full::new(body))
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    }))
}

fn peer_key(device: &str) -> [u8; ML_DSA_65_PUBLIC_KEY_LEN] {
    [if device == DESK { 1 } else { 2 }; ML_DSA_65_PUBLIC_KEY_LEN]
}

fn enroll(remote: &Path) -> TestResult {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(remote)?;
    let registry = DeviceRegistry::new(remote);
    let mut peers = String::new();
    for device in [DESK, PHONE] {
        registry.enroll(&DeviceRecord {
            node_id: NodeId::try_from_str(device)?,
            device: DeviceId::try_from_str(device)?,
            tenant: TenantId::try_from_str("fixture")?,
            tier: PermissionTier::Owner,
            revoked: false,
            label: device.to_owned(),
            approve_optin: false,
        })?;
        writeln!(peers, "{device} | {}", HEXLOWER.encode(&peer_key(device)))?;
    }
    fs::write(remote.join("node-peers.conf"), peers)?;
    Ok(())
}

async fn membership(home: &Path, action: &str, device: &str, user: Option<&str>) -> TestResult {
    let key = peer_key(device);
    let pin = HEXLOWER.encode(&node_key_fingerprint(&key).ok_or("fixture fingerprint")?);
    let mut args = vec![
        "admin",
        "membership",
        action,
        "--device",
        device,
        "--node",
        device,
        "--tenant",
        "fixture",
        "--key-fingerprint",
        &pin,
    ];
    if let Some(user) = user {
        args.extend(["--user", user]);
    }
    let output = cli(home, &args).await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn install(profile: &Path) -> TestResult {
    for (name, id) in [("setup-studio", STUDIO), ("setup-reviewer", REVIEW)] {
        let agent = profile.join("agents").join(name);
        fs::create_dir_all(&agent)?;
        fs::write(
            agent.join("definition.toml"),
            format!(
                "schema = 'harwness.agent/v1'\nid = '{id}'\n\
                 version = '1.0.0'\nrole = 'user-interface'\nspecialization = 'fixture'\n\
                 name = '{name}'\ndescription = 'Synthetic UIA'\n"
            ),
        )?;
    }
    fs::create_dir_all(profile.join("providers"))?;
    fs::create_dir_all(profile.join("models"))?;
    for (name, settings) in [
        (
            "offline",
            "api = 'openai-chat'\nbase_url = 'http://127.0.0.1:9/v1'\nauth_header = 'none'",
        ),
        (
            "incomplete",
            "api = 'anthropic-messages'\nbase_url = 'https://fixture.invalid/v1'",
        ),
    ] {
        fs::write(
            profile.join("providers").join(format!("{name}.toml")),
            format!("name = '{name}'\n{settings}\n"),
        )?;
        fs::write(
            profile.join("models").join(format!("{name}-model.toml")),
            format!("id = '{name}-model'\nprovider = '{name}'\ncontext_window = 32768\n"),
        )?;
    }
    select_model(profile, "incomplete")
}

fn select_model(profile: &Path, provider: &str) -> TestResult {
    fs::write(
        profile.join("config.toml"),
        format!(
            "active_uia_definition = '{STUDIO}'\n\
             default_provider = 'offline'\ndefault_model = 'offline-model'\n\
             uia_provider = '{provider}'\nuia_model = '{provider}-model'\n"
        ),
    )?;
    Ok(())
}

async fn provision(home: &Path, definition: &str) -> TestResult<Value> {
    let report = confirmed(
        home,
        &[
            "provision-personal",
            "--device",
            DESK,
            "--definition",
            definition,
        ],
    )
    .await?;
    assert_eq!(report["state"], "provisioned");
    assert_eq!(report["membership_device"], DESK);
    assert_eq!(report["membership_revision"], 1);
    assert_eq!(report["device_grant_created"], false);
    Ok(report)
}

async fn details(home: &Path, device: &str, instance: &str) -> TestResult<Value> {
    let row = uia(home, &["list", "--device", device, "--instance", instance]).await?;
    assert_eq!(row["scope"], "local_personal_uia_instance");
    assert_eq!(row["device"], device);
    assert_eq!(row["instance_id"], instance);
    assert_eq!(row["runtime_verified"], false);
    Ok(row)
}

#[tokio::test]
async fn cold_personal_uia_setup_keeps_owner_model_and_handset_grants_separate() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let profile = harw_home::profile_dir(home, "default")?;
    let remote = profile.join("session-host/remote");
    enroll(&remote)?;
    install(&profile)?;
    let socket = coordinator(home)?;

    membership(home, "issue", DESK, None).await?;
    let empty = uia(home, &["list", "--device", DESK]).await?;
    assert_eq!(empty["scope"], "local_personal_uia_setup");
    assert_eq!(empty["instances"], json!([]));
    let first = provision(home, STUDIO).await?;
    let second = provision(home, REVIEW).await?;
    let studio = first["instance_id"].as_str().ok_or("studio")?;
    let reviewer = second["instance_id"].as_str().ok_or("reviewer")?;
    let owner = first["owner_user_id"].as_str().ok_or("owner")?;
    assert_eq!(second["owner_user_id"], owner);
    assert_ne!(studio, reviewer);
    assert_ne!(
        first["canonical_session_id"],
        second["canonical_session_id"]
    );

    let inventory = ["list", "--device", PHONE];
    refused(home, &inventory, "Genau ein aktives Gerät").await?;
    membership(home, "issue", PHONE, Some(owner)).await?;
    let list = uia(home, &inventory).await?;
    let rows = list["instances"].as_array().ok_or("inventory")?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["device_grant"] == "missing"));
    let sibling = details(home, PHONE, reviewer).await?;
    assert_eq!(sibling["definition_id"], REVIEW);
    assert_eq!(sibling["model_binding"], "unconfigured");
    assert_eq!(sibling.get("grant"), Some(&Value::Null));

    // The broken UIA pin must fail cleanly even with a usable profile default.
    let follow = [
        "configure-personal-model",
        "--device",
        DESK,
        "--instance",
        studio,
        "--follow-profile",
    ];
    refused(home, &follow, "Anmeldereferenz").await?;
    let before = details(home, PHONE, studio).await?;
    assert_eq!(before["model_binding"], "unconfigured");
    assert_eq!(before["config_revision"], 1);
    select_model(&profile, "offline")?;
    let bound = confirmed(home, &follow).await?;
    assert_eq!(bound["state"], "applied");
    assert_eq!(bound["profile_snapshot"], "uia_pin");
    assert_eq!(bound["runtime_verified"], false);
    let policy = &bound["selected_profile_policy"];
    assert_eq!(policy["owner_device"], DESK);
    assert_eq!(policy["membership_revision"], 1);
    let destinations = policy["destinations"].as_object().ok_or("destinations")?;
    assert_eq!(destinations.len(), 1);
    assert!(destinations.contains_key("offline"));
    let ungranted = details(home, PHONE, studio).await?;
    assert_eq!(ungranted["definition_id"], STUDIO);
    assert_eq!(ungranted["model_binding"], "follow_profile");
    assert_eq!(ungranted["config_revision"], 2);
    assert_eq!(ungranted.get("grant"), Some(&Value::Null));

    let until = Timestamp::now().checked_add(SignedDuration::from_secs(3600))?;
    let expiry = until.to_string();
    let grant = ["grant-personal", "--device", PHONE, "--expires-at", &expiry];
    refused(home, &grant, "--instance").await?;
    let discover = [&grant[..], &["--instance", studio]].concat();
    let selection = confirmed(home, &discover).await?;
    assert_eq!(selection["membership_revision"], 2);
    assert_eq!(selection["grant_revision"], 1);
    assert_eq!(selection["capabilities"], json!(["discover"]));
    let limited = details(home, PHONE, studio).await?;
    assert_eq!(limited["device_grant"], "selection");
    assert_eq!(
        limited["grant"],
        json!({"revision": 1, "expires_at": until, "permissions": ["discover"]})
    );

    // A cold gateway has not yet established the epoch needed for a write grant.
    let read = [&discover[..], &["--read-conversation"]].concat();
    let send = [&read[..], &["--send-messages"]].concat();
    let preview = uia(home, &send).await?;
    let token = preview["confirmation"].as_str().ok_or("message grant")?;
    let apply = [&send[..], &["--confirm", token]].concat();
    refused(home, &apply, "storage:").await?;
    assert_eq!(details(home, PHONE, studio).await?, limited);
    assert_eq!(RecordStore::new(&remote.join("host")).next_epoch()?, 1);

    let history = confirmed(home, &read).await?;
    assert_eq!(history["grant_revision"], 2);
    let read_only = details(home, PHONE, studio).await?;
    assert_eq!(read_only["device_grant"], "history");
    assert_eq!(
        read_only["grant"]["permissions"],
        json!(["discover", "read_conversation"])
    );
    // The earlier send confirmation cannot supersede a newer read-only grant.
    refused(home, &apply, "Bestätigung ungültig").await?;
    assert_eq!(details(home, PHONE, studio).await?, read_only);
    let granted = confirmed(home, &send).await?;
    let permissions = json!(["discover", "read_conversation", "send_message"]);
    assert_eq!(granted["grant_revision"], 3);
    assert_eq!(granted["capabilities"], permissions);
    let messages = details(home, PHONE, studio).await?;
    assert_eq!(messages["device_grant"], "messages");
    assert_eq!(
        messages["grant"],
        json!({"revision": 3, "expires_at": until, "permissions": permissions})
    );
    let updated = uia(home, &inventory).await?;
    let rows = updated["instances"].as_array().ok_or("updated inventory")?;
    assert_eq!(rows.len(), 2);
    for (instance, status) in [(studio, "messages"), (reviewer, "missing")] {
        let row = rows.iter().find(|row| row["instance_id"] == instance);
        assert_eq!(row.ok_or("listed instance")?["device_grant"], status);
    }
    assert_eq!(details(home, PHONE, reviewer).await?, sibling);
    let desk = details(home, DESK, studio).await?;
    assert_eq!(desk["device_grant"], "missing");
    assert_eq!(desk.get("grant"), Some(&Value::Null));

    let revoke = ["revoke-personal", "--device", PHONE, "--instance", studio];
    let revoked = confirmed(home, &revoke).await?;
    assert_eq!(revoked["grant_revision"], 4);
    let after = details(home, PHONE, studio).await?;
    assert_eq!(after["device_grant"], "revoked");
    assert_eq!(after["model_binding"], "follow_profile");
    assert_eq!(
        after["grant"],
        json!({"revision": 4, "expires_at": until, "permissions": []})
    );
    membership(home, "revoke", PHONE, Some(owner)).await?;
    refused(home, &inventory, "Genau ein aktives Gerät").await?;
    assert_eq!(details(home, DESK, studio).await?, desk);
    socket.abort();
    Ok(())
}

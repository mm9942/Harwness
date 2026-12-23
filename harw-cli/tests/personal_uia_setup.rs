//! Personal UIA setup through the public CLI with a synthetic profile, enrolled peers,
//! a public-key-only coordinator fixture and a local durable host epoch.
#![cfg(all(target_os = "linux", feature = "onion"))]
#![forbid(unsafe_code)]

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs,
    io::Write as _,
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use data_encoding::HEXLOWER;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceRef};
use harw_session_host::{record::RecordStore, uia_grants::UNTIL_REVOKED};
use harw_session_store::{RecordKind, TranscriptRecord, TranscriptStore};
use harw_types::{ContentDigest, DeviceId, NodeId, PermissionTier, SessionId, TenantId, ThreadRef};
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
const PLANNER: &str = "harwness.agent.setup-planner@1";

async fn cli(home: &Path, args: &[&str]) -> TestResult<Output> {
    cli_with(home, args, Stdio::inherit()).await
}

async fn cli_with(home: &Path, args: &[&str], input: Stdio) -> TestResult<Output> {
    Ok(timeout(
        Duration::from_secs(30),
        Command::new(env!("CARGO_BIN_EXE_harw"))
            .env_clear()
            .env("HOME", home)
            .current_dir(home)
            .arg("--home")
            .arg(home)
            .args(args)
            .stdin(input)
            .kill_on_drop(true)
            .output(),
    )
    .await??)
}

async fn uia(home: &Path, args: &[&str]) -> TestResult<Value> {
    report(cli(home, &[&["--json", "uia"][..], args].concat()).await?)
}

/// Every call reads the text from the start again.
async fn uia_with(home: &Path, args: &[&str], text: &Path) -> TestResult<Value> {
    let input = fs::File::open(text)?;
    let args = [&["--json", "uia"][..], args].concat();
    report(cli_with(home, &args, input.into()).await?)
}

fn report(output: Output) -> TestResult<Value> {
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
fn coordinator(home: &Path, listener_settings: &str) -> TestResult<JoinHandle<()>> {
    let socket = home.join("fixture.sock");
    let listener = UnixListener::bind(&socket)?;
    fs::write(
        home.join("config.toml"),
        format!(
            "[session_listener]\nenabled = true\nonion = true\nonion_only = true\n\
             node_id = 'setup-gateway'\n{listener_settings}\n[infrastructure]\nauth_socket = {socket:?}\n"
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

fn enroll(remote: &Path, devices: &[(&str, bool)]) -> TestResult {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(remote)?;
    let registry = DeviceRegistry::new(remote);
    let mut peers = String::new();
    for &(device, approve_optin) in devices {
        registry.enroll(&DeviceRecord {
            node_id: NodeId::try_from_str(device)?,
            device: DeviceId::try_from_str(device)?,
            tenant: TenantId::try_from_str("fixture")?,
            tier: PermissionTier::Owner,
            revoked: false,
            label: device.to_owned(),
            approve_optin,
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
    for (name, id) in [
        ("setup-studio", STUDIO),
        ("setup-reviewer", REVIEW),
        ("setup-planner", PLANNER),
    ] {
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

async fn provision(home: &Path, device: &str, definition: &str) -> TestResult<Value> {
    let report = confirmed(
        home,
        &[
            "provision-personal",
            "--device",
            device,
            "--definition",
            definition,
        ],
    )
    .await?;
    assert_eq!(report["state"], "provisioned");
    assert_eq!(report["membership_device"], device);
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
    enroll(&remote, &[(DESK, false), (PHONE, false)])?;
    install(&profile)?;
    let socket = coordinator(home, "")?;

    membership(home, "issue", DESK, None).await?;
    let empty = uia(home, &["list", "--device", DESK]).await?;
    assert_eq!(empty["scope"], "local_personal_uia_setup");
    assert_eq!(empty["instances"], json!([]));
    let first = provision(home, DESK, STUDIO).await?;
    let second = provision(home, DESK, REVIEW).await?;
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

    let expiry = Timestamp::now()
        .checked_add(SignedDuration::from_secs(3600))?
        .to_string();
    let grant = ["grant-personal", "--device", PHONE, "--expires-at", &expiry];
    refused(home, &grant, "--instance").await?;
    // An Owner device needs no expiry on the exact instance.
    let discover = ["grant-personal", "--device", PHONE, "--instance", studio];
    let selection = confirmed(home, &discover).await?;
    assert_eq!(selection["membership_revision"], 2);
    assert_eq!(selection["grant_revision"], 1);
    assert_eq!(selection["capabilities"], json!(["discover"]));
    let limited = details(home, PHONE, studio).await?;
    assert_eq!(limited["device_grant"], "selection");
    assert_eq!(
        limited["grant"],
        json!({
            "revision": 1, "until_revoked": true, "expires_at": null, "permissions": ["discover"]
        })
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
        json!({
            "revision": 3, "until_revoked": true, "expires_at": null, "permissions": permissions
        })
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
        json!({
            "revision": 4, "until_revoked": true, "expires_at": null, "permissions": []
        })
    );
    membership(home, "revoke", PHONE, Some(owner)).await?;
    refused(home, &inventory, "Genau ein aktives Gerät").await?;
    assert_eq!(details(home, DESK, studio).await?, desk);
    socket.abort();
    Ok(())
}

#[tokio::test]
async fn one_owner_phone_sets_up_three_profile_followers_alongside_shared_sessions() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let profile = harw_home::profile_dir(home, "existing")?;
    let remote = profile.join("session-host/remote");
    enroll(&remote, &[(PHONE, true)])?;
    fs::write(harw_home::active_profile_path(home), "existing\n")?;
    install(&profile)?;
    // The existing UIA role differs from the ordinary chat default.
    fs::write(
        profile.join("models/role-model.toml"),
        "id = 'role-model'\nprovider = 'offline'\ncontext_window = 32768\n",
    )?;
    let settings = format!(
        "active_uia_definition = '{STUDIO}'\n\
         default_provider = 'offline'\ndefault_model = 'offline-model'\n\
         uia_provider = 'offline'\nuia_model = 'role-model'\n\
         [session]\nstore_dir = 'existing-chats'\n"
    );
    fs::write(profile.join("config.toml"), &settings)?;
    let socket = coordinator(
        home,
        "tier = 'maintainer'\nshare_profile_sessions = 'continue'\nshare_tenant = 'fixture'",
    )?;
    let listener = fs::read(home.join("config.toml"))?;
    let host = RecordStore::new(&remote.join("host"));
    let epoch = host.next_epoch()?;
    membership(home, "issue", PHONE, None).await?;

    // A profile chat taking the proposed session ID before confirmation must
    // stay a profile chat, even when the owner can continue shared sessions.
    let setup = [
        "provision-personal",
        "--device",
        PHONE,
        "--definition",
        STUDIO,
    ];
    let preview = uia(home, &setup).await?;
    let token = preview["confirmation"].as_str().ok_or("confirmation")?;
    let session = preview["canonical_session_id"].as_str().ok_or("session")?;
    let chat = SessionId::try_from_str(session)?;
    let shared = TranscriptStore::new(&profile.join("existing-chats"));
    shared.append(&TranscriptRecord::new(
        chat.clone(),
        ThreadRef::from_str(format!("cli-session:{session}")),
        0,
        Timestamp::now(),
        RecordKind::Item,
        json!({
            "type": "user_message", "id": "first",
            "content": [{"type": "text", "text": "fixture"}],
        }),
    ))?;
    let original = fs::read(shared.transcript_path(&chat)?)?;
    let apply = [&setup[..], &["--confirm", token]].concat();
    refused(home, &apply, "Gesprächs-ID ist bereits belegt").await?;
    let inventory = ["list", "--device", PHONE];
    assert_eq!(uia(home, &inventory).await?["instances"], json!([]));

    let mut instances = std::collections::BTreeMap::new();
    let mut sessions = std::collections::BTreeSet::new();
    for definition in [STUDIO, REVIEW, PLANNER] {
        let issued = provision(home, PHONE, definition).await?;
        assert_eq!(issued["profile"], "existing");
        let instance = issued["instance_id"].as_str().ok_or("instance")?.to_owned();
        let session = issued["canonical_session_id"].as_str().ok_or("session")?;
        assert_ne!(session, chat.as_str());
        assert!(sessions.insert(session.to_owned()));
        let bound = confirmed(
            home,
            &[
                "configure-personal-model",
                "--device",
                PHONE,
                "--instance",
                &instance,
                "--follow-profile",
            ],
        )
        .await?;
        assert_eq!(bound["state"], "applied");
        assert_eq!(bound["definition_id"], definition);
        assert_eq!(bound["profile_snapshot"], "uia_pin");
        assert_eq!(bound["selected_route"]["model"], "role-model");
        assert_eq!(bound["selected_profile_policy"]["owner_device"], PHONE);
        assert_eq!(bound["selected_profile_policy"]["membership_revision"], 1);
        assert!(instances.insert(definition, instance).is_none());
    }

    // The shared profile, Owner tier and model binding confer no UIA grant.
    let before = uia(home, &inventory).await?;
    let rows = before["instances"].as_array().ok_or("inventory")?;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row["device_grant"] == "missing"));
    let permissions = json!([
        "discover",
        "read_conversation",
        "send_message",
        "observe_activity"
    ]);
    for instance in instances.values() {
        let grant = confirmed(
            home,
            &[
                "grant-personal",
                "--device",
                PHONE,
                "--instance",
                instance,
                "--read-conversation",
                "--send-messages",
                "--observe-activity",
            ],
        )
        .await?;
        assert_eq!(grant["grant_revision"], 1);
        assert_eq!(grant["capabilities"], permissions);
        let row = details(home, PHONE, instance).await?;
        assert_eq!(row["model_binding"], "follow_profile");
        assert_eq!(row["grant"]["permissions"], permissions);
    }
    let all = uia(home, &inventory).await?;
    let rows = all["instances"].as_array().ok_or("inventory")?;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row["device_grant"] == "messages"));

    let reviewer = instances.get(REVIEW).ok_or("reviewer")?;
    let revoke = [
        "revoke-personal",
        "--device",
        PHONE,
        "--instance",
        reviewer.as_str(),
    ];
    confirmed(home, &revoke).await?;
    for instance in instances.values() {
        let row = details(home, PHONE, instance).await?;
        assert_eq!(row["model_binding"], "follow_profile");
        let status = if instance == reviewer {
            "revoked"
        } else {
            "messages"
        };
        assert_eq!(row["device_grant"], status);
    }
    assert_eq!(host.durable_epoch()?.get(), epoch);
    assert_eq!(fs::read(home.join("config.toml"))?, listener);
    assert_eq!(fs::read_to_string(profile.join("config.toml"))?, settings);
    assert_eq!(fs::read(shared.transcript_path(&chat)?)?, original);
    for id in sessions {
        let path = shared.transcript_path(&SessionId::try_from_str(&id)?)?;
        assert!(!path.try_exists()?);
    }
    socket.abort();
    Ok(())
}

async fn owner_phone(home: &Path) -> TestResult<(JoinHandle<()>, String)> {
    let profile = harw_home::profile_dir(home, "default")?;
    let remote = profile.join("session-host/remote");
    enroll(&remote, &[(PHONE, false)])?;
    install(&profile)?;
    select_model(&profile, "offline")?;
    let socket = coordinator(home, "")?;
    RecordStore::new(&remote.join("host")).next_epoch()?;
    membership(home, "issue", PHONE, None).await?;
    let provisioned = provision(home, PHONE, STUDIO).await?;
    let instance = provisioned["instance_id"].as_str().ok_or("instance")?;
    Ok((socket, instance.to_owned()))
}

fn messaging_grant(instance: &str) -> [&str; 7] {
    [
        "grant-personal",
        "--device",
        PHONE,
        "--instance",
        instance,
        "--read-conversation",
        "--send-messages",
    ]
}

#[path = "personal_uia_setup/lifecycle.rs"]
mod lifecycle;

fn private_file(path: &Path, bytes: &[u8]) -> TestResult {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

/// A stored DoD assignment until revoked, without any duty. Its file name comes
/// from the typed scope, because the order of the keys counts.
fn assign(remote: &Path, assistant: &AssistantInstanceRef, rule: &str) -> TestResult<PathBuf> {
    let id = ContentDigest::of(&serde_json::to_vec(&(
        "harw.dod.primary.v1",
        &assistant.key.scope,
        rule,
    ))?);
    let digest = ContentDigest::of(b"fixture");
    let state = json!({
        "version": 1,
        "revision": 1,
        "assignment": {
            "principal": {
                "assistant": assistant,
                "catalog": digest,
                "device": PHONE,
                "membership": digest,
                "rule": rule,
            },
            "source": {
                "host": "fixture-host",
                "identity": [1, 2],
                "dispatcher": "00000000-0000-4000-8000-000000000003",
            },
            "revision": 1,
            "expires_unix": UNTIL_REVOKED.as_second(),
            "grant": null,
            "decisions": [],
            "execution": null,
        },
    });
    let path = remote.join(format!("dod-assignment-{id}.json"));
    private_file(&path, &serde_json::to_vec(&state)?)?;
    Ok(path)
}

fn kinds(rows: &Value) -> TestResult<Vec<&str>> {
    rows.as_array()
        .ok_or("rows")?
        .iter()
        .map(|row| row["kind"].as_str().ok_or_else(|| "kind".into()))
        .collect()
}

#[tokio::test]
async fn retirement_ends_protection_and_memory_rights_of_exactly_one_assistant() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let (socket, studio) = owner_phone(home).await?;
    let remote = harw_home::profile_dir(home, "default")?.join("session-host/remote");
    let provisioned = provision(home, PHONE, REVIEW).await?;
    let reviewer = provisioned["instance_id"].as_str().ok_or("reviewer")?;
    let grant = [&messaging_grant(&studio)[..], &["--until-revoked"]].concat();
    confirmed(home, &grant).await?;

    // Both assistants of the owner keep their duties in the same directory.
    let selection = ["--device", PHONE, "--instance", studio.as_str()];
    let export = [&["export-personal-reference"][..], &selection].concat();
    let first: AssistantInstanceRef = serde_json::from_value(uia(home, &export).await?)?;
    let mut second = first.clone();
    second.key.instance_id = AssistantInstanceId::parse(reviewer)?;
    let own_duty = assign(&remote, &first, "exec")?;
    let other_duty = assign(&remote, &second, "egress-flow")?;
    let other_bytes = fs::read(&other_duty)?;

    let spaces = [&["memory"][..], &selection, &["spaces"]].concat();
    let changes: [&[&str]; 5] = [
        &[
            "create",
            "--space",
            "notes",
            "--mutation-id",
            "create-notes",
        ],
        &[
            "grant",
            "--right",
            "write",
            "--space",
            "notes",
            "--mutation-id",
            "grant-notes",
        ],
        &[
            "shared",
            "create",
            "--space",
            "team",
            "--mutation-id",
            "create-team",
        ],
        &[
            "shared",
            "grant",
            "--space",
            "team",
            "--assistant",
            studio.as_str(),
            "--right",
            "write",
            "--mutation-id",
            "grant-studio",
        ],
        &[
            "shared",
            "grant",
            "--space",
            "team",
            "--assistant",
            reviewer,
            "--right",
            "write",
            "--mutation-id",
            "grant-reviewer",
        ],
    ];
    for change in changes {
        let applied = confirmed(home, &[&spaces[..], change].concat()).await?;
        assert_eq!(applied["state"], "applied");
    }
    let text = temp.path().join("plan.txt");
    fs::write(&text, "The shared plan has three open points.")?;
    let write = [
        &spaces[..],
        &[
            "shared",
            "write",
            "--space",
            "team",
            "--fact",
            "plan",
            "--expected-revision",
            "0",
            "--mutation-id",
            "write-plan",
        ],
    ]
    .concat();
    let preview = uia_with(home, &write, &text).await?;
    let token = preview["confirmation"].as_str().ok_or("write review")?;
    let apply = [&write[..], &["--confirm", token]].concat();
    assert_eq!(uia_with(home, &apply, &text).await?["state"], "applied");

    // One unreadable file or store is unknown and blocks. It is never empty.
    let pause = [&["lifecycle", "pause"][..], &selection].concat();
    let retire = [&["lifecycle", "retire"][..], &selection].concat();
    confirmed(home, &pause).await?;
    let damaged = remote.join("dod-assignment-x.json");
    let foreign = remote.join("personal-uia/memory-spaces-foreign");
    private_file(&damaged, b"damaged")?;
    fs::DirBuilder::new().mode(0o700).create(&foreign)?;
    let blocked = uia(home, &retire).await?;
    assert_eq!(blocked["unreadable"], json!(["defense", "shared"]));
    for area in ["defense", "shared"] {
        assert_eq!(blocked["inventory"][area], json!({"state": "unknown"}));
    }
    assert_eq!(blocked["ready"], false);
    assert!(blocked.get("confirmation").is_none());
    fs::remove_file(damaged)?;
    fs::remove_dir(foreign)?;

    let review = uia(home, &retire).await?;
    assert_eq!(review["unreadable"], json!([]));
    assert_eq!(review["ready"], true);
    let duties = &review["inventory"]["defense"]["items"];
    assert_eq!(kinds(duties)?, ["defense_assignment"]);
    assert_eq!(duties[0]["until_revoked"], true);
    assert_eq!(
        kinds(&review["inventory"]["shared"]["items"])?,
        ["memory_grant", "shared_memory_grant"]
    );
    let token = review["confirmation"].as_str().ok_or("retire review")?;
    let apply = [&retire[..], &["--confirm", token]].concat();
    let retired = uia(home, &apply).await?;
    assert_eq!(retired["state"], "applied");
    let receipt = &retired["receipt"];
    assert_eq!(receipt["state"], "complete");
    let withdrawn: BTreeSet<_> = kinds(&receipt["withdrawn"])?.into_iter().collect();
    assert_eq!(
        withdrawn,
        BTreeSet::from([
            "defense_assignment",
            "device_grant",
            "memory_grant",
            "shared_memory_grant"
        ])
    );
    assert!(kinds(&receipt["retained"])?.contains(&"memory_spaces"));
    assert_eq!(&uia(home, &apply).await?["receipt"], receipt);

    // The other assistant keeps its duty, its right and every shared record.
    let ended: Value = serde_json::from_slice(&fs::read(&own_duty)?)?;
    assert_eq!(ended.get("assignment"), Some(&Value::Null));
    assert_eq!(ended["revision"], 2);
    assert_eq!(fs::read(&other_duty)?, other_bytes);
    let shared = [
        "memory",
        "--device",
        PHONE,
        "--instance",
        reviewer,
        "spaces",
        "shared",
    ];
    let show = [&shared[..], &["show", "--space", "team"]].concat();
    let team = uia(home, &show).await?;
    let grants = team["grants"].as_array().ok_or("shared grants")?;
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["instance"], reviewer);
    let records = team["records"].as_array().ok_or("shared records")?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["author"], json!(studio));
    let read = [&shared[..], &["read", "--space", "team", "--fact", "plan"]].concat();
    assert_eq!(
        uia(home, &read).await?["text"],
        "The shared plan has three open points.\n"
    );
    socket.abort();
    Ok(())
}

#[tokio::test]
async fn owner_messaging_until_revoked_binds_lifetime_and_revision_to_review() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let (socket, instance) = owner_phone(home).await?;
    let grant = messaging_grant(&instance);
    let persistent = [&grant[..], &["--until-revoked"]].concat();
    let expiry = Timestamp::now()
        .checked_add(SignedDuration::from_secs(3600))?
        .to_string();
    let timed = [&grant[..], &["--expires-at", &expiry]].concat();

    // An Owner device keeps its rights until revoked, so it takes no expiry.
    let marker = Timestamp::MAX.to_string();
    let invalid = [&grant[..], &["--expires-at", &marker]].concat();
    refused(home, &invalid, "in der Zukunft").await?;
    refused(home, &timed, "bis zum Widerruf").await?;
    let preview = uia(home, &persistent).await?;
    let token = preview["confirmation"].as_str().ok_or("owner review")?;
    let permissions = json!(["discover", "read_conversation", "send_message"]);
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["until_revoked"], true);
    assert_eq!(preview.get("expires_at"), Some(&Value::Null));
    assert_eq!(preview["capabilities"], permissions);
    let before = details(home, PHONE, &instance).await?;
    assert_eq!(before.get("grant"), Some(&Value::Null));

    let apply = [&persistent[..], &["--confirm", token]].concat();
    let issued = uia(home, &apply).await?;
    assert_eq!(issued["state"], "applied");
    assert_eq!(issued["grant_revision"], 1);
    assert_eq!(issued["until_revoked"], true);
    assert_eq!(issued.get("expires_at"), Some(&Value::Null));
    assert_eq!(issued["capabilities"], permissions);
    assert!(issued.get("confirmation").is_none());
    refused(home, &apply, "Bestätigung ungültig").await?;
    let active = details(home, PHONE, &instance).await?;
    assert_eq!(active["device_grant"], "messages");
    assert_eq!(
        active["grant"],
        json!({
            "revision": 1, "until_revoked": true, "expires_at": null, "permissions": permissions
        })
    );

    let renewal = uia(home, &persistent).await?;
    assert_eq!(renewal["expected_grant_revision"], 1);
    let list = cli(
        home,
        &["uia", "list", "--device", PHONE, "--instance", &instance],
    )
    .await?;
    assert!(list.status.success());
    let display = String::from_utf8(list.stdout)?;
    assert!(display.contains("bis zum Widerruf"));
    assert!(!display.contains("9999-"));
    let token = renewal["confirmation"].as_str().ok_or("renewal review")?;
    let revoke = [
        "revoke-personal",
        "--device",
        PHONE,
        "--instance",
        &instance,
    ];
    let revoked = confirmed(home, &revoke).await?;
    assert_eq!(revoked["grant_revision"], 2);
    assert!(revoked.get("until_revoked").is_none());
    let replay = [&persistent[..], &["--confirm", token]].concat();
    refused(home, &replay, "Bestätigung ungültig").await?;
    let after = details(home, PHONE, &instance).await?;
    assert_eq!(after["device_grant"], "revoked");
    assert_eq!(after["grant"]["revision"], 2);
    assert_eq!(after["grant"]["permissions"], json!([]));
    socket.abort();
    Ok(())
}

#[tokio::test]
async fn messaging_until_revoked_requires_owner_at_preview_and_confirmation() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let (socket, instance) = owner_phone(home).await?;
    let grant = messaging_grant(&instance);
    let persistent = [&grant[..], &["--until-revoked"]].concat();
    let preview = uia(home, &persistent).await?;
    let token = preview["confirmation"].as_str().ok_or("owner review")?;
    let apply = [&persistent[..], &["--confirm", token]].concat();

    let profile = harw_home::profile_dir(home, "default")?;
    let registry = DeviceRegistry::new(&profile.join("session-host/remote"));
    let phone = DeviceId::try_from_str(PHONE)?;
    assert!(
        registry
            .set_tier(&phone, PermissionTier::Maintainer)?
            .written
    );
    refused(home, &persistent, "Owner").await?;
    refused(home, &apply, "Owner").await?;
    // Another device needs an end, which the owner chooses without an upper limit.
    let until = Timestamp::now().checked_add(SignedDuration::from_secs(30 * 24 * 60 * 60))?;
    let expiry = until.to_string();
    let timed = [&grant[..], &["--expires-at", &expiry]].concat();
    let timed = uia(home, &timed).await?;
    assert_eq!(timed["state"], "preview");
    assert_eq!(timed["expires_at"], json!(until));
    assert!(timed.get("until_revoked").is_none());
    let after = details(home, PHONE, &instance).await?;
    assert_eq!(after.get("grant"), Some(&Value::Null));

    // The operator must remain able to withdraw a previously issued grant
    // after a role change. Never require re-elevation to revoke it.
    assert!(registry.set_tier(&phone, PermissionTier::Owner)?.written);
    let issued = confirmed(home, &persistent).await?;
    assert_eq!(issued["grant_revision"], 1);
    let export = [
        "export-personal-reference",
        "--device",
        PHONE,
        "--instance",
        &instance,
    ];
    let reference = uia(home, &export).await?;
    assert_eq!(reference["key"]["instance_id"], instance);
    assert!(
        registry
            .set_tier(&phone, PermissionTier::Maintainer)?
            .written
    );
    refused(home, &persistent, "Owner").await?;
    let revoke = [
        "revoke-personal",
        "--device",
        PHONE,
        "--instance",
        &instance,
    ];
    let removed = confirmed(home, &revoke).await?;
    assert_eq!(removed["grant_revision"], 2);
    let revoked = details(home, PHONE, &instance).await?;
    assert_eq!(revoked["device_grant"], "revoked");
    assert_eq!(revoked["grant"]["until_revoked"], true);
    assert_eq!(revoked["grant"]["permissions"], json!([]));
    refused(home, &export, "keine aktuelle UIA-Ansicht").await?;
    socket.abort();
    Ok(())
}

#[tokio::test]
async fn personal_task_delegation_needs_approval_and_rejects_replay_after_revoke() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let profile = harw_home::profile_dir(home, "default")?;
    let remote = profile.join("session-host/remote");
    enroll(&remote, &[(PHONE, true), (DESK, false)])?;
    install(&profile)?;
    select_model(&profile, "offline")?;
    let socket = coordinator(home, "")?;
    let host = RecordStore::new(&remote.join("host"));
    let epoch = host.next_epoch()?;
    membership(home, "issue", PHONE, None).await?;
    let provisioned = provision(home, PHONE, STUDIO).await?;
    let instance = provisioned["instance_id"].as_str().ok_or("instance")?;
    let owner = provisioned["owner_user_id"].as_str().ok_or("owner")?;
    membership(home, "issue", DESK, Some(owner)).await?;
    confirmed(
        home,
        &[
            "configure-personal-model",
            "--device",
            PHONE,
            "--instance",
            instance,
            "--follow-profile",
        ],
    )
    .await?;
    let initial = details(home, PHONE, instance).await?;
    assert_eq!(initial["device_grant"], "missing");
    assert_eq!(initial.get("grant"), Some(&Value::Null));

    let grant =
        |device: &'static str| ["grant-personal", "--device", device, "--instance", instance];
    let required = [
        "--read-conversation",
        "--send-messages",
        "--observe-activity",
    ];
    let ordinary = [&grant(PHONE)[..], &required].concat();
    let delegated = [&ordinary[..], &["--delegate-tasks"]].concat();
    let unapproved = [&grant(DESK)[..], &required, &["--delegate-tasks"]].concat();

    // Both devices belong to the same user. The phone's opt-in is device-local.
    refused(home, &unapproved, "Owner-Gerät mit approve").await?;
    let desk = details(home, DESK, instance).await?;
    assert_eq!(desk.get("grant"), Some(&Value::Null));
    for missing in required {
        let incomplete: Vec<_> = delegated
            .iter()
            .copied()
            .filter(|arg| *arg != missing)
            .collect();
        refused(home, &incomplete, missing).await?;
    }
    let selection = confirmed(home, &grant(PHONE)).await?;
    assert_eq!(selection["grant_revision"], 1);
    assert_eq!(selection["capabilities"], json!(["discover"]));
    let regular = confirmed(home, &ordinary).await?;
    let permissions = json!([
        "discover",
        "read_conversation",
        "send_message",
        "observe_activity"
    ]);
    assert_eq!(regular["grant_revision"], 2);
    assert_eq!(regular["capabilities"], permissions);
    assert!(regular.get("delegation_scope").is_none());
    let before = details(home, PHONE, instance).await?;
    assert_eq!(before["grant"]["permissions"], permissions);

    // Compare both reviews over the very same grant revision.
    let plain = uia(home, &ordinary).await?;
    let preview = uia(home, &delegated).await?;
    let scope = preview["delegation_scope"]
        .as_str()
        .ok_or("delegation scope")?;
    assert!(scope.contains("vorab freigegeben"));
    assert!(scope.contains("rein lesend"));
    assert!(scope.contains("Intent Cycle"));
    assert_eq!(plain["expected_grant_revision"], 2);
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["expected_grant_revision"], 2);
    let plain_token = plain["confirmation"].as_str().ok_or("ordinary review")?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("delegation review")?;
    assert_ne!(token, plain_token);
    let wrong = [&delegated[..], &["--confirm", plain_token]].concat();
    refused(home, &wrong, "Bestätigung ungültig").await?;
    let apply = [&delegated[..], &["--confirm", token]].concat();
    let registry = DeviceRegistry::new(&remote);
    let phone = DeviceId::try_from_str(PHONE)?;
    assert!(
        registry
            .set_tier(&phone, PermissionTier::Maintainer)?
            .written
    );
    refused(home, &apply, "Ohne Ablaufzeitpunkt").await?;
    let paused = details(home, PHONE, instance).await?;
    assert_eq!(paused["device_grant"], "owner_required");
    assert_eq!(paused["grant"]["permissions"], json!([]));

    assert!(registry.set_tier(&phone, PermissionTier::Owner)?.written);
    assert_eq!(details(home, PHONE, instance).await?, before);
    let issued = confirmed(home, &delegated).await?;
    let delegated_permissions = json!([
        "discover",
        "read_conversation",
        "send_message",
        "observe_activity",
        "delegate_tasks"
    ]);
    assert_eq!(issued["state"], "applied");
    assert_eq!(issued["grant_revision"], 3);
    assert_eq!(issued["delegation_scope"], scope);
    assert_eq!(issued["capabilities"], delegated_permissions);
    let active = details(home, PHONE, instance).await?;
    assert_eq!(
        active["grant"],
        json!({
            "revision": 3, "until_revoked": true, "expires_at": null,
            "permissions": delegated_permissions
        })
    );

    // A role downgrade suspends every right without rewriting the grant.
    assert!(
        registry
            .set_tier(&phone, PermissionTier::Maintainer)?
            .written
    );
    let downgraded = details(home, PHONE, instance).await?;
    assert_eq!(downgraded["device_grant"], "owner_required");
    assert_eq!(downgraded["grant"]["revision"], 3);
    assert_eq!(downgraded["grant"]["permissions"], json!([]));
    assert!(registry.set_tier(&phone, PermissionTier::Owner)?.written);
    assert_eq!(details(home, PHONE, instance).await?, active);

    let renewal = uia(home, &delegated).await?;
    assert_eq!(renewal["expected_grant_revision"], 3);
    let renewal_token = renewal["confirmation"].as_str().ok_or("renewal review")?;
    let revoke = ["revoke-personal", "--device", PHONE, "--instance", instance];
    let revoked = confirmed(home, &revoke).await?;
    assert_eq!(revoked["grant_revision"], 4);
    let replay = [&delegated[..], &["--confirm", renewal_token]].concat();
    refused(home, &replay, "Bestätigung ungültig").await?;
    let after = details(home, PHONE, instance).await?;
    assert_eq!(after["device_grant"], "revoked");
    assert_eq!(
        after["grant"],
        json!({
            "revision": 4, "until_revoked": true, "expires_at": null, "permissions": []
        })
    );
    assert_eq!(details(home, DESK, instance).await?, desk);
    assert_eq!(host.durable_epoch()?.get(), epoch);
    socket.abort();
    Ok(())
}

#[tokio::test]
async fn persona_revision_grant_is_device_specific_and_requires_its_own_review() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let profile = harw_home::profile_dir(home, "default")?;
    let remote = profile.join("session-host/remote");
    enroll(&remote, &[(PHONE, true), (DESK, false)])?;
    install(&profile)?;
    let socket = coordinator(home, "")?;
    let host = RecordStore::new(&remote.join("host"));
    let epoch = host.next_epoch()?;
    membership(home, "issue", PHONE, None).await?;
    let provisioned = provision(home, PHONE, STUDIO).await?;
    let instance = provisioned["instance_id"].as_str().ok_or("instance")?;
    let owner = provisioned["owner_user_id"].as_str().ok_or("owner")?;
    membership(home, "issue", DESK, Some(owner)).await?;
    let grant =
        |device: &'static str| ["grant-personal", "--device", device, "--instance", instance];

    // No model, conversation grant or approval opt-in is needed for this read.
    let desk = grant(DESK);
    let read = [&desk[..], &["--read-persona-revision"]].concat();
    let plain = uia(home, &desk).await?;
    let review = uia(home, &read).await?;
    let token = review["confirmation"].as_str().ok_or("revision review")?;
    let old = plain["confirmation"].as_str().ok_or("selection review")?;
    assert_ne!(token, old);
    assert_eq!(plain["capabilities"], json!(["discover"]));
    let expected = json!(["discover", "read_persona_revision"]);
    assert_eq!(review["capabilities"], expected);
    assert!(review.get("delegation_scope").is_none());
    let wrong = [&read[..], &["--confirm", old]].concat();
    refused(home, &wrong, "Bestätigung ungültig").await?;
    let other = [
        &grant(PHONE)[..],
        &["--read-persona-revision", "--confirm", token],
    ]
    .concat();
    refused(home, &other, "Bestätigung ungültig").await?;
    assert_eq!(details(home, PHONE, instance).await?["grant"], Value::Null);
    let apply = [&read[..], &["--confirm", token]].concat();
    assert_eq!(uia(home, &apply).await?["grant_revision"], 1);
    let active = details(home, DESK, instance).await?;
    assert_eq!(active["model_binding"], "unconfigured");
    assert_eq!(active["device_grant"], "selection");
    assert_eq!(active["grant"]["permissions"], expected);
    let replacement = confirmed(home, &desk).await?;
    assert_eq!(replacement["capabilities"], json!(["discover"]));
    refused(home, &apply, "Bestätigung ungültig").await?;
    assert_eq!(
        details(home, DESK, instance).await?["grant"]["permissions"],
        json!(["discover"])
    );

    let all = [
        "--read-conversation",
        "--send-messages",
        "--observe-activity",
        "--delegate-tasks",
        "--read-persona-revision",
    ];
    let unapproved = [&desk[..], &all].concat();
    refused(home, &unapproved, "Owner-Gerät mit approve").await?;
    let combined = [&grant(PHONE)[..], &all].concat();
    let issued = confirmed(home, &combined).await?;
    let permissions = json!([
        "discover",
        "read_conversation",
        "send_message",
        "observe_activity",
        "delegate_tasks",
        "read_persona_revision"
    ]);
    assert_eq!(issued["capabilities"], permissions);
    assert!(issued["delegation_scope"].is_string());
    assert_eq!(
        details(home, PHONE, instance).await?["grant"]["permissions"],
        permissions
    );
    let registry = DeviceRegistry::new(&remote);
    let phone = DeviceId::try_from_str(PHONE)?;
    assert!(
        registry
            .set_tier(&phone, PermissionTier::Maintainer)?
            .written
    );
    let downgraded = details(home, PHONE, instance).await?;
    assert_eq!(downgraded["device_grant"], "owner_required");
    assert_eq!(downgraded["grant"]["permissions"], json!([]));
    assert_eq!(host.durable_epoch()?.get(), epoch);
    socket.abort();
    Ok(())
}

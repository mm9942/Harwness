//! Exercise the public CLI grammar and the real application adapters on
//! isolated homes. No process-global environment mutation or remote account.

use std::{
    fs,
    os::unix::fs::{PermissionsExt as _, symlink},
    path::PathBuf,
    time::Duration,
};

use clap::Parser as _;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
};

use super::*;
use crate::{
    cli::{Cli, Command},
    setup_cmd::journal::DIR,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn action(argv: &[&str]) -> TestResult<SetupAction> {
    let cli = Cli::try_parse_from([&["harw", "setup"][..], argv].concat())?;
    if cli.global.model.is_some() || cli.global.goal.is_some() {
        return Err("setup shadowed a global flag".into());
    }
    let Some(Command::Setup { action }) = cli.command else {
        return Err("unexpected command".into());
    };
    Ok(action)
}

fn args(argv: &[&str]) -> TestResult<PlanArgs> {
    let SetupAction::Plan(request) = action(&[&["plan"][..], argv].concat())? else {
        return Err("unexpected plan".into());
    };
    Ok(request)
}

async fn plan(home: &Path, request: &PlanArgs) -> TestResult<Value> {
    Ok(run(home, SetupAction::Plan(request.clone())).await?)
}

fn value(result: &Value, field: &str) -> TestResult<String> {
    Ok(result[field].as_str().ok_or("missing field")?.to_owned())
}

async fn resume(
    home: &Path,
    request: &PlanArgs,
    plan: &Value,
    step: Option<&Value>,
) -> TestResult<Value> {
    let args = ResumeArgs {
        request: request.clone(),
        confirm: value(plan, "confirm")?,
        approve_effect: step.map(|step| value(step, "approve_effect")).transpose()?,
    };
    Ok(run(home, SetupAction::Resume(args)).await?)
}

async fn verify(home: &Path, request: &PlanArgs, plan: &Value) -> TestResult<Value> {
    Ok(run(
        home,
        SetupAction::Verify(VerifyArgs {
            request: request.clone(),
            receipt: Some(value(plan, "receipt_id")?.parse()?),
        }),
    )
    .await?)
}

#[tokio::test]
async fn cold_bootstrap_has_no_model_or_prerequisite_service_and_replays_read_only() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("private-path-marker");
    let other = temp.path().join("other");
    let request = args(&[])?;
    let preview = plan(&home, &request).await?;
    assert_eq!(preview["writes"], false);
    assert_eq!(preview["review"]["network"], false);
    assert!(!preview.to_string().contains("private-path-marker"));
    assert!(resume(&other, &request, &preview, None).await.is_err());
    assert!(!home.exists() && !other.exists());
    let committed = resume(&home, &request, &preview, None).await?;
    assert_eq!(committed["state"], "verified");
    assert_eq!(committed["verified_at_endpoint"], false);
    let installation = fs::read(home.join("installation_id"))?;
    let site = Site::open(&home)?;
    let config = site.resolve(&site.document(&site.require_root()?)?)?;
    assert!(config.harness.default_provider.is_none() && config.harness.default_model.is_none());
    assert!(config.providers.values().all(|provider| !provider.enabled));
    let auth = home.join("auth.toml");
    assert_eq!(fs::metadata(&auth)?.permissions().mode() & 0o777, 0o600);
    let path = home.join(DIR).join(value(&preview, "receipt_id")?);
    let initial = fs::read(&path)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        resume(&home, &request, &preview, None).await?["replayed"],
        true
    );
    assert_eq!(
        verify(&home, &request, &preview).await?["state"],
        "verified"
    );
    assert_eq!(fs::read(path)?, initial);
    assert_eq!(fs::read(home.join("installation_id"))?, installation);
    assert_eq!(plan(&home, &request).await?["already_satisfied"], true);
    fs::set_permissions(auth, fs::Permissions::from_mode(0o644))?;
    assert_eq!(verify(&home, &request, &preview).await?["state"], "drift");
    Ok(())
}

#[tokio::test]
async fn no_operator_approval_means_no_permissions_or_journal_changes() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("root");
    fs::create_dir(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o755))?;
    let request = args(&["--step", "protect-home"])?;
    let preview = plan(&home, &request).await?;
    let step = resume(&home, &request, &preview, None).await?;
    assert_eq!(step["state"], "awaiting_effect_approval");
    assert!(!home.join(DIR).exists());
    assert_eq!(fs::metadata(&home)?.permissions().mode() & 0o777, 0o755);
    let foreign = plan(&home, &request).await?;
    assert!(
        resume(&home, &request, &foreign, Some(&step))
            .await
            .is_err()
    );
    assert!(!home.join(DIR).exists());
    let fixed = resume(&home, &request, &preview, Some(&step)).await?;
    assert_eq!(fixed["state"], "verified");
    assert_eq!(fs::metadata(&home)?.permissions().mode() & 0o777, 0o700);
    let again = plan(&home, &request).await?;
    assert_eq!(again["already_satisfied"], true);
    Ok(())
}

#[tokio::test]
async fn expired_scope_cross_profile_symlinks_and_uncatalogued_commands_fail_closed() -> TestResult
{
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("new");
    let root = Site::open(&home)?;
    let request = args(&[])?;
    let (review, _) = prepare(
        &root,
        &request,
        now() - PLAN_TTL - 10,
        ContentDigest::of(b"test"),
    )?;
    assert!(
        resume(&home, &request, &json!({"confirm":review.confirm()?}), None)
            .await
            .is_err()
    );
    assert!(!home.exists());
    assert!(action(&["plan", "--url", "https://invalid.example"]).is_err());
    assert!(action(&["plan", "--step", "install-service"]).is_err());
    assert!(
        plan(&home, &args(&["--definition", "invalid"])?)
            .await
            .is_err()
    );
    let other = temp.path().join("other");
    crate::home::ensure_home(&other)?;
    symlink(&other, &home)?;
    assert!(plan(&home, &request).await.is_err());
    let receipt_dir = other.join(DIR);
    symlink(temp.path(), &receipt_dir)?;
    assert!(Journal::read(&Site::open(&other)?, review.id()?).is_err());
    assert!(!temp.path().join(review.id()?.to_string()).exists());
    Ok(())
}

fn configured(home: &Path, endpoint: &str, auth: &str) -> TestResult<PathBuf> {
    let profile = crate::home::ensure_home(home)?.profile_dir;
    fs::write(
        profile.join("models/fixture-model.toml"),
        "id = \"fixture-model\"\nprovider = \"fixture\"\ncontext_window = 32768\n",
    )?;
    fs::write(
        profile.join("providers/fixture.toml"),
        format!(
            "name = \"fixture\"\napi = \"openai-chat\"\nbase_url = {endpoint:?}\nenabled = true\n{auth}\n"
        ),
    )?;
    Ok(profile)
}

fn model(step: &str) -> TestResult<PlanArgs> {
    args(&[
        "--step",
        step,
        "--provider",
        "fixture",
        "--model-id",
        "fixture-model",
    ])
}

#[tokio::test]
async fn model_selection_checks_the_endpoint_and_preserves_a_concurrent_profile_edit() -> TestResult
{
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let profile = configured(
        home,
        "https://api.example.org/v1",
        "auth = \"env:HARW_FIXTURE_UNUSED\"",
    )?;
    let path = profile.join("config.toml");
    let provider = profile.join("providers/fixture.toml");
    let request = model("select-model")?;
    let preview = plan(home, &request).await?;
    assert_eq!(preview["review"]["remote_processor"], true);
    assert_eq!(preview["review"]["provider_requests"], 0);
    assert_eq!(preview["review"]["local_memory"], "unchanged");
    let step = resume(home, &request, &preview, None).await?;
    assert!(!profile.join("config.toml.lock").exists());
    assert!(!home.join(DIR).exists());
    let original = fs::read_to_string(&provider)?;
    fs::write(
        &provider,
        original.replace("api.example.org", "changed.example.org"),
    )?;
    assert!(resume(home, &request, &preview, Some(&step)).await.is_err());
    fs::write(&provider, &original)?;
    fs::write(&path, "# independently edited\n")?;
    assert!(resume(home, &request, &preview, Some(&step)).await.is_err());
    assert_eq!(fs::read_to_string(&path)?, "# independently edited\n");
    let preview = plan(home, &request).await?;
    let step = resume(home, &request, &preview, None).await?;
    let result = resume(home, &request, &preview, Some(&step)).await?;
    assert_eq!(result["evidence"], "profile_model_selected");
    assert_eq!(
        result["next"],
        "next_start_only_verify_connection_separately"
    );
    let selected = fs::read_to_string(&path)?;
    assert!(selected.contains("# independently edited"));
    assert!(selected.contains("default_provider = \"fixture\""));
    assert!(selected.contains("default_model = \"fixture-model\""));
    assert!(!selected.contains("uia_provider"));
    assert_eq!(
        fs::read_to_string(profile.join("config.toml.bak.1"))?,
        "# independently edited\n"
    );
    let again = plan(home, &request).await?;
    assert_eq!(again["already_satisfied"], true);
    assert_eq!(
        resume(home, &request, &again, None).await?["state"],
        "verified"
    );
    assert!(!profile.join("config.toml.bak.2").exists());
    fs::write(&path, format!("{selected}\n# later change\n"))?;
    assert_eq!(verify(home, &request, &preview).await?["state"], "drift");
    assert_eq!(
        resume(home, &request, &preview, None).await?["state"],
        "drift"
    );
    assert!(fs::read_to_string(path)?.contains("later change"));
    Ok(())
}

#[tokio::test]
async fn false_provider_credential_is_rejected_then_recovered_only_by_a_new_operator_request()
-> TestResult {
    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let path = home.join("secrets/test-key");
    configured(
        &home,
        &endpoint,
        &format!(
            "auth = \"file:{}\"\nauth_header = \"bearer\"",
            path.display()
        ),
    )?;
    let request = model("check-provider")?;
    let missing = plan(&home, &request).await?;
    let step = resume(&home, &request, &missing, None).await?;
    let result = resume(&home, &request, &missing, Some(&step)).await?;
    assert_eq!(result["evidence"], "credential_unavailable");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
    fs::create_dir_all(home.join("secrets"))?;
    for (secret, status, body, expected) in [
        (
            "fixture-rejected",
            "401 Unauthorized",
            "do-not-expose-this-body",
            "credential_rejected",
        ),
        (
            "fixture-accepted",
            "200 OK",
            r#"{"data":[{"id":"fixture-model"}]}"#,
            "model_listed",
        ),
    ] {
        fs::write(&path, secret)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let preview = plan(&home, &request).await?;
        let step = resume(&home, &request, &preview, None).await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
        let provider = async {
            let (mut socket, _) = listener.accept().await?;
            let mut request = vec![0; 4096];
            let mut used = 0;
            while !request[..used].windows(4).any(|s| s == b"\r\n\r\n") {
                let read = socket.read(&mut request[used..]).await?;
                if read == 0 {
                    return Err("empty request".into());
                }
                used += read;
            }
            let request = std::str::from_utf8(&request[..used])?;
            assert!(request.starts_with("GET /v1/models HTTP/1.1"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains(&format!("authorization: bearer {secret}"))
            );
            socket.write_all(format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",body.len()
            ).as_bytes()).await?;
            TestResult::Ok(())
        };
        let (server, response) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(provider, resume(&home, &request, &preview, Some(&step)))
        })
        .await?;
        server?;
        let response = response?;
        assert_eq!(response["evidence"], expected);
        let replay = resume(&home, &request, &preview, None).await?;
        assert_eq!(replay["historical_probe"], true);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
        let receipt = fs::read_to_string(home.join(DIR).join(value(&preview, "receipt_id")?))?;
        for forbidden in [secret, "do-not-expose-this-body", "test-key", "file:"] {
            assert!(!receipt.contains(forbidden));
            for output in [&preview, &step, &response, &replay] {
                assert!(!output.to_string().contains(forbidden));
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn named_uia_selection_binds_the_reviewed_context_without_printing_it() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let profile = crate::home::ensure_home(home)?.profile_dir;
    let request = args(&[
        "--step",
        "select-uia",
        "--definition",
        "harwness.agent.setup-uia@1",
    ])?;
    assert!(plan(home, &request).await.is_err());
    let dir = profile.join("agents/setup-uia");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("definition.toml"),
        "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.setup-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\nname = \"Fixture\"\ndescription = \"Setup fixture\"\n",
    )?;
    fs::write(dir.join("identity.md"), "private-identity-marker")?;
    let preview = plan(home, &request).await?;
    assert!(!preview.to_string().contains("private-identity-marker"));
    let step = resume(home, &request, &preview, None).await?;
    fs::write(dir.join("USER.md"), "new private text")?;
    assert!(resume(home, &request, &preview, Some(&step)).await.is_err());
    let preview = plan(home, &request).await?;
    let step = resume(home, &request, &preview, None).await?;
    assert!(!step.to_string().contains("new private text"));
    assert_eq!(
        resume(home, &request, &preview, Some(&step)).await?["evidence"],
        "profile_uia_selected"
    );
    assert!(
        fs::read_to_string(profile.join("config.toml"))?.contains("harwness.agent.setup-uia@1")
    );
    assert!(!profile.join("session-host").exists());
    Ok(())
}

#[tokio::test]
async fn setup_proposal_is_a_short_lived_comparison_never_an_approval() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let profile = crate::home::ensure_home(home)?.profile_dir;
    let dir = profile.join("agents/setup-uia");
    fs::create_dir_all(&dir)?;
    let id = "harwness.agent.setup-uia@1";
    fs::write(
        dir.join("definition.toml"),
        format!(
            "schema = \"harwness.agent/v1\"\nid = \"{id}\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\nname = \"Fixture\"\ndescription = \"Setup fixture\"\n"
        ),
    )?;
    fs::write(dir.join("identity.md"), "private-identity-marker")?;
    let request = args(&["--step", "select-uia", "--definition", id])?;
    let site = Site::open(home)?;
    let root = site.require_root()?;
    let expires = now() + 180;
    let (_, offer, _) = selection::proposal(&site, &root, &request, expires)?;
    let key = offer.review_key();
    let source = ContentDigest::of(b"reviewed bootstrap").to_string();
    let offer_step = |step: &str| {
        args(&[
            "--step",
            step,
            "--instance",
            "named-uia",
            "--device",
            "owner",
            "--source-receipt",
            &source,
            "--definition",
            id,
        ])
    };
    offer_step("handoff")?.validate()?;
    assert!(offer_step("check-device")?.validate().is_err());
    let checked = |token: &str| {
        args(&[
            "--step",
            "select-uia",
            "--definition",
            id,
            "--expect-proposal",
            token,
        ])
    };
    let proposed = checked(&key)?;
    let initial = fs::read(profile.join("config.toml"))?;
    let preview = plan(home, &proposed).await?;
    assert_eq!(preview["review"]["matched_proposal"], json!(offer));
    assert_eq!(preview["expires_at_unix"], expires);
    assert_eq!(preview["requires_effect_approval"], true);
    assert!(!preview.to_string().contains("private-identity-marker"));
    assert!(checked("not-a-reference").is_err());
    let forged = format!("{expires}.{}", ContentDigest::of(b"foreign"));
    assert!(plan(home, &checked(&forged)?).await.is_err());
    let (_, expired, _) = selection::proposal(&site, &root, &request, now() - 1)?;
    assert!(plan(home, &checked(&expired.review_key())?).await.is_err());
    assert!(
        plan(home, &args(&["--expect-proposal", &key])?)
            .await
            .is_err()
    );
    assert!(
        resume(home, &proposed, &json!({"confirm": key}), None)
            .await
            .is_err()
    );
    assert!(resume(home, &request, &preview, None).await.is_err());
    let step = resume(home, &proposed, &preview, None).await?;
    assert_eq!(step["state"], "awaiting_effect_approval");
    assert!(
        resume(
            home,
            &proposed,
            &preview,
            Some(&json!({"approve_effect":key}))
        )
        .await
        .is_err()
    );
    assert_eq!(fs::read(profile.join("config.toml"))?, initial);
    fs::write(dir.join("USER.md"), "context changed")?;
    assert!(plan(home, &proposed).await.is_err());
    assert!(
        resume(home, &proposed, &preview, Some(&step))
            .await
            .is_err()
    );
    let (_, fresh, _) = selection::proposal(&site, &root, &request, expires)?;
    let current = checked(&fresh.review_key())?;
    let reviewed = plan(home, &current).await?;
    let approved = resume(home, &current, &reviewed, None).await?;
    assert_eq!(
        resume(home, &current, &reviewed, Some(&approved)).await?["state"],
        "verified"
    );
    assert!(plan(home, &current).await.is_err());
    assert_eq!(
        verify(home, &current, &reviewed).await?["state"],
        "verified"
    );
    let restore = args(&[
        "--step",
        "restore-selection",
        "--source-receipt",
        &value(&reviewed, "receipt_id")?,
    ])?;
    assert_eq!(
        plan(home, &restore).await?["requires_effect_approval"],
        true
    );
    Ok(())
}

#[tokio::test]
async fn interrupted_after_config_commit_reconciles_without_rewriting() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let profile = configured(home, "http://127.0.0.1:38348/v1", "auth_header = \"none\"")?;
    let request = model("select-model")?;
    let site = Site::open(home)?;
    let (review, _) = prepare(&site, &request, now(), ContentDigest::of(b"interrupted"))?;
    let preview = json!({"confirm":review.confirm()?,"receipt_id":review.id()?});
    {
        let journal = Journal::lock(&site, site.require_root()?, review.id()?)?;
        let root = Identity::read(&journal.root)?;
        let receipt = Receipt::new(review, root, None);
        journal.save(&receipt)?;
        selection::apply(&site, &journal.root, &request, &receipt.review, now() + 60)?;
        // Drop the lock without persisting the result.
    }
    assert_eq!(
        verify(home, &request, &preview).await?["state"],
        "uncertain"
    );
    let result = resume(home, &request, &preview, None).await?;
    assert_eq!(result["state"], "verified");
    assert_eq!(result["replayed"], true);
    assert!(!profile.join("config.toml.bak.2").exists());
    Ok(())
}

#[tokio::test]
async fn rollback_uses_only_original_fields_under_a_new_approval_and_never_grants_access()
-> TestResult {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let profile = configured(home, "http://127.0.0.1:38348/v1", "auth_header = \"none\"")?;
    let config = profile.join("config.toml");
    fs::write(
        &config,
        "# preserve this comment\n[permissions]\ndefault_mode = \"ask\"\n",
    )?;
    let request = model("select-model")?;
    let original = plan(home, &request).await?;
    let approve = resume(home, &request, &original, None).await?;
    assert_eq!(
        resume(home, &request, &original, Some(&approve)).await?["state"],
        "verified"
    );
    let undo = args(&[
        "--step",
        "restore-selection",
        "--source-receipt",
        &value(&original, "receipt_id")?,
    ])?;
    let preview = plan(home, &undo).await?;
    assert_eq!(preview["review"]["restores_grants"], false);
    assert!(resume(home, &undo, &preview, Some(&approve)).await.is_err());
    let review = resume(home, &undo, &preview, None).await?;
    let backup = profile.join("config.toml.bak.1");
    let old = fs::read(&backup)?;
    fs::write(&backup, "[permissions]\ndefault_mode = \"full\"\n")?;
    assert!(resume(home, &undo, &preview, Some(&review)).await.is_err());
    fs::write(&backup, old)?;
    let result = resume(home, &undo, &preview, Some(&review)).await?;
    assert_eq!(result["evidence"], "selection_restored");
    let actual = fs::read_to_string(&config)?;
    assert!(actual.contains("# preserve this comment"));
    assert!(actual.contains("default_mode = \"ask\""));
    assert!(!actual.contains("default_provider"));
    assert!(!actual.contains("default_model"));
    assert_eq!(resume(home, &undo, &preview, None).await?["replayed"], true);
    assert_eq!(verify(home, &request, &original).await?["state"], "drift");
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[tokio::test]
async fn opted_in_local_status_uses_current_installation_and_never_repairs_drift() -> TestResult {
    use crate::setup_cmd::scheduled_health;
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("root");
    let request = args(&[])?;
    let preview = plan(&home, &request).await?;
    let receipt = value(&preview, "receipt_id")?.parse()?;
    assert!(scheduled_health(&home, "default", receipt).is_err());
    assert!(!home.exists());
    resume(&home, &request, &preview, None).await?;
    let site = Site::open(&home)?;
    let profile = site.profile_name.as_str();
    assert!(scheduled_health(&home, "other-profile", receipt).is_err());
    assert!(scheduled_health(&home, profile, ContentDigest::of(b"unknown")).is_err());
    let first = scheduled_health(&home, profile, receipt)?;
    assert!(
        first.local_configuration_valid && first.auth_file_private && first.local_storage_ready
    );
    assert!(!first.configured_model_available);
    let path = site.profile.join("config.toml");
    let invalid = "invalid = [\"private-config-canary\"\n";
    fs::write(&path, invalid)?;
    let changed = scheduled_health(&home, profile, receipt)?;
    assert_ne!(first.configuration_revision, changed.configuration_revision);
    assert!(!changed.local_configuration_valid);
    assert!(!serde_json::to_string(&changed)?.contains("private-config-canary"));
    assert_eq!(fs::read_to_string(path)?, invalid);
    let auth = home.join("auth.toml");
    fs::set_permissions(&auth, fs::Permissions::from_mode(0o644))?;
    assert!(!scheduled_health(&home, profile, receipt)?.auth_file_private);
    assert_eq!(fs::metadata(&auth)?.permissions().mode() & 0o777, 0o644);
    fs::write(home.join("installation_id"), "another_installation")?;
    assert!(scheduled_health(&home, profile, receipt).is_err());
    Ok(())
}

#[tokio::test]
async fn receipt_for_one_step_cannot_claim_an_unrelated_success_or_failure() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let request = args(&[])?;
    let preview = plan(&home, &request).await?;
    resume(&home, &request, &preview, None).await?;
    let path = home.join(DIR).join(value(&preview, "receipt_id")?);
    let initial: Value = serde_json::from_slice(&fs::read(&path)?)?;
    for (phase, evidence) in [
        ("verified", "model_listed"),
        ("verified", "setup_note_saved"),
        ("verified", "local_session_hello"),
        ("blocked", "endpoint_unavailable"),
        ("admitted", "invalid_response"),
    ] {
        let mut modified = initial.clone();
        modified["phase"] = json!(phase);
        modified["evidence"] = json!(evidence);
        if phase != "verified" {
            modified["installation"] = Value::Null;
        }
        let bytes = serde_json::to_vec(&modified)?;
        fs::write(&path, &bytes)?;
        assert!(verify(&home, &request, &preview).await.is_err());
        assert!(resume(&home, &request, &preview, None).await.is_err());
        assert_eq!(fs::read(&path)?, bytes);
    }
    Ok(())
}

#[test]
fn live_approval_is_specific_to_proof_plan_deadline_and_effect_kind() -> TestResult {
    let proof = ContentDigest::of(b"owner + grant + epoch + exact notebook");
    let id = ContentDigest::of(b"handoff");
    let check = digest(&("harw.setup.reconcile-handoff/v1", id, proof))?;
    let time = now();
    let first = challenge(id, Some(proof), time)?;
    assert_eq!(approved_effect(id, &first, true, time)?.0, Some(proof));
    assert!(approved_effect(id, &first, false, time).is_err());
    assert!(approved_effect(check, &first, true, time).is_err());
    let read = challenge(check, Some(proof), time)?;
    assert_eq!(approved_effect(check, &read, true, time)?.0, Some(proof));
    assert!(approved_effect(id, &read, true, time).is_err());
    let expired = challenge(id, Some(proof), time - APPROVAL_TTL - 1)?;
    assert!(approved_effect(id, &expired, true, 0).is_err());
    let other = ContentDigest::of(b"other enrollment");
    assert!(
        approved_effect(
            id,
            &first.replace(&proof.to_string(), &other.to_string()),
            true,
            time
        )
        .is_err()
    );
    Ok(())
}

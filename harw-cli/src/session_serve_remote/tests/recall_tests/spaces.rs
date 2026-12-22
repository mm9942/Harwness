//! Device-owned CLI turns with a real exact HTTP backend and no hosted
//! ingress, AuthHub daemon or hosted transcript writer in the fixture.

use super::*;

const PHONE: &str = "local-memory-owner";
const INSTANCE: &str = "recall-fixture-uia";
const REMEMBERED: &str = "My reference color is indigo.";
const QUESTION: &str = "Which color did I prefer?";

async fn command(
    home: &Path,
    mode: &str,
    id: Option<&str>,
    args: &[&str],
    body: &str,
    token: Option<&str>,
) -> TestResult<Value> {
    let home = home.to_owned();
    let mut argv = vec!["spaces", "--memory-mode", mode];
    if let Some(id) = id {
        argv.extend(["--mutation-id", id]);
    }
    argv.extend_from_slice(args);
    let argv: Vec<String> = argv.into_iter().map(str::to_owned).collect();
    let body = body.to_owned();
    let token = token.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let args = argv.iter().map(String::as_str).collect::<Vec<_>>();
        owner_recall::command(&home, PHONE, INSTANCE, &args, &body, token.as_deref())
    })
    .await?
}

async fn change(home: &Path, id: &str, args: &[&str], body: &str) -> TestResult<Value> {
    let preview = command(home, "local", Some(id), args, body, None).await?;
    assert_eq!(preview["state"], "preview");
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing local token")?;
    command(home, "local", Some(id), args, body, Some(token)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_api_requires_exact_review_and_suppresses_a_revoked_late_reply() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    private_dir(&home)?;
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    let mut mock = LoopbackModel::start().await?;
    write_model_profile(&home, &profile, mock.address)?;
    let gateway = wrapped_node("local-memory-gateway", 43)?;
    let phone = wrapped_node(PHONE, 44)?;
    let tenant = TenantId::try_from_str("local-memory-tenant")?;
    let device = DeviceId::try_from_str(PHONE)?;
    let remote = crate::session_serve_remote::remote_state_dir(&home)?;
    private_dir(&remote)?;
    enroll_devices(&remote, &tenant, &[(&phone, device, OWNER, 1)])?;
    let state = remote.join(STORE);
    private_dir(&state)?;
    private_dir(&state.join("catalog"))?;
    private_dir(&state.join("transcripts"))?;
    let (_, record) = publish_catalog(&home, &profile, &state, &gateway, &tenant)?;
    fixture_key(
        &remote.join(CONFIG_FILE),
        &serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;
    let expiry = Timestamp::now()
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    change(&home, "create", &["create", "--space", "notes"], "").await?;
    change(
        &home,
        "select",
        &[
            "select",
            "--read",
            "notes",
            "--write",
            "notes",
            "--expected-revision",
            "0",
        ],
        "",
    )
    .await?;
    change(
        &home,
        "write-access",
        &[
            "grant",
            "--right",
            "write",
            "--space",
            "notes",
            "--expires-at",
            &expiry,
        ],
        "",
    )
    .await?;
    change(
        &home,
        "write-marker",
        &[
            "write",
            "--space",
            "notes",
            "--fact",
            "color",
            "--expected-revision",
            "0",
        ],
        REMEMBERED,
    )
    .await?;
    change(
        &home,
        "read-access",
        &[
            "grant",
            "--right",
            "read",
            "--space",
            "notes",
            "--fact",
            "color",
            "--expires-at",
            &expiry,
        ],
        "",
    )
    .await?;
    let ask = [
        "ask",
        "--thread",
        "private-notes",
        "--records",
        "notes:color",
        "--provider-id",
        PROVIDER,
        "--model-id",
        MODEL,
        "--expires-at",
        &expiry,
        "--allow-api",
    ];
    assert!(
        command(&home, "private", Some("denied"), &ask, QUESTION, None)
            .await
            .is_err()
    );
    assert!(
        command(
            &home,
            "local",
            Some("denied"),
            &ask[..ask.len() - 1],
            QUESTION,
            None
        )
        .await
        .is_err()
    );
    let first = Some("first");
    let preview = command(&home, "local", first, &ask, QUESTION, None).await?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing local model preview")?;
    assert_eq!(preview["processor"]["provider"], PROVIDER);
    assert!(preview["persona_digest"].is_null());
    assert!(!preview.to_string().contains(REMEMBERED));
    assert!(
        command(&home, "local", first, &ask, "Altered question", Some(token))
            .await
            .is_err()
    );
    assert!(mock.requests.try_recv().is_err());
    let reply = command(&home, "local", first, &ask, QUESTION, Some(token)).await?;
    assert_eq!(reply["answer"], MODEL_REPLY);
    let wire = next_request(&mut mock.requests).await?;
    assert_eq!(wire["model"], MODEL);
    assert!(wire.get("tools").is_none());
    assert!(wire.to_string().contains(REMEMBERED));
    assert!(!wire.to_string().contains(PHONE));
    assert!(!wire.to_string().contains(INSTANCE));
    assert!(!wire.to_string().contains(persona::PERSONA_NAME));
    let replay = command(&home, "local", first, &ask, QUESTION, Some(token)).await?;
    assert_eq!(replay["state"], "replayed");
    assert_eq!(replay["sent_again"], false);
    assert!(mock.requests.try_recv().is_err());
    let read = ["show-turn", "--turn", "first"];
    assert_eq!(
        command(&home, "local", None, &read, "", None).await?["answer"],
        MODEL_REPLY
    );
    assert!(
        command(&home, "private", None, &read, "", None)
            .await
            .is_err()
    );

    let styled = [ask.as_slice(), &["--persona"]].concat();
    let id = Some("styled");
    let review = command(&home, "local", id, &styled, QUESTION, None).await?;
    assert!(review["persona_digest"].is_string());
    let consent = review["confirmation"]
        .as_str()
        .ok_or("missing persona approval")?;
    assert!(
        command(&home, "local", id, &ask, QUESTION, Some(consent))
            .await
            .is_err()
    );
    assert!(
        command(&home, "private", id, &styled, QUESTION, None)
            .await
            .is_err()
    );
    assert!(mock.requests.try_recv().is_err());
    command(&home, "local", id, &styled, QUESTION, Some(consent)).await?;
    let sent = next_request(&mut mock.requests).await?.to_string();
    assert!(sent.contains(persona::PERSONA_NAME));
    assert!(sent.contains("fixture persona delivery style"));
    assert!(!sent.contains("generic private job description"));
    assert!(!sent.contains(INSTANCE));
    let prior = [ask.as_slice(), &["--previous", "styled"]].concat();
    assert!(
        command(&home, "local", Some("reuse"), &prior, QUESTION, None)
            .await
            .is_err()
    );
    assert!(mock.requests.try_recv().is_err());

    let (release, hold) = oneshot::channel();
    *mock.reply_gate.lock().map_err(|_| "reply gate")? = Some(ModelReply::Paused(hold));
    let later = change(&home, "second", &ask, QUESTION);
    let revoke = async {
        let _sent = next_request(&mut mock.requests).await?;
        change(
            &home,
            "revoke",
            &[
                "revoke", "--right", "read", "--space", "notes", "--fact", "color",
            ],
            "",
        )
        .await?;
        release.send(()).map_err(|_| "release failed")?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (late, revoked) = tokio::join!(later, revoke);
    revoked?;
    assert!(late.is_err());
    assert!(
        command(&home, "local", None, &read, "", None)
            .await
            .is_err()
    );
    let history = command(
        &home,
        "local",
        None,
        &["history", "--thread", "private-notes"],
        "",
        None,
    )
    .await?;
    assert_eq!(history["turns"], json!([]));
    assert_eq!(fs::read_dir(state.join("transcripts"))?.count(), 0);
    for entry in fs::read_dir(&home)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("memory-spaces-")
        {
            let frame = fs::read(entry.path().join("state.v1"))?;
            for raw in [REMEMBERED, QUESTION, MODEL_REPLY] {
                assert!(
                    !frame
                        .windows(raw.len())
                        .any(|window| window == raw.as_bytes())
                );
            }
        }
    }
    Ok(())
}

//! Extends the real Client Onion submission fixture with local Owner consent.

use std::io::Write as _;

use clap::Parser as _;

use super::*;

pub(super) const PERSONA_NAME: &str = "fixture persona name";
const PERSONA_BODY: &str = "fixture persona self description";
const PERSONA_STYLE: &str = "fixture persona delivery style";
const EXCLUDED_DESCRIPTION: &str = "generic private job description";
pub(super) const PERSONA_REQUEST: &str = "/persona How would you describe yourself?";
pub(super) const REVISION_ONE_NAME: &str = "fixture updated Persona";

pub(super) fn write_projection(profile: &Path) -> TestResult {
    let mut definition = fs::OpenOptions::new()
        .append(true)
        .open(profile.join("agents/fixture-uia/definition.toml"))?;
    writeln!(
        definition,
        "name = {PERSONA_NAME:?}\ndescription = {EXCLUDED_DESCRIPTION:?}\n\n[persona.identity]\nself_description = {PERSONA_BODY:?}\n\n[persona.personality]\ncommunication_style = {PERSONA_STYLE:?}"
    )?;
    Ok(())
}

/// The CLI's real local coordinator lookup uses an isolated AuthHub UDS.
/// The test server serves a public key only and cannot authorize a turn.
pub(super) fn owner_socket(home: &Path, gateway: &TestNode) -> TestResult<AbortModelOnDrop> {
    let socket = home.join("fixture-auth.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    let expected = format!(
        "/v1/keys/{}/{}/public",
        crate::session_listener::NODE_IDENTITY_NAMESPACE,
        gateway.id
    );
    let public = Bytes::from(gateway.identity.public_key.clone());
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let expected = expected.clone();
            let public = public.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |request: Request<Incoming>| {
                    let authorized =
                        request.method() == http::Method::GET && request.uri().path() == expected;
                    let body = if authorized {
                        public.clone()
                    } else {
                        Bytes::new()
                    };
                    async move {
                        Response::builder()
                            .status(if authorized { 200 } else { 404 })
                            .header("content-type", "application/octet-stream")
                            .body(Full::new(body))
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    fs::write(
        home.join("config.toml"),
        format!(
            "[session_listener]\nenabled = true\nonion = true\nonion_only = true\nnode_id = {:?}\n\n[infrastructure]\nauth_socket = {:?}\n",
            gateway.id.as_str(),
            socket.to_str().ok_or("test socket path is not UTF-8")?,
        ),
    )?;
    Ok(AbortModelOnDrop(task))
}

pub(super) async fn owner_cli(home: &Path, device: &NodeId, action: &[&str]) -> TestResult<Value> {
    let args = [
        "harw",
        "--home",
        home.to_str().ok_or("test home path is not UTF-8")?,
        "uia",
        "persona",
        "--device",
        device.as_str(),
    ];
    let argv: Vec<String> = args
        .into_iter()
        .chain(action.iter().copied())
        .map(str::to_owned)
        .collect();
    // Parse the full CLI on the blocking pool too. Building its entire
    // command tree on top of the nested Tor futures overflows a debug test.
    tokio::task::spawn_blocking(move || -> TestResult<Value> {
        let cli = crate::cli::Cli::try_parse_from(argv)?;
        let Some(crate::cli::Command::Uia {
            action: crate::cli::UiaAction::Persona(args),
        }) = cli.command
        else {
            return Err("test command did not resolve to owner Persona consent".into());
        };
        Ok(crate::personal_uia_memory::run_persona_json(
            &cli.global,
            args,
        )?)
    })
    .await?
}

mod restore;

fn grant_args(deadline: &str) -> [&str; 4] {
    [
        "grant",
        "--expires-at",
        deadline,
        "--allow-canonical-readership",
    ]
}

fn with_confirmation<'a>(action: &[&'a str], preview: &'a Value) -> TestResult<Vec<&'a str>> {
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing Persona confirmation")?;
    Ok([action, &["--confirm", token]].concat())
}

pub(super) async fn renew_after_restore(
    home: &Path,
    device: &NodeId,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    connection: &mut AssistantConversationConnection,
    requests: &mut mpsc::Receiver<Value>,
    cancel: &ConnectCancellation,
) -> TestResult {
    let deadline = Timestamp::now()
        .checked_add(SignedDuration::from_secs(300))?
        .to_string();
    let grant = grant_args(&deadline);
    let preview = owner_cli(home, device, &grant).await?;
    assert_eq!(preview["persona_revision"], 2);
    assert_eq!(preview["projection"]["name"], PERSONA_NAME);
    let applied = owner_cli(home, device, &with_confirmation(&grant, &preview)?).await?;
    assert_eq!(applied["state"], "applied");
    assert!(matches!(
        submit(connection, instance, revision, PERSONA_REQUEST, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    let payload = next_request(requests).await?;
    assert_original_projection(&payload)?;

    // The corrected fact survived the restart. Both device grants must
    // authorize this exact message before the same request can carry both.
    let combined = correction::combined_request();
    assert!(matches!(
        submit(connection, instance, revision, &combined, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    let payload = next_request(requests).await?;
    assert_original_projection(&payload)?;
    correction::assert_corrected_projection(&payload)?;

    // Reapply the same historical fields. The revision-2 consent is still
    // unexpired, with identical data and route, but cannot cover revision 3.
    let restore = ["restore", "--revision", "0"];
    let review = owner_cli(home, device, &restore).await?;
    assert_eq!(review["previous"], preview["projection"]);
    assert_eq!(review["previous"], review["proposed"]);
    let restored = owner_cli(home, device, &with_confirmation(&restore, &review)?).await?;
    assert_eq!(restored["persona_revision"], 3);
    for text in [PERSONA_REQUEST, combined.as_str()] {
        assert!(matches!(
            submit(connection, instance, revision, text, cancel).await?,
            AssistantSubmitOutcome::RefreshRequired
        ));
    }
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

pub(super) fn assert_original_projection(payload: &Value) -> TestResult {
    let messages = payload["messages"]
        .as_array()
        .ok_or("provider messages missing")?;
    let data = messages
        .iter()
        .find(|msg| msg["content"].to_string().contains(PERSONA_BODY))
        .ok_or("explicit Persona text missing from provider data")?;
    assert_eq!(data["role"], "user");
    let text = data["content"].to_string();
    assert!(text.contains("personal.persona") && text.contains("trust=Data"));
    assert!(text.contains(PERSONA_NAME) && text.contains(PERSONA_STYLE));
    assert!(!payload.to_string().contains(EXCLUDED_DESCRIPTION));
    assert!(!text.contains(REVISION_ONE_NAME));
    Ok(())
}

pub(super) struct AdmissionFixture<'a> {
    pub(super) root: &'a Path,
    pub(super) owner_device: &'a NodeId,
    pub(super) instance: &'a AssistantInstanceRef,
    pub(super) revision: NonZeroU64,
    pub(super) authorized: &'a mut AssistantConversationConnection,
    pub(super) other_device: &'a mut AssistantConversationConnection,
    pub(super) requests: &'a mut mpsc::Receiver<Value>,
    pub(super) cancel: &'a ConnectCancellation,
}

pub(super) async fn exercise_admission(fixture: AdmissionFixture<'_>) -> TestResult {
    let AdmissionFixture {
        root,
        owner_device,
        instance,
        revision,
        authorized,
        other_device,
        requests,
        cancel,
    } = fixture;
    let home = root.join("home");
    let deadline = Timestamp::now()
        .checked_add(SignedDuration::from_secs(300))?
        .to_string();
    assert!(
        owner_cli(&home, owner_device, &["grant", "--expires-at", &deadline])
            .await
            .is_err()
    );
    let preview = owner_cli(
        &home,
        owner_device,
        &[
            "grant",
            "--expires-at",
            &deadline,
            "--allow-canonical-readership",
        ],
    )
    .await?;
    assert_eq!(
        preview["projection"],
        json!({
            "name": PERSONA_NAME, "self_description": PERSONA_BODY, "communication_style": PERSONA_STYLE,
        })
    );
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["model_route"]["model"], MODEL);
    assert!(matches!(
        submit(authorized, instance, revision, PERSONA_REQUEST, cancel).await?,
        AssistantSubmitOutcome::RefreshRequired
    ));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    let token = preview["confirmation"]
        .as_str()
        .ok_or("test approval confirmation missing")?;
    let applied = owner_cli(
        &home,
        owner_device,
        &[
            "grant",
            "--expires-at",
            &deadline,
            "--allow-canonical-readership",
            "--confirm",
            token,
        ],
    )
    .await?;
    assert_eq!(applied["state"], "applied");
    assert!(matches!(
        submit(authorized, instance, revision, "Ordinary question", cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    assert!(
        !next_request(requests)
            .await?
            .to_string()
            .contains(PERSONA_BODY)
    );
    assert!(matches!(
        submit(other_device, instance, revision, PERSONA_REQUEST, cancel).await?,
        AssistantSubmitOutcome::RefreshRequired
    ));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    assert!(matches!(
        submit(authorized, instance, revision, PERSONA_REQUEST, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    let payload = next_request(requests).await?;
    assert_original_projection(&payload)?;
    assert!(!payload.to_string().contains("personal.recall"));

    // Persona alone is approved. The selected correction fact does not
    // exist yet, so the combined request cannot fall back to Persona alone.
    let combined = correction::combined_request();
    assert!(matches!(
        submit(authorized, instance, revision, &combined, cancel).await?,
        AssistantSubmitOutcome::RefreshRequired
    ));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    let revoke = owner_cli(&home, owner_device, &["revoke"]).await?;
    let token = revoke["confirmation"]
        .as_str()
        .ok_or("test revoke confirmation missing")?;
    let applied = owner_cli(&home, owner_device, &["revoke", "--confirm", token]).await?;
    assert_eq!(applied["state"], "applied");
    assert!(matches!(
        submit(authorized, instance, revision, PERSONA_REQUEST, cancel).await?,
        AssistantSubmitOutcome::RefreshRequired
    ));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    let path = root.join("persona-edit.json");
    fs::write(
        &path,
        serde_json::to_vec(&json!({"name": {"set": REVISION_ONE_NAME}}))?,
    )?;
    let patch = path.to_str().ok_or("test patch path is not UTF-8")?;
    let edit = ["edit", "--patch", patch, "--allow-discover-readership"];
    let pending = owner_cli(&home, owner_device, &edit).await?;
    let confirmation = pending["confirmation"]
        .as_str()
        .ok_or("test edit token missing")?;
    assert!(
        owner_cli(
            &home,
            owner_device,
            &["edit", "--patch", patch, "--confirm", confirmation]
        )
        .await
        .is_err()
    );
    let confirmed = [edit.as_slice(), &["--confirm", confirmation]].concat();
    let written = owner_cli(&home, owner_device, &confirmed).await?;
    assert_eq!(written["persona_revision"], 1);
    assert!(owner_cli(&home, owner_device, &confirmed).await.is_err());

    let disclosure = owner_cli(
        &home,
        owner_device,
        &[
            "grant",
            "--expires-at",
            &deadline,
            "--allow-canonical-readership",
        ],
    )
    .await?;
    assert_eq!(disclosure["persona_revision"], 1);
    assert_eq!(disclosure["projection"]["name"], REVISION_ONE_NAME);
    let token = disclosure["confirmation"]
        .as_str()
        .ok_or("test approval confirmation missing")?;
    owner_cli(
        &home,
        owner_device,
        &[
            "grant",
            "--expires-at",
            &deadline,
            "--allow-canonical-readership",
            "--confirm",
            token,
        ],
    )
    .await?;
    assert!(matches!(
        submit(authorized, instance, revision, PERSONA_REQUEST, cancel).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    let renamed = next_request(requests).await?.to_string();
    assert!(renamed.contains(REVISION_ONE_NAME));
    assert!(!renamed.contains(PERSONA_NAME));
    assert_stale_processor_declines(
        &home,
        authorized,
        instance,
        revision,
        PERSONA_REQUEST,
        cancel,
        requests,
    )
    .await?;
    Ok(())
}

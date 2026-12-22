use std::{fs, path::Path};

use clap::Parser;
use harw_core::EchoModelProvider;
use harw_protocol::{
    SessionFrame, StreamProfile, TurnEvent, TurnItem,
    session_wire::{
        AttachParams, ClientCaps, CreateParams, HelloParams, SESSION_WIRE_MINOR, SubmitParams,
        SubmitResult, features,
    },
};

use super::*;
use crate::{
    cli::{Cli, Command},
    test_support::{TestError, TestResult, ctx},
};

#[test]
fn explicit_local_entry_never_resolves_a_socket_or_a_remote_host() -> TestResult {
    let args = Cli::try_parse_from(["harw", "attach", "--in-process", "abc"])
        .map_err(ctx("in-process arguments"))?;
    let Some(Command::Attach(args)) = args.command else {
        return Err(TestError::Missing("explicit in-process command"));
    };
    assert!(args.in_process);
    assert_eq!(args.session.as_deref(), Some("abc"));
    assert!(crate::attach_cmd::resolve_target(&args).is_err());
    for destination in ["--host", "--socket", "--rollover-recover"] {
        assert!(
            Cli::try_parse_from(["harw", "attach", "--in-process", destination, "value"]).is_err()
        );
    }
    assert!(
        Cli::try_parse_from(["harw", "attach", "--in-process", "--rollover-preflight"]).is_err()
    );
    Ok(())
}

fn prepare(base: &Path) -> TestResult<(PathBuf, PathBuf)> {
    let home = base.join("home");
    let project = base.join("project");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))
        .map_err(ctx("profile"))?;
    let agent = profile.join("agents").join("fixture-uia");
    fs::create_dir_all(&agent).map_err(ctx("agent directory"))?;
    fs::create_dir(&project).map_err(ctx("workspace"))?;
    fs::write(agent.join("definition.toml"),
        "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.fixture-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n"
    ).map_err(ctx("fixture assistant"))?;
    fs::write(
        profile.join("config.toml"),
        "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n",
    )
    .map_err(ctx("fixture config"))?;
    Ok((home, project))
}

fn source(home: &Path, project: &Path) -> TestResult<Arc<Source>> {
    let pin = Arc::new(Pin::acquire(home, project).map_err(ctx("private owner directory"))?);
    Ok(Arc::new(
        Source::open(pin, Arc::new(EchoModelProvider::new("local answer")))
            .map_err(ctx("desktop host"))?,
    ))
}

#[test]
fn custody_denies_parallel_owner_and_replaced_lock_or_workspace() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("isolated test"))?;
    let (home, project) = prepare(temp.path())?;
    let pin = Pin::acquire(&home, &project).map_err(ctx("first lease"))?;
    assert!(
        matches!(Pin::acquire(&home,&project),Err(err) if err.kind() == std::io::ErrorKind::WouldBlock)
    );
    let state = pin.state.clone();
    let other = temp.path().join("other");
    fs::create_dir(&other).map_err(ctx("other workspace"))?;
    let sibling = Pin::acquire(&home, &other).map_err(ctx("sibling lease"))?;
    assert_ne!(sibling.state, state);
    fs::rename(&other, temp.path().join("old")).map_err(ctx("move sibling"))?;
    fs::create_dir(&other).map_err(ctx("replacement workspace"))?;
    assert!(sibling.current().is_err());
    fs::rename(state.join(".owner.lock"), state.join("old")).map_err(ctx("move lock"))?;
    std::os::unix::fs::symlink("old", state.join(".owner.lock")).map_err(ctx("replace lock"))?;
    assert!(pin.current().is_err());
    assert!(Pin::acquire(&home, &project).is_err());
    Ok(())
}

#[tokio::test]
async fn stale_owner_cannot_read_or_change_a_previously_attached_session() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("isolated test"))?;
    let (home, project) = prepare(temp.path())?;
    let source = source(&home, &project)?;
    let line = line::Line::open(source.clone())
        .await
        .map_err(ctx("line mode"))?;
    fs::rename(&project, temp.path().join("moved")).map_err(ctx("move workspace"))?;
    assert!(matches!(line.list().await, Err(PortError::Revoked)));
    assert!(matches!(
        line.create(CreateParams::default()).await,
        Err(PortError::Revoked)
    ));
    assert!(matches!(source.connect().await, Err(PortError::Revoked)));
    assert!(source.receipts().is_err());
    source.host.shutdown();
    Ok(())
}

#[test]
fn line_to_fullscreen_reopen_preserves_transcript_and_uncertain_receipt_without_resubmit()
-> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("isolated test"))?;
    let (home, project) = prepare(temp.path())?;
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(ctx("local runtime"))
    };
    let first = source(&home, &project)?;
    let state = first.pin.state.clone();
    let session = runtime()?.block_on(async {
        let line = line::Line::open(first.clone())
            .await
            .map_err(ctx("line mode"))?;
        let session = line
            .create(CreateParams::default())
            .await
            .map_err(ctx("create"))?
            .session_id;
        let (ack, mut frames) = line
            .attach(AttachParams {
                session_id: session.clone(),
                from: None,
                profile: StreamProfile::Full,
                tail_items: 30,
            })
            .await
            .map_err(ctx("attach"))?;
        let result = line
            .submit(SubmitParams {
                session_id: session.clone(),
                text: "durable local question".into(),
                expect_head: ack.head,
                client_msg_id: "local-test-v1".into(),
                force: false,
                images: Vec::new(),
                files: Vec::new(),
                rewind_before: None,
            })
            .await
            .map_err(ctx("submit"))?;
        assert!(matches!(result, SubmitResult::Accepted { .. }));
        tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(frame) = frames.next().await.map_err(ctx("turn event"))? {
                if matches!(
                    frame.frame,
                    SessionFrame::Turn(TurnEvent::TurnCompleted { .. })
                ) {
                    return Ok(());
                }
            }
            Err(TestError::Missing("completed owner turn"))
        })
        .await
        .map_err(ctx("turn completed"))??;
        assert!(first.receipts().map_err(ctx("settled journal"))?.is_empty());
        drop(
            first
                .begin_mutation("uncertain", "Submit", Some(session.as_str()))
                .map_err(ctx("pending journal"))?,
        );
        assert!(matches!(
            line.create(CreateParams::default()).await,
            Err(PortError::Busy(_))
        ));
        first.host.shutdown();
        Ok::<_, TestError>(session)
    })?;
    drop(first);
    let second = source(&home, &project)?;
    assert_eq!(second.pin.state, state);
    runtime()?.block_on(async {
        let port = second.connect().await.map_err(ctx("fullscreen source"))?;
        let ack = port.hello(HelloParams {
            client_label:"local fixture".into(),wire_minor:SESSION_WIRE_MINOR,
            features:harw_tui::hosted::chat_features(),requested_caps:None,
        }).await.map_err(ctx("fullscreen hello"))?;
        assert_eq!(ack.granted,ClientCaps::OPERATE);
        assert!(ack.features.iter().any(|entry| entry == features::HISTORY));
        assert_eq!(port.list().await.map_err(ctx("session inventory"))?.len(),1);
        let (_,mut frames) = port.attach(AttachParams {
            session_id:session.clone(),from:None,profile:StreamProfile::Full,tail_items:30,
        }).await.map_err(ctx("reopen transcript"))?;
        tokio::time::timeout(Duration::from_secs(10),async {
            while let Some(frame) = frames.next().await.map_err(ctx("stored frame"))? {
                if let SessionFrame::Turn(TurnEvent::ItemAdded{item: TurnItem::UserMessage(user),..}) = frame.frame {
                    assert!(user.content.iter().any(|part| matches!(
                        part,harw_protocol::items::ContentPart::Text{text} if text=="durable local question"
                    )));
                    return Ok(());
                }
            }
            Err(TestError::Missing("stored user message"))
        }).await.map_err(ctx("history replay"))??;
        let labels = second.receipts().map_err(ctx("read pending journal"))?;
        assert_eq!(labels.len(),1);
        assert!(labels.iter().any(|line| line.contains("uncertain") && !line.contains("durable local question")));
        assert!(second.review("unknown").is_err());
        second.review("uncertain").map_err(ctx("exact review"))?;
        assert!(second.receipts().map_err(ctx("reviewed journal"))?.is_empty());
        second.host.shutdown();
        Ok(())
    })
}

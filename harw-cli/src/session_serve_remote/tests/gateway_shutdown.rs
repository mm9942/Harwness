//! A remote-only gateway has no Unix daemon to drain its chat host.

use super::*;
use harw_core::{ModelFuture, ModelRequest, ModelResponse};
use harw_protocol::session_wire::{AttachParams, CreateParams, SubmitParams, SubmitResult};
use harw_types::cancel::CancelToken;
use tokio::sync::mpsc;
use tokio::time::timeout;

struct WaitingModel(mpsc::UnboundedSender<CancelToken>);

impl ModelProvider for WaitingModel {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        let Some(token) = request.cancel else {
            return Box::pin(async { Ok(ModelResponse::text("done")) });
        };
        let _ = self.0.send(token);
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn gateway_stop_cancels_an_active_remote_turn_without_a_shared_socket() -> TestResult {
    let temp = tempfile::tempdir()?;
    write_fixture_uia(temp.path())?;
    let mut config = injected_config(temp.path());
    config.tier = PermissionTier::Operator;
    let gateway = node("gateway", 1)?;
    let phone = node("phone", 2)?;
    enroll(&config, &phone, &TenantId::try_from_str("tenant-test")?)?;
    let (started, mut turns) = mpsc::unbounded_channel();
    let ingress = start_remote(
        &config,
        Arc::new(WaitingModel(started)),
        gateway.local.clone(),
        Arc::new(pinned(&phone.identity)?),
        TcpListener::bind("127.0.0.1:0").await?,
    )
    .await?;
    let host = ingress.host.clone();
    let phone = dial(ingress.addr().ok_or("no listener")?, &gateway, &phone).await?;
    let session_id = phone.create(CreateParams::default()).await?.session_id;
    let (ack, frames) = phone
        .attach(AttachParams {
            session_id: session_id.clone(),
            from: None,
            profile: Default::default(),
            tail_items: 50,
        })
        .await?;
    let result = phone
        .submit(SubmitParams {
            session_id,
            text: "wait for shutdown".into(),
            expect_head: ack.head,
            client_msg_id: "shutdown-turn".into(),
            force: false,
            images: Vec::new(),
            files: Vec::new(),
            rewind_before: None,
        })
        .await?;
    assert!(
        matches!(result, SubmitResult::Accepted { .. }),
        "{result:?}"
    );
    let token = timeout(Duration::from_secs(30), turns.recv())
        .await?
        .ok_or("model stopped before receiving the turn")?;
    assert!(!token.is_cancelled());

    ingress.shutdown_gateway().await;
    assert!(host.is_draining());
    timeout(Duration::from_secs(30), token.cancelled()).await?;
    drop((phone, frames));
    Ok(())
}

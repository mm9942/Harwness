use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use harw_session_host::driver::{
    CancelSignal, DriverFuture, EventSink, ExecutionAdmission, Setting, TurnDriver, TurnInput,
    TurnOutcome,
};
use harw_types::SessionId;

use super::*;
use crate::session_serve::{SessionServeConfig, start_with_driver};

#[derive(Default)]
struct Driver(AtomicUsize);

impl Driver {
    fn called<T: Send + 'static>(&self, result: T) -> DriverFuture<'_, T> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(result) })
    }
}

impl TurnDriver for Driver {
    fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
        self.called(())
    }
    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        self.called(())
    }
    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        self.called(TurnOutcome::Completed)
    }
    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        self.called(TurnOutcome::Completed)
    }
    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        self.called(())
    }
    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn local_readiness_needs_an_actual_hello_and_never_touches_a_turn()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().canonicalize()?;
    let config = SessionServeConfig::for_profile(&profile, &profile, &profile, None, None);
    assert!(socket_identity(&config.socket)?.is_none());
    let driver = Arc::new(Driver::default());
    let ingress = start_with_driver(&config, driver.clone()).await?;
    let socket = ingress.socket().to_path_buf();
    assert!(socket_identity(&socket)?.is_some());
    assert!(hello(socket.clone()).await == Evidence::LocalSessionHello);
    ingress.shutdown().await;
    assert_eq!(driver.0.load(Ordering::SeqCst), 0);
    assert!(socket_identity(&socket)?.is_none());
    assert!(hello(socket).await == Evidence::EndpointUnavailable);
    Ok(())
}

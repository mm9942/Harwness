//! The line client has no fullscreen driver. Keep the same pre-dispatch
//! journal and recheck the selected profile on calls and frame delivery.

use std::sync::Arc;

use harw_protocol::{
    FrameEnvelope, FrameSource, PortError, PortFuture, SessionPort,
    session_wire::{
        ApprovalRespondParams, AttachAck, AttachParams, CreateParams, FileBeginParams,
        FileChunkParams, FileFinishParams, FileReadParams, FileReadResult, FileUploadState,
        HelloAck, HelloParams, HistoryParams, InterruptParams, MediaGetParams, MediaGetResult,
        RespondResult, SESSION_WIRE_MINOR, SessionFileRef, SessionSummary, SetEffortParams,
        SetModeParams, SetModelParams, SubmitParams, SubmitResult,
    },
};
use harw_tui::hosted::HostedConnector;
use harw_types::SessionId;

use super::Source;

pub(super) async fn run(source: Arc<Source>, requested: Option<&str>) -> Result<(), String> {
    let port = Arc::new(
        Line::open(source)
            .await
            .map_err(|error| error.to_string())?,
    );
    let session = match requested {
        Some(query) => Some(
            harw_tui::attach::resolve_session(port.as_ref(), query)
                .await
                .map_err(|error| error.to_string())?,
        ),
        None => None,
    };
    harw_tui::attach::run_attach(port, session)
        .await
        .map_err(|error| error.to_string())
}

pub(super) struct Line {
    source: Arc<Source>,
    port: Arc<dyn SessionPort>,
    /// The one `session.hello` of this connection; the host refuses a second.
    ack: HelloAck,
}

impl Line {
    pub(super) async fn open(source: Arc<Source>) -> Result<Self, PortError> {
        let port = source.connect().await?;
        source.verify()?;
        let ack = port
            .hello(HelloParams {
                client_label: "harw attach (local)".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: harw_tui::hosted::chat_features(),
                requested_caps: None,
            })
            .await?;
        source.verify()?;
        if !ack.granted.observe {
            return Err(PortError::Revoked);
        }
        Ok(Self { source, port, ack })
    }

    fn read<'a, T: Send + 'a>(
        &'a self,
        call: impl FnOnce(&'a dyn SessionPort) -> PortFuture<'a, T> + Send + 'a,
    ) -> PortFuture<'a, T> {
        Box::pin(async move {
            self.source.verify()?;
            let result = call(self.port.as_ref()).await;
            self.source.verify()?;
            result
        })
    }

    fn change<'a, T: Send + 'a>(
        &'a self,
        operation: &'static str,
        session: Option<SessionId>,
        id: Option<String>,
        call: impl FnOnce(&'a dyn SessionPort) -> PortFuture<'a, T> + Send + 'a,
    ) -> PortFuture<'a, T> {
        Box::pin(async move {
            let id = id.unwrap_or_else(|| SessionId::new().as_str().to_owned());
            let receipt = self.source.begin_mutation(
                &id,
                operation,
                session.as_ref().map(SessionId::as_str),
            )?;
            let value = self.read(call).await?;
            receipt.settled()?;
            Ok(value)
        })
    }
}

struct Frames {
    source: Arc<Source>,
    frames: Box<dyn FrameSource>,
}

impl FrameSource for Frames {
    fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
        Box::pin(async move {
            self.source.verify()?;
            let result = self.frames.next().await;
            self.source.verify()?;
            result
        })
    }
}

impl SessionPort for Line {
    fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        let ack = self.ack.clone();
        self.read(move |_| Box::pin(async move { Ok(ack) }))
    }
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        self.read(move |port| port.list())
    }
    fn create(&self, p: CreateParams) -> PortFuture<'_, SessionSummary> {
        self.change("Create", None, None, move |port| port.create(p))
    }
    fn attach(&self, p: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
        Box::pin(async move {
            let (ack, frames) = self.read(move |port| port.attach(p)).await?;
            let frames: Box<dyn FrameSource> = Box::new(Frames {
                source: self.source.clone(),
                frames,
            });
            Ok((ack, frames))
        })
    }
    fn detach(&self, session: SessionId) -> PortFuture<'_, ()> {
        self.port.detach(session)
    }
    fn history(&self, p: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
        self.read(move |port| port.history(p))
    }
    fn submit(&self, p: SubmitParams) -> PortFuture<'_, SubmitResult> {
        self.change(
            "Submit",
            Some(p.session_id.clone()),
            Some(p.client_msg_id.clone()),
            move |port| port.submit(p),
        )
    }
    fn interrupt(&self, p: InterruptParams) -> PortFuture<'_, ()> {
        self.change("Interrupt", Some(p.session_id.clone()), None, move |port| {
            port.interrupt(p)
        })
    }
    fn resume(&self, session: SessionId) -> PortFuture<'_, ()> {
        self.change("Resume", Some(session.clone()), None, move |port| {
            port.resume(session)
        })
    }
    fn close(&self, session: SessionId) -> PortFuture<'_, ()> {
        self.change("Close", Some(session.clone()), None, move |port| {
            port.close(session)
        })
    }
    // Staging is idempotent and reads change nothing: no receipt.
    fn file_begin(&self, p: FileBeginParams) -> PortFuture<'_, FileUploadState> {
        self.read(move |port| port.file_begin(p))
    }
    fn file_chunk(&self, p: FileChunkParams) -> PortFuture<'_, FileUploadState> {
        self.read(move |port| port.file_chunk(p))
    }
    fn file_finish(&self, p: FileFinishParams) -> PortFuture<'_, SessionFileRef> {
        self.read(move |port| port.file_finish(p))
    }
    fn file_read(&self, p: FileReadParams) -> PortFuture<'_, FileReadResult> {
        self.read(move |port| port.file_read(p))
    }
    fn media_get(&self, p: MediaGetParams) -> PortFuture<'_, MediaGetResult> {
        self.read(move |port| port.media_get(p))
    }
    fn respond(&self, p: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
        self.change("Approval", None, None, move |port| port.respond(p))
    }
    fn set_model(&self, p: SetModelParams) -> PortFuture<'_, ()> {
        self.change("Model", Some(p.session_id.clone()), None, move |port| {
            port.set_model(p)
        })
    }
    fn set_mode(&self, p: SetModeParams) -> PortFuture<'_, ()> {
        self.change("Mode", Some(p.session_id.clone()), None, move |port| {
            port.set_mode(p)
        })
    }
    fn set_effort(&self, p: SetEffortParams) -> PortFuture<'_, ()> {
        self.change("Effort", Some(p.session_id.clone()), None, move |port| {
            port.set_effort(p)
        })
    }
}

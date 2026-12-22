//! The line client has no fullscreen driver. Keep the same pre-dispatch
//! journal and recheck the selected profile on calls and frame delivery.

use std::sync::Arc;

use harw_protocol::{
    FrameEnvelope, FrameSource, PortError, PortFuture, SessionPort,
    project_memory::{
        ProjectCreateParams, ProjectCreateResult, ProjectMemoryChange, ProjectMemoryDeleteParams,
        ProjectMemoryRelinkParams, ProjectMemorySourcesResult, ProjectMemoryTarget,
        ProjectMemoryUpdateParams, ProjectMemoryView,
    },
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
        self.change_if(operation, session, id, |_| true, call)
    }

    /// Like [`Self::change`], for an answer that can itself be uncertain. The
    /// receipt stays open unless `definite` accepts the answer.
    fn change_if<'a, T: Send + 'a>(
        &'a self,
        operation: &'static str,
        session: Option<SessionId>,
        id: Option<String>,
        definite: impl FnOnce(&T) -> bool + Send + 'a,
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
            if definite(&value) {
                receipt.settled()?;
            }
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
    fn project_memory(&self, p: ProjectMemoryTarget) -> PortFuture<'_, ProjectMemoryView> {
        self.read(move |port| port.project_memory(p))
    }
    fn project_memory_sources(
        &self,
        p: ProjectMemoryTarget,
    ) -> PortFuture<'_, ProjectMemorySourcesResult> {
        self.read(move |port| port.project_memory_sources(p))
    }
    fn project_create(&self, p: ProjectCreateParams) -> PortFuture<'_, ProjectCreateResult> {
        self.change_if(
            "Project create",
            None,
            Some(p.request_id.clone()),
            |result| !matches!(result, ProjectCreateResult::Unknown),
            move |port| port.project_create(p),
        )
    }
    fn project_memory_update(
        &self,
        p: ProjectMemoryUpdateParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        self.change_if(
            "Project memory update",
            None,
            None,
            |result| !matches!(result, ProjectMemoryChange::Unknown),
            move |port| port.project_memory_update(p),
        )
    }
    fn project_memory_relink(
        &self,
        p: ProjectMemoryRelinkParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        self.change_if(
            "Project relink",
            None,
            None,
            |result| !matches!(result, ProjectMemoryChange::Unknown),
            move |port| port.project_memory_relink(p),
        )
    }
    fn project_memory_delete(
        &self,
        p: ProjectMemoryDeleteParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        self.change_if(
            "Project memory delete",
            None,
            None,
            |result| !matches!(result, ProjectMemoryChange::Unknown),
            move |port| port.project_memory_delete(p),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use harw_core::EchoModelProvider;
    use harw_protocol::project_memory::{
        ProjectCreateRefusal, ProjectFolderDecision, ProjectId, ProjectMemoryChoice,
    };

    use super::super::Pin;
    use super::*;
    use crate::test_support::{TestResult, ctx};

    /// Answers every project change with one fixed outcome.
    struct Fixed {
        ack: HelloAck,
        uncertain: bool,
    }

    macro_rules! refused {
        ($($name:ident: $params:ty => $out:ty),* $(,)?) => {
            $(fn $name(&self, _: $params) -> PortFuture<'_, $out> {
                Box::pin(async { Err(PortError::NotFound) })
            })*
        };
    }

    impl SessionPort for Fixed {
        fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
            let ack = self.ack.clone();
            Box::pin(async move { Ok(ack) })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn project_create(&self, _: ProjectCreateParams) -> PortFuture<'_, ProjectCreateResult> {
            let result = if self.uncertain {
                ProjectCreateResult::Unknown
            } else {
                ProjectCreateResult::Refused {
                    reason: ProjectCreateRefusal::Unavailable,
                    existing: None,
                }
            };
            Box::pin(async move { Ok(result) })
        }
        fn project_memory_relink(
            &self,
            _: ProjectMemoryRelinkParams,
        ) -> PortFuture<'_, ProjectMemoryChange> {
            let result = if self.uncertain {
                ProjectMemoryChange::Unknown
            } else {
                ProjectMemoryChange::Conflict { revision: 9 }
            };
            Box::pin(async move { Ok(result) })
        }
        refused! {
            create: CreateParams => SessionSummary,
            attach: AttachParams => (AttachAck, Box<dyn FrameSource>),
            detach: SessionId => (),
            history: HistoryParams => Vec<FrameEnvelope>,
            submit: SubmitParams => SubmitResult,
            interrupt: InterruptParams => (),
            resume: SessionId => (),
            close: SessionId => (),
            respond: ApprovalRespondParams => RespondResult,
            set_model: SetModelParams => (),
            set_mode: SetModeParams => (),
            set_effort: SetEffortParams => (),
        }
    }

    fn source(base: &Path) -> TestResult<Arc<Source>> {
        let home = base.join("home");
        let project = base.join("project");
        let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))
            .map_err(ctx("profile"))?;
        let agent = profile.join("agents").join("fixture-uia");
        fs::create_dir_all(&agent).map_err(ctx("agent directory"))?;
        fs::create_dir(&project).map_err(ctx("workspace"))?;
        fs::write(
            agent.join("definition.toml"),
            "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.fixture-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n",
        )
        .map_err(ctx("fixture assistant"))?;
        fs::write(
            profile.join("config.toml"),
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n",
        )
        .map_err(ctx("fixture config"))?;
        let pin = Arc::new(Pin::acquire(&home, &project).map_err(ctx("owner directory"))?);
        Ok(Arc::new(
            Source::open(pin, Arc::new(EchoModelProvider::new("local answer")))
                .map_err(ctx("desktop host"))?,
        ))
    }

    #[tokio::test]
    async fn only_an_uncertain_project_change_leaves_its_receipt_open() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("isolated test"))?;
        let source = source(temp.path())?;
        let ack = Line::open(source.clone())
            .await
            .map_err(ctx("line mode"))?
            .ack;
        let line = |uncertain| Line {
            source: source.clone(),
            port: Arc::new(Fixed {
                ack: ack.clone(),
                uncertain,
            }),
            ack: ack.clone(),
        };
        let create = || ProjectCreateParams {
            request_id: "create-1".into(),
            name: "Notes".into(),
            memory: ProjectMemoryChoice::Normal,
            read_general: false,
            read_projects: false,
            released: false,
            instance_id: None,
            confirmation: None,
        };
        let relink = || {
            Ok::<_, PortError>(ProjectMemoryRelinkParams {
                project_key: "notes".into(),
                project_id: ProjectId::parse(&"a1".repeat(16))?,
                expected_revision: 3,
                decision: ProjectFolderDecision::Moved,
                confirmation: None,
            })
        };

        let definite = line(false);
        assert!(matches!(
            definite.project_create(create()).await,
            Ok(ProjectCreateResult::Refused { .. })
        ));
        assert!(matches!(
            definite
                .project_memory_relink(relink().map_err(ctx("project ID"))?)
                .await,
            Ok(ProjectMemoryChange::Conflict { .. })
        ));
        assert!(source.receipts().map_err(ctx("journal"))?.is_empty());

        let uncertain = line(true);
        assert!(matches!(
            uncertain.project_create(create()).await,
            Ok(ProjectCreateResult::Unknown)
        ));
        let open = source.receipts().map_err(ctx("open receipt"))?;
        assert_eq!(open.len(), 1);
        assert!(open.iter().all(|line| line.contains("create-1")));
        // It blocks the next change until it was reviewed.
        assert!(matches!(
            uncertain
                .project_memory_relink(relink().map_err(ctx("project ID"))?)
                .await,
            Err(PortError::Busy(_))
        ));
        source.review("create-1").map_err(ctx("review"))?;
        assert!(matches!(
            uncertain
                .project_memory_relink(relink().map_err(ctx("project ID"))?)
                .await,
            Ok(ProjectMemoryChange::Unknown)
        ));
        assert_eq!(source.receipts().map_err(ctx("open receipt"))?.len(), 1);
        source.host.shutdown();
        Ok(())
    }
}

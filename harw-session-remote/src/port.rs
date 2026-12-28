//! The [`SessionPort`] implementation over a [`RemoteConnection`] (S06).
//!
//! Every method is one correlated request on the shared connection, so any
//! number of calls (and sessions) can run concurrently. Host errors come back
//! as typed [`PortError`]s through the stable wire codes; a dead connection
//! is [`PortError::Transport`].

use harw_protocol::agent_tree::{AgentGraph, AgentGraphParams, METHOD_AGENT_GRAPH};
use harw_protocol::device_access;
use harw_protocol::methods::{
    METHOD_AGENTS_LIST, METHOD_AGENTS_SELECT, METHOD_AGENTS_STOP, METHOD_JOBS_CANCEL,
    METHOD_JOBS_GET, METHOD_JOBS_LIST, METHOD_JOBS_RETRY,
};
use harw_protocol::methods::{
    METHOD_APPROVAL_RESP, METHOD_CATALOG_GET, METHOD_COMMAND_RUN, METHOD_COMMANDS_LIST,
    METHOD_CONFIG_GET, METHOD_CONFIG_RESET, METHOD_CONFIG_SET, METHOD_DIRECT_OWNER_STATUS,
    METHOD_MEDIA_GET, METHOD_SECRET_PUT, METHOD_SESSION_ADOPT, METHOD_SESSION_ARCHIVE,
    METHOD_SESSION_ATTACH, METHOD_SESSION_CLOSE, METHOD_SESSION_CREATE, METHOD_SESSION_CREATE_IN,
    METHOD_SESSION_DETACH, METHOD_SESSION_HISTORY, METHOD_SESSION_LIST, METHOD_SESSION_PAGE,
    METHOD_SESSION_PROJECTS, METHOD_SESSION_RENAME, METHOD_SESSION_RESUME,
    METHOD_SESSION_SET_EFFORT, METHOD_SESSION_SET_MODE, METHOD_SESSION_SET_MODEL,
    METHOD_SESSION_SET_PROJECT, METHOD_STEPUP_CANCEL, METHOD_STEPUP_CONFIRM, METHOD_TURN_INTERRUPT,
    METHOD_TURN_SUBMIT,
};
use harw_protocol::methods::{
    METHOD_ARCHIVE_CHECKPOINT_DESCRIBE, METHOD_ARCHIVE_CHECKPOINT_ISSUE,
    METHOD_ARCHIVE_CHECKPOINT_PAGE, METHOD_ARCHIVE_CHECKPOINT_PREVIOUS, METHOD_FORK_INCLUSIVE,
};
use harw_protocol::methods::{
    METHOD_PROJECT_CREATE, METHOD_PROJECT_MEMORY_DELETE, METHOD_PROJECT_MEMORY_GET,
    METHOD_PROJECT_MEMORY_RELINK, METHOD_PROJECT_MEMORY_SOURCES, METHOD_PROJECT_MEMORY_UPDATE,
};
use harw_protocol::project_memory::{
    self, ProjectCreateParams, ProjectCreateResult, ProjectMemoryChange, ProjectMemoryDeleteParams,
    ProjectMemoryRelinkParams, ProjectMemorySourcesResult, ProjectMemoryTarget,
    ProjectMemoryUpdateParams, ProjectMemoryView,
};
use harw_protocol::session_wire::{
    AgentSelectParams, AgentStopParams, AgentsListParams, AgentsListResult, JobDetail,
    JobTargetParams, JobsListParams, JobsListResult,
};
use harw_protocol::session_wire::{
    ApprovalRespondParams, ArchiveParams, AttachAck, AttachParams, CatalogGetParams, CatalogResult,
    CommandRunParams, CommandRunResult, CommandsListParams, CommandsListResult, ConfigGetParams,
    ConfigGetResult, ConfigResetParams, ConfigSetParams, CreateInParams, CreateParams,
    FrameEnvelope, HelloAck, HelloParams, HistoryParams, HistoryResult, InterruptParams,
    ListResult, MediaGetParams, MediaGetResult, OwnerObservationStatus, PageParams, PageResult,
    ProjectsParams, ProjectsResult, RenameParams, RespondResult, SecretPutParams, SecretPutResult,
    SessionRef, SessionRow, SessionSummary, SetEffortParams, SetModeParams, SetModelParams,
    SetProjectParams, StepUpCancelParams, StepUpConfirmParams, SubmitParams, SubmitResult,
};
use harw_protocol::session_wire::{
    ArchiveCheckpointDescribeV1, ArchiveCheckpointInfoV1, ArchiveCheckpointIssueV1,
    ArchiveCheckpointPageV1, ArchiveCheckpointPreviousV1, ArchiveCheckpointRowsV1,
    ArchiveRetainedRevisionV1, ForkInclusiveV1, features,
};
use harw_protocol::{FrameSource, PortFuture, SessionPort};
use harw_types::SessionId;

use std::sync::Arc;

use crate::conn::{Effect, RemoteConnection, RemoteFrames, Subscription};

mod domains;

/// A [`SessionPort`] that talks to a remote host over one connection.
#[derive(Clone)]
pub struct RemotePort {
    connection: Arc<RemoteConnection>,
    observed: Arc<domains::Observed>,
    #[cfg(feature = "onion")]
    rollover: Option<Arc<crate::rollover::MountedRollover>>,
    #[cfg(feature = "onion")]
    rollover_monitor: Option<Arc<crate::rollover::RolloverMonitor>>,
}

impl std::fmt::Debug for RemotePort {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("RemotePort")
            .field("connection", &self.connection)
            .finish()
    }
}

impl RemotePort {
    /// Wrap an established connection.
    #[must_use]
    pub fn new(connection: RemoteConnection) -> Self {
        Self::from_shared(Arc::new(connection))
    }

    /// Retain the exact connection issued by a channel manager.
    #[must_use]
    pub fn from_shared(connection: Arc<RemoteConnection>) -> Self {
        Self {
            connection,
            observed: Arc::default(),
            #[cfg(feature = "onion")]
            rollover: None,
            #[cfg(feature = "onion")]
            rollover_monitor: None,
        }
    }

    /// Retain the mounted rollover owner for as long as this shared port or
    /// any of its attached sessions lives.
    #[cfg(feature = "onion")]
    pub fn from_rollover(
        connection: Arc<RemoteConnection>,
        owner: Arc<crate::rollover::MountedRollover>,
    ) -> Self {
        Self {
            connection,
            observed: Arc::default(),
            rollover: Some(owner),
            rollover_monitor: None,
        }
    }

    /// Keep the mounted owner and handover watcher alive for this session-wire connection.
    #[cfg(feature = "onion")]
    pub fn from_rollover_session(
        connection: Arc<RemoteConnection>,
        owner: Arc<crate::rollover::MountedRollover>,
    ) -> Self {
        let monitor = owner.monitor_session();
        Self {
            connection,
            observed: Arc::default(),
            rollover: Some(owner),
            rollover_monitor: Some(monitor),
        }
    }

    /// The underlying connection (hello acknowledgement, etc.).
    #[must_use]
    pub fn connection(&self) -> &RemoteConnection {
        &self.connection
    }

    fn require_archive_checkpoints(&self) -> Result<(), harw_protocol::PortError> {
        if self
            .connection
            .hello_ack()
            .features
            .iter()
            .any(|feature| feature == features::ARCHIVE_CHECKPOINT_V1)
        {
            Ok(())
        } else {
            Err(harw_protocol::PortError::Denied(
                "archive checkpoint feature was not granted".into(),
            ))
        }
    }

    fn require_project_memory(&self) -> Result<(), harw_protocol::PortError> {
        if project_memory::negotiated(self.connection.hello_ack()) {
            Ok(())
        } else {
            Err(harw_protocol::PortError::Denied(
                "project memory not negotiated".into(),
            ))
        }
    }

    /// One read on this connection: a separate query visit is never granted
    /// the feature. The error text never quotes the answer.
    async fn read_project_memory<R: serde::de::DeserializeOwned>(
        &self,
        method: &'static str,
        target: &ProjectMemoryTarget,
    ) -> Result<R, harw_protocol::PortError> {
        let result: serde_json::Value = self.connection.call(method, target, Effect::None).await?;
        serde_json::from_value(result).map_err(|_| {
            harw_protocol::PortError::Protocol("invalid project memory response".into())
        })
    }

    /// Sends one owner change once. Whatever leaves its outcome open is
    /// `unknown`; an error means that nothing was sent or that the host
    /// refused.
    async fn change_project_memory<P, R>(
        &self,
        method: &'static str,
        params: &P,
        unknown: R,
        check: impl FnOnce(&R) -> Result<(), harw_protocol::PortError> + Send,
    ) -> Result<R, harw_protocol::PortError>
    where
        P: serde::Serialize + Sync,
        R: serde::de::DeserializeOwned + Send,
    {
        // Already dead: nothing is sent, so the outcome is not in doubt.
        self.connection.require_live()?;
        let result: Result<serde_json::Value, _> =
            self.connection.call(method, params, Effect::None).await;
        match result {
            Ok(value) => Ok(serde_json::from_value(value)
                .ok()
                .filter(|reply| check(reply).is_ok())
                .unwrap_or(unknown)),
            // A lost reply, a retired route or an internal host error.
            Err(harw_protocol::PortError::Transport(_)) => Ok(unknown),
            Err(harw_protocol::PortError::Revoked) if self.connection.require_live().is_err() => {
                Ok(unknown)
            }
            Err(error) => Err(error),
        }
    }

    /// Explicit resume/reconnect path (h19): fills `AttachParams::from` with
    /// the newest cursor delivered for the session when the caller left it
    /// `None`, and never fabricates one. Plain [`SessionPort::attach`] does
    /// not call this: `from: None` there means a fresh attach from the tail.
    ///
    /// The host enforces generation correctness on its own (a stale or
    /// foreign-generation cursor triggers a resync, see `attach_sync`);
    /// this helper only hands over what was actually observed.
    #[must_use]
    pub fn attach_with_resume(&self, params: AttachParams) -> AttachParams {
        if params.from.is_none()
            && let Some(cursor) = self.connection.resume_cursor(&params.session_id)
        {
            return AttachParams {
                from: Some(cursor),
                ..params
            };
        }
        params
    }
}

fn session_ref(session: SessionId) -> SessionRef {
    SessionRef {
        session_id: session,
    }
}

impl SessionPort for RemotePort {
    fn app_browser_offer(&self,call:harw_protocol::app_adapter::page::offer_transport::OfferCall)
        ->PortFuture<'_,harw_protocol::app_adapter::page::offer_transport::OfferReply>{
        Box::pin(async move {self.connection.call(harw_protocol::app_adapter::page::offer_transport::METHOD,&call,Effect::None).await})
    }
    fn app_adapter_companion(
        &self,
        call: harw_protocol::app_adapter::companion::Call,
    ) -> PortFuture<'_, harw_protocol::app_adapter::companion::Response> {
        Box::pin(async move {
            self.connection.call(harw_protocol::app_adapter::METHOD, &call, Effect::None).await
        })
    }

    fn app_adapter_job(
        &self,
        request: harw_protocol::app_adapter::Request,
    ) -> PortFuture<'_, harw_protocol::app_adapter::Reply> {
        Box::pin(async move {
            // One attempt on this connection. Never replay an uncertain submit.
            self.connection.call(harw_protocol::app_adapter::METHOD, &request, Effect::None).await
        })
    }

    /// `session.hello` already ran when the connection was established (the
    /// host refuses a second one); this returns that acknowledgement. The
    /// label and caps of `params` were fixed at connect time through
    /// [`crate::ConnectOptions`].
    fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
        let _ = params;
        Box::pin(async move { Ok(self.connection.hello_ack().clone()) })
    }

    /// One status-only read on this existing pinned connection, never attach
    /// or retry on a different link. The owner still checks current policy.
    fn direct_owner_status(&self, session: SessionId) -> PortFuture<'_, OwnerObservationStatus> {
        Box::pin(async move {
            self.connection.require_direct_owner_status()?;
            let status = self
                .connection
                .call(
                    METHOD_DIRECT_OWNER_STATUS,
                    &session_ref(session),
                    Effect::None,
                )
                .await?;
            self.connection.require_direct_owner_status()?;
            Ok(status)
        })
    }

    fn cloud_assistant_status(
        &self,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_STATUS,
                    &serde_json::json!({}),
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_provision(
        &self,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_PROVISION,
                    &serde_json::json!({}),
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_submit(
        &self,
        params: harw_protocol::session_wire::CloudAssistantSubmit,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT,
                    &params,
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_submit_with_recall(
        &self,
        params: harw_protocol::session_wire::CloudAssistantRecallSubmit,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let features = &self.connection.hello_ack().features;
            if !features.iter().any(|f| f == features::CLOUD_ASSISTANT_V1)
                || !features
                    .iter()
                    .any(|f| f == features::CLOUD_ASSISTANT_RECALL_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant recall not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_WITH_RECALL,
                    &params,
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_models(&self) -> PortFuture<'_, Vec<String>> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_MODELS_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant model selection not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_MODELS,
                    &serde_json::json!({}),
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_submit_model(
        &self,
        params: harw_protocol::session_wire::CloudAssistantModelSubmitV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let granted = &self.connection.hello_ack().features;
            if !granted
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_MODELS_V1)
                || (!params.recall_message_ids.is_empty()
                    && !granted
                        .iter()
                        .any(|f| f == features::CLOUD_ASSISTANT_RECALL_V1))
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant model or recall selection not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_MODEL,
                    &params,
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_revoke(
        &self,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_REVOKE,
                    &serde_json::json!({}),
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_shared(
        &self,
        input: harw_protocol::session_wire::CloudAssistantSharedCommandV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSharedSnapshotV1> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_SHARED_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Shared Cloud Assistant not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SHARED,
                    &input,
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_assistant_cancel(
        &self,
        params: harw_protocol::session_wire::CloudAssistantCancelV1,
    ) -> PortFuture<'_, bool> {
        Box::pin(async move {
            let granted = &self.connection.hello_ack().features;
            if !granted
                .iter()
                .any(|f| f == features::CLOUD_ASSISTANT_CANCEL_V1)
                || (params.shared
                    && !granted
                        .iter()
                        .any(|f| f == features::CLOUD_ASSISTANT_SHARED_V1))
            {
                return Err(harw_protocol::PortError::Denied(
                    "Cloud Assistant cancel not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_CANCEL,
                    &params,
                    Effect::None,
                )
                .await
        })
    }

    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(async move {
            let result: ListResult = self
                .query(METHOD_SESSION_LIST, &serde_json::Value::Null)
                .await?;
            Ok(result.sessions)
        })
    }

    fn create(&self, params: CreateParams) -> PortFuture<'_, SessionSummary> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_CREATE, &params, Effect::None)
                .await
        })
    }

    fn attach(&self, params: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
        Box::pin(async move {
            // The subscription is registered by the reader in the same step
            // that resolves this response, so no frame can be missed.
            let sub = Subscription::new();
            let ack: AttachAck = self
                .connection
                .call(
                    METHOD_SESSION_ATTACH,
                    &params,
                    Effect::Subscribe(params.session_id.clone(), sub.clone()),
                )
                .await?;
            sub.admit_plan_status(&params.session_id, &ack, self.connection.hello_ack());
            let frames: Box<dyn FrameSource> = Box::new(RemoteFrames::new(sub, &self.connection));
            Ok((ack, frames))
        })
    }

    fn detach(&self, session: SessionId) -> PortFuture<'_, ()> {
        Box::pin(async move {
            let effect = Effect::Unsubscribe(session.clone());
            self.connection
                .call(METHOD_SESSION_DETACH, &session_ref(session), effect)
                .await
        })
    }

    fn history(&self, params: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
        Box::pin(async move {
            let result: HistoryResult = self.query(METHOD_SESSION_HISTORY, &params).await?;
            Ok(result.frames)
        })
    }

    fn plan_status(
        &self,
        request: harw_protocol::plan_status::PlanStatusRequest,
    ) -> PortFuture<'_, harw_protocol::plan_status::PlanStatusReply> {
        Box::pin(self.connection.plan_status(request))
    }

    fn device_access(
        &self,
        command: device_access::Command,
    ) -> PortFuture<'_, device_access::Reply> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == device_access::FEATURE)
            {
                return Err(harw_protocol::PortError::Denied(
                    "device access not negotiated".into(),
                ));
            }
            command.validate()?;
            // Reads stay on this connection too: a separate query visit is
            // never granted this feature.
            let result: serde_json::Value = self
                .connection
                .call(device_access::METHOD, &command, Effect::None)
                .await?;
            serde_json::from_value::<device_access::Reply>(result)
                .ok()
                .filter(|reply| reply.validate_for(&command).is_ok())
                .ok_or_else(|| {
                    // The host answered, so a change may have taken effect.
                    if command.writes() {
                        harw_protocol::PortError::Busy(device_access::OUTCOME_UNKNOWN.into())
                    } else {
                        harw_protocol::PortError::Protocol("invalid device access reply".into())
                    }
                })
        })
    }

    fn project_create(&self, params: ProjectCreateParams) -> PortFuture<'_, ProjectCreateResult> {
        Box::pin(async move {
            self.require_project_memory()?;
            params.validate()?;
            self.change_project_memory(
                METHOD_PROJECT_CREATE,
                &params,
                ProjectCreateResult::Unknown,
                |reply: &ProjectCreateResult| reply.validate_for(&params),
            )
            .await
        })
    }

    fn project_memory(&self, params: ProjectMemoryTarget) -> PortFuture<'_, ProjectMemoryView> {
        Box::pin(async move {
            self.require_project_memory()?;
            params.validate()?;
            let view: ProjectMemoryView = self
                .read_project_memory(METHOD_PROJECT_MEMORY_GET, &params)
                .await?;
            view.validate_for(&params)?;
            Ok(view)
        })
    }

    fn project_memory_update(
        &self,
        params: ProjectMemoryUpdateParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        Box::pin(async move {
            self.require_project_memory()?;
            params.validate()?;
            self.change_project_memory(
                METHOD_PROJECT_MEMORY_UPDATE,
                &params,
                ProjectMemoryChange::Unknown,
                |reply: &ProjectMemoryChange| {
                    reply.validate_for(&params.target, Some(params.expected_revision))
                },
            )
            .await
        })
    }

    fn project_memory_sources(
        &self,
        params: ProjectMemoryTarget,
    ) -> PortFuture<'_, ProjectMemorySourcesResult> {
        Box::pin(async move {
            self.require_project_memory()?;
            params.validate()?;
            let reply: ProjectMemorySourcesResult = self
                .read_project_memory(METHOD_PROJECT_MEMORY_SOURCES, &params)
                .await?;
            reply.validate()?;
            Ok(reply)
        })
    }

    fn project_memory_relink(
        &self,
        params: ProjectMemoryRelinkParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        Box::pin(async move {
            self.require_project_memory()?;
            params.validate()?;
            let target = ProjectMemoryTarget {
                project_key: params.project_key.clone(),
                instance_id: None,
            };
            // A separate folder answers with the revision of another project.
            self.change_project_memory(
                METHOD_PROJECT_MEMORY_RELINK,
                &params,
                ProjectMemoryChange::Unknown,
                |reply: &ProjectMemoryChange| reply.validate_for(&target, None),
            )
            .await
        })
    }

    fn project_memory_delete(
        &self,
        params: ProjectMemoryDeleteParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        Box::pin(async move {
            self.require_project_memory()?;
            params.validate()?;
            self.change_project_memory(
                METHOD_PROJECT_MEMORY_DELETE,
                &params,
                ProjectMemoryChange::Unknown,
                |reply: &ProjectMemoryChange| {
                    reply.validate_for(&params.target, Some(params.expected_revision))
                },
            )
            .await
        })
    }

    fn archive_checkpoint_issue(
        &self,
        params: ArchiveCheckpointIssueV1,
    ) -> PortFuture<'_, ArchiveCheckpointInfoV1> {
        Box::pin(async move {
            self.require_archive_checkpoints()?;
            self.connection
                .call(METHOD_ARCHIVE_CHECKPOINT_ISSUE, &params, Effect::None)
                .await
        })
    }

    fn archive_checkpoint_describe(
        &self,
        params: ArchiveCheckpointDescribeV1,
    ) -> PortFuture<'_, ArchiveCheckpointInfoV1> {
        Box::pin(async move {
            self.require_archive_checkpoints()?;
            self.query(METHOD_ARCHIVE_CHECKPOINT_DESCRIBE, &params)
                .await
        })
    }

    fn archive_checkpoint_page(
        &self,
        params: ArchiveCheckpointPageV1,
    ) -> PortFuture<'_, ArchiveCheckpointRowsV1> {
        Box::pin(async move {
            self.require_archive_checkpoints()?;
            self.query(METHOD_ARCHIVE_CHECKPOINT_PAGE, &params).await
        })
    }

    fn archive_checkpoint_previous(
        &self,
        params: ArchiveCheckpointPreviousV1,
    ) -> PortFuture<'_, Option<ArchiveRetainedRevisionV1>> {
        Box::pin(async move {
            self.require_archive_checkpoints()?;
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::ARCHIVE_RETAINED_REWRITE_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "archive retained rewrite feature was not granted".into(),
                ));
            }
            self.query(METHOD_ARCHIVE_CHECKPOINT_PREVIOUS, &params)
                .await
        })
    }

    fn manual_cloud_work(
        &self,
        command: harw_protocol::session_wire::ManualCloudWorkCommandV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::ManualCloudWorkReplyV1> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::MANUAL_CLOUD_WORK_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "manual Cloud work was not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_MANUAL_CLOUD_WORK,
                    &command,
                    Effect::None,
                )
                .await
        })
    }

    #[cfg(feature = "onion-files")]
    fn dod_wake(
        &self,
        request: harw_protocol::dod::WakeRequest,
    ) -> PortFuture<'_, harw_protocol::dod::WakeReply> {
        use crate::conn::wake::redact;
        use harw_protocol::{channel::ClientChannel, methods::METHOD_DOD_WAKE};
        let guarded = crate::GuardedWakeRequest::new(request);
        Box::pin(async move {
            let request = guarded.query();
            let visit = self.connection.begin_wake(request).map_err(redact)?;
            // domain_call owns the in-flight slot and retires only this
            // visit on cancellation. It never redials or retries a write.
            let reply: harw_protocol::dod::WakeReply = self
                .domain_call(ClientChannel::Dod, METHOD_DOD_WAKE, request)
                .await
                .map_err(redact)?;
            visit.accept(request, &reply).map_err(redact)?;
            self.connection.require_live().map_err(redact)?;
            Ok(reply)
        })
    }

    fn dod_overview(
        &self,
        request: harw_protocol::dod::OverviewRequest,
    ) -> PortFuture<'_, harw_protocol::dod::OverviewReply> {
        Box::pin(async move {
            let hello = self.connection.hello_ack();
            let has = |name: &str| hello.features.iter().any(|f| f == name);
            if self.connection.authenticated_node().is_none()
                || self.connection.isolated_domain
                    != Some(harw_protocol::channel::ClientChannel::Dod)
                || !has(features::DOD_READ_V1)
                || !has(features::DOD_OVERVIEW_V1)
                || matches!(
                    &request,
                    harw_protocol::dod::OverviewRequest::Read {
                        assignments_only: true,
                        ..
                    }
                ) && (!has(features::DOD_ASSIGNED_V1) || !has(features::DOD_INBOX_V1))
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD overview not negotiated".into(),
                ));
            }
            request.validate()?;
            let reply: harw_protocol::dod::OverviewReply = self
                .connection
                .call(
                    harw_protocol::methods::METHOD_DOD_OVERVIEW,
                    &request,
                    Effect::None,
                )
                .await?;
            reply.validate_for(&request)?;
            if reply.summary.as_ref().is_some_and(|summary| {
                !summary.negotiated(has(features::DOD_INBOX_V1), has(features::DOD_ASSIGNED_V1))
            }) {
                return Err(harw_protocol::PortError::Protocol(
                    "unsolicited DoD overview data".into(),
                ));
            }
            self.connection.require_live()?;
            Ok(reply)
        })
    }

    fn dod_snapshot(
        &self,
        request: harw_protocol::dod::SnapshotRequest,
    ) -> PortFuture<'_, harw_protocol::dod::Snapshot> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::DOD_READ_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD read not negotiated".into(),
                ));
            }
            request.validate()?;
            if request.assignments_only
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::DOD_ASSIGNED_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD assignments not negotiated".into(),
                ));
            }
            if request.include_assigned_details
                && ![features::DOD_ASSIGNED_V1, features::DOD_ASSIGNED_DETAIL_V1]
                    .iter()
                    .all(|name| {
                        self.connection
                            .hello_ack()
                            .features
                            .iter()
                            .any(|f| f == name)
                    })
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD assignment details not negotiated".into(),
                ));
            }
            if request.include_inbox
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::DOD_INBOX_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD inbox not negotiated".into(),
                ));
            }
            if request.feed.is_some()
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::DOD_FEED_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD feed not negotiated".into(),
                ));
            }
            if request.include_verdicts
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::DOD_VERDICTS_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD verdicts not negotiated".into(),
                ));
            }
            if (request.include_origin || request.history.is_some())
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::DOD_HISTORY_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD history not negotiated".into(),
                ));
            }
            if (request.question_after.is_some() || request.receipt_request_id.is_some())
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::DOD_INBOX_PAGES_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD inbox paging not negotiated".into(),
                ));
            }
            if request.receipt_request_id.is_some()
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::DOD_ANSWER_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD receipt read unavailable".into(),
                ));
            }
            let mut snapshot: harw_protocol::dod::Snapshot = self
                .connection
                .call(
                    harw_protocol::methods::METHOD_DOD_SNAPSHOT,
                    &request,
                    Effect::None,
                )
                .await?;
            if snapshot
                .application
                .as_ref()
                .is_some_and(|window| window.rows.iter().any(|row| row.binding.is_some()))
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|feature| feature == features::DOD_LOCAL_BINDINGS_V1)
            {
                return Err(harw_protocol::PortError::Protocol(
                    "unsolicited local DoD binding".into(),
                ));
            }
            if !snapshot.assignments.is_empty()
                && (!request.include_inbox
                    || !self
                        .connection
                        .hello_ack()
                        .features
                        .iter()
                        .any(|f| f == features::DOD_ASSIGNED_V1))
            {
                return Err(harw_protocol::PortError::Protocol(
                    "unsolicited DoD assignment".into(),
                ));
            }
            if !snapshot.assigned_details.is_empty() && !request.include_assigned_details {
                return Err(harw_protocol::PortError::Protocol(
                    "unsolicited DoD assignment detail".into(),
                ));
            }
            // An optional detail never costs the alert.
            if snapshot.validate().is_err() {
                snapshot.assigned_details.clear();
            }
            snapshot.validate()?;
            if request.assignments_only {
                let view = if request.include_assigned_details {
                    snapshot.clone().into_assignment_detail_view()?
                } else {
                    snapshot.clone().into_assignment_view()?
                };
                if view != snapshot {
                    return Err(harw_protocol::PortError::Protocol(
                        "unrequested DoD assignment data".into(),
                    ));
                }
            }
            snapshot.validate_replay(request.feed.as_ref())?;
            snapshot.validate_verdict_page(request.verdict_before.as_ref())?;
            if snapshot
                .inbox
                .as_ref()
                .and_then(|inbox| inbox.receipt.as_ref())
                .is_some_and(|receipt| {
                    request.receipt_request_id.as_deref()
                        != Some(receipt.request.request_id.as_str())
                })
            {
                return Err(harw_protocol::PortError::Protocol(
                    "DoD receipt query mismatch".into(),
                ));
            }
            Ok(snapshot)
        })
    }

    fn dod_answer(
        &self,
        request: harw_protocol::dod::AnswerRequest,
    ) -> PortFuture<'_, harw_protocol::dod::AnswerReceipt> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::DOD_ANSWER_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD answer not negotiated".into(),
                ));
            }
            request.validate()?;
            let receipt: harw_protocol::dod::AnswerReceipt = self
                .connection
                .call(
                    harw_protocol::methods::METHOD_DOD_ASK_ANSWER,
                    &request,
                    Effect::None,
                )
                .await?;
            receipt.validate()?;
            if receipt.request != request {
                return Err(harw_protocol::PortError::Protocol(
                    "DoD receipt mismatch".into(),
                ));
            }
            Ok(receipt)
        })
    }

    fn dod_answer_receipt(
        &self,
        request: harw_protocol::dod::AnswerRequest,
    ) -> PortFuture<'_, Option<harw_protocol::dod::AnswerReceipt>> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::DOD_ANSWER_RECEIPT_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "DoD receipt lookup not negotiated".into(),
                ));
            }
            request.validate()?;
            let receipt: Option<harw_protocol::dod::AnswerReceipt> = self
                .connection
                .call(
                    harw_protocol::methods::METHOD_DOD_ASK_RECEIPT,
                    &request,
                    Effect::None,
                )
                .await?;
            if let Some(receipt) = &receipt {
                receipt.validate()?;
                if receipt.request != request {
                    return Err(harw_protocol::PortError::Protocol(
                        "DoD receipt mismatch".into(),
                    ));
                }
            }
            Ok(receipt)
        })
    }

    fn submit_fleet_turn(
        &self,
        params: harw_protocol::fleet_turn::FleetTurnRequest,
    ) -> PortFuture<'_, harw_protocol::fleet_turn::FleetTurnReceipt> {
        Box::pin(async move {
            if self
                .connection
                .authenticated_node()
                .map(|node| node.as_str())
                != Some(params.route.worker.node.as_str())
                || !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|name| name == harw_protocol::fleet_turn::FEATURE)
            {
                return Err(harw_protocol::PortError::Denied(
                    "fleet hosted turns unavailable on this route".into(),
                ));
            }
            self.connection
                .call(harw_protocol::fleet_turn::METHOD, &params, Effect::None)
                .await
        })
    }

    fn fleet_turn_receipt(
        &self,
        prior: harw_protocol::fleet_turn::FleetTurnReceiptRef,
    ) -> PortFuture<'_, harw_protocol::fleet_turn::FleetTurnReceipt> {
        Box::pin(async move {
            if self
                .connection
                .authenticated_node()
                .map(|node| node.as_str())
                != Some(prior.worker.node.as_str())
                || !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|name| name == harw_protocol::fleet_turn::FEATURE)
            {
                return Err(harw_protocol::PortError::Denied(
                    "fleet receipt unavailable on this route".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::fleet_turn::RECEIPT_METHOD,
                    &prior,
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_files(
        &self,
        command: harw_protocol::cloud_files::FilesCommand,
    ) -> PortFuture<'_, harw_protocol::cloud_files::FilesReply> {
        Box::pin(async move {
            self.connection.require_cloud_files()?;
            self.connection
                .call(
                    harw_protocol::methods::METHOD_CLOUD_FILES,
                    &command,
                    Effect::None,
                )
                .await
        })
    }

    fn cloud_file_chunk(
        &self,
        request: harw_protocol::cloud_files::ChunkRequest,
    ) -> PortFuture<'_, harw_protocol::cloud_files::FileChunk> {
        Box::pin(self.connection.file_chunk(request))
    }

    fn cloud_files_frame(
        &self,
        frame: harw_protocol::cloud_files_v2::SealedFileFrame,
    ) -> PortFuture<'_, harw_protocol::cloud_files_v2::SealedFileFrame> {
        Box::pin(self.connection.file_frame(frame))
    }

    fn cloud_library(
        &self,
        command: harw_protocol::cloud_library::CloudLibraryCommandV1,
    ) -> PortFuture<'_, harw_protocol::cloud_library::CloudLibraryReplyV1> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::CLOUD_LIBRARY_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "cloud library is not negotiated".into(),
                ));
            }
            self.domain_call(
                harw_protocol::channel::ClientChannel::Library,
                harw_protocol::methods::METHOD_CLOUD_LIBRARY,
                &command,
            )
            .await
        })
    }

    fn fork_inclusive(&self, params: ForkInclusiveV1) -> PortFuture<'_, SessionSummary> {
        Box::pin(async move {
            self.require_archive_checkpoints()?;
            self.connection
                .call(METHOD_FORK_INCLUSIVE, &params, Effect::None)
                .await
        })
    }

    fn submit(&self, params: SubmitParams) -> PortFuture<'_, SubmitResult> {
        Box::pin(async move {
            if !params.files.is_empty()
                && !self
                    .connection
                    .hello_ack()
                    .features
                    .iter()
                    .any(|f| f == features::SESSION_FILES_V1)
            {
                return Err(harw_protocol::PortError::Protocol(
                    "session files unsupported".into(),
                ));
            }
            self.connection
                .call(METHOD_TURN_SUBMIT, &params, Effect::None)
                .await
        })
    }

    fn interrupt(&self, params: InterruptParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .call(METHOD_TURN_INTERRUPT, &params, Effect::None)
                .await
        })
    }

    fn resume(&self, session: SessionId) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_RESUME, &session_ref(session), Effect::None)
                .await
        })
    }

    fn close(&self, session: SessionId) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_CLOSE, &session_ref(session), Effect::None)
                .await
        })
    }

    fn respond(&self, params: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_APPROVAL_RESP, &params, Effect::None)
                .await
        })
    }

    fn set_model(&self, params: SetModelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_SET_MODEL, &params, Effect::None)
                .await
        })
    }

    fn set_mode(&self, params: SetModeParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_SET_MODE, &params, Effect::None)
                .await
        })
    }

    fn set_effort(&self, params: SetEffortParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_SET_EFFORT, &params, Effect::None)
                .await
        })
    }
    fn projects(&self, params: ProjectsParams) -> PortFuture<'_, ProjectsResult> {
        Box::pin(async move { self.query(METHOD_SESSION_PROJECTS, &params).await })
    }

    fn file_begin(
        &self,
        params: harw_protocol::session_wire::FileBeginParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::FileUploadState> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::SESSION_FILES_V1)
            {
                return Err(harw_protocol::PortError::Protocol(
                    "session files unsupported".into(),
                ));
            }
            self.attachment(harw_protocol::methods::METHOD_FILE_BEGIN, &params)
                .await
        })
    }

    fn file_chunk(
        &self,
        params: harw_protocol::session_wire::FileChunkParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::FileUploadState> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::SESSION_FILES_V1)
            {
                return Err(harw_protocol::PortError::Protocol(
                    "session files unsupported".into(),
                ));
            }
            self.attachment(harw_protocol::methods::METHOD_FILE_CHUNK, &params)
                .await
        })
    }

    fn file_finish(
        &self,
        params: harw_protocol::session_wire::FileFinishParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::SessionFileRef> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::SESSION_FILES_V1)
            {
                return Err(harw_protocol::PortError::Protocol(
                    "session files unsupported".into(),
                ));
            }
            self.attachment(harw_protocol::methods::METHOD_FILE_FINISH, &params)
                .await
        })
    }

    fn file_read(
        &self,
        params: harw_protocol::session_wire::FileReadParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::FileReadResult> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::SESSION_FILES_V1)
            {
                return Err(harw_protocol::PortError::Protocol(
                    "session files unsupported".into(),
                ));
            }
            if self.separate_domains() {
                self.pinned_attachment(params).await
            } else {
                self.connection
                    .call(
                        harw_protocol::methods::METHOD_FILE_READ,
                        &params,
                        Effect::None,
                    )
                    .await
            }
        })
    }

    fn attachment_read(
        &self,
        params: harw_protocol::channel::AttachmentRead,
    ) -> PortFuture<'_, harw_protocol::channel::AttachmentChunk> {
        Box::pin(async move { self.checked_attachment(params).await })
    }

    fn session_media_preview(
        &self,
        params: harw_protocol::session_wire::SessionMediaPreviewV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::SessionMediaPreviewReplyV1> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::SESSION_MEDIA_PREVIEW_V1)
            {
                return Ok(harw_protocol::session_wire::SessionMediaPreviewReplyV1::Unsupported);
            }
            self.attachment(
                harw_protocol::methods::METHOD_SESSION_MEDIA_PREVIEW,
                &params,
            )
            .await
        })
    }

    fn media_get(&self, params: MediaGetParams) -> PortFuture<'_, MediaGetResult> {
        Box::pin(async move { self.attachment(METHOD_MEDIA_GET, &params).await })
    }

    fn page(&self, params: PageParams) -> PortFuture<'_, PageResult> {
        Box::pin(async move { self.query(METHOD_SESSION_PAGE, &params).await })
    }

    fn adopt(&self, session: SessionId) -> PortFuture<'_, SessionSummary> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_ADOPT, &session_ref(session), Effect::None)
                .await
        })
    }

    fn create_in(&self, params: CreateInParams) -> PortFuture<'_, SessionSummary> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_CREATE_IN, &params, Effect::None)
                .await
        })
    }

    fn set_project(&self, params: SetProjectParams) -> PortFuture<'_, SessionRow> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_SET_PROJECT, &params, Effect::None)
                .await
        })
    }

    fn set_existing_project(&self, params: SetProjectParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::EXISTING_PROJECT_ASSIGNMENT_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Existing project assignment not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_SESSION_SET_EXISTING_PROJECT,
                    &params,
                    Effect::None,
                )
                .await
        })
    }

    fn auto_title_probe(
        &self,
        scope: harw_protocol::session_wire::AutoTitleSession,
    ) -> PortFuture<'_, bool> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|name| name == features::AUTO_TITLE_CAS_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Automatic titles not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_AUTO_TITLE_PROBE,
                    &scope,
                    Effect::None,
                )
                .await
        })
    }

    fn auto_title_seed(
        &self,
        scope: harw_protocol::session_wire::AutoTitleSession,
    ) -> PortFuture<'_, Option<harw_protocol::session_wire::AutoTitleSeed>> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|name| name == features::AUTO_TITLE_SEED_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Automatic title seed not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_AUTO_TITLE_SEED,
                    &scope,
                    Effect::None,
                )
                .await
        })
    }

    fn auto_title_publish(
        &self,
        params: harw_protocol::session_wire::AutoTitlePublish,
    ) -> PortFuture<'_, harw_protocol::session_wire::AutoTitlePublication> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|name| name == features::AUTO_TITLE_CAS_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "Automatic titles not negotiated".into(),
                ));
            }
            self.connection
                .call(
                    harw_protocol::methods::METHOD_AUTO_TITLE_PUBLISH,
                    &params,
                    Effect::None,
                )
                .await
        })
    }

    fn rename(&self, params: RenameParams) -> PortFuture<'_, SessionRow> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_RENAME, &params, Effect::None)
                .await
        })
    }

    fn archive(&self, params: ArchiveParams) -> PortFuture<'_, SessionRow> {
        Box::pin(async move {
            self.connection
                .call(METHOD_SESSION_ARCHIVE, &params, Effect::None)
                .await
        })
    }

    fn commands_list(&self, params: CommandsListParams) -> PortFuture<'_, CommandsListResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_COMMANDS_LIST, &params, Effect::None)
                .await
        })
    }

    fn command_run(&self, params: CommandRunParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_COMMAND_RUN, &params, Effect::None)
                .await
        })
    }

    fn catalog_get(&self, params: CatalogGetParams) -> PortFuture<'_, CatalogResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_CATALOG_GET, &params, Effect::None)
                .await
        })
    }

    fn config_get(&self, params: ConfigGetParams) -> PortFuture<'_, ConfigGetResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_CONFIG_GET, &params, Effect::None)
                .await
        })
    }

    fn config_set(&self, params: ConfigSetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_CONFIG_SET, &params, Effect::None)
                .await
        })
    }

    fn config_reset(&self, params: ConfigResetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_CONFIG_RESET, &params, Effect::None)
                .await
        })
    }

    fn secret_put(&self, params: SecretPutParams) -> PortFuture<'_, SecretPutResult> {
        // `params` is dropped after sending; never logged or cloned.
        Box::pin(async move {
            self.connection
                .call(METHOD_SECRET_PUT, &params, Effect::None)
                .await
        })
    }

    fn stepup_confirm(&self, params: StepUpConfirmParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_STEPUP_CONFIRM, &params, Effect::None)
                .await
        })
    }

    fn stepup_cancel(&self, params: StepUpCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.connection
                .call(METHOD_STEPUP_CANCEL, &params, Effect::None)
                .await
        })
    }

    fn jobs_list(&self, params: JobsListParams) -> PortFuture<'_, JobsListResult> {
        Box::pin(async move {
            if self.separate_domains() {
                return self.job_table(params).await.map(|page| page.snapshot);
            }
            self.connection
                .call(METHOD_JOBS_LIST, &params, Effect::None)
                .await
        })
    }

    fn jobs_get(&self, params: JobTargetParams) -> PortFuture<'_, JobDetail> {
        Box::pin(async move {
            if self.separate_domains() {
                return self.observed_detail(params).await.map(|row| row.detail);
            }
            self.connection
                .call(METHOD_JOBS_GET, &params, Effect::None)
                .await
        })
    }

    fn jobs_cancel(&self, params: JobTargetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            if self.separate_domains() {
                return Err(harw_protocol::PortError::Denied(
                    "confirm the displayed job first".into(),
                ));
            }
            self.connection
                .call(METHOD_JOBS_CANCEL, &params, Effect::None)
                .await
        })
    }

    fn jobs_retry(&self, params: JobTargetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            if self.separate_domains() {
                return Err(harw_protocol::PortError::Denied(
                    "confirm the displayed job first".into(),
                ));
            }
            self.connection
                .call(METHOD_JOBS_RETRY, &params, Effect::None)
                .await
        })
    }

    fn job_table(
        &self,
        params: JobsListParams,
    ) -> PortFuture<'_, harw_protocol::channel::JobTable> {
        Box::pin(async move { self.checked_table(params).await })
    }

    fn job_events(
        &self,
        params: harw_protocol::channel::JobEvents,
    ) -> PortFuture<'_, harw_protocol::channel::JobObservation> {
        Box::pin(async move { self.checked_events(params).await })
    }

    fn job_control(
        &self,
        params: harw_protocol::channel::JobControl,
    ) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move { self.checked_control(params).await })
    }

    fn job_view(&self, params: JobTargetParams) -> PortFuture<'_, harw_protocol::channel::JobView> {
        Box::pin(async move {
            if self.separate_domains() {
                self.observed_detail(params).await
            } else {
                self.jobs_get(params).await.map(Into::into)
            }
        })
    }

    fn job_view_control(
        &self,
        params: JobTargetParams,
        action: harw_protocol::channel::JobAction,
        selection: Option<String>,
    ) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            if self.separate_domains() {
                return self.observed_control(params, action, selection).await;
            }
            if selection.is_some() {
                return Err(harw_protocol::PortError::Denied("job visit changed".into()));
            }
            match action {
                harw_protocol::channel::JobAction::Cancel => self.jobs_cancel(params).await,
                harw_protocol::channel::JobAction::Retry => self.jobs_retry(params).await,
            }
        })
    }

    fn agents_list(&self, params: AgentsListParams) -> PortFuture<'_, AgentsListResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_AGENTS_LIST, &params, Effect::None)
                .await
        })
    }

    fn agent_graph(&self, params: AgentGraphParams) -> PortFuture<'_, AgentGraph> {
        Box::pin(async move {
            if !self
                .connection
                .hello_ack()
                .features
                .iter()
                .any(|feature| feature == features::AGENT_GRAPH_V1)
            {
                return Err(harw_protocol::PortError::Denied(
                    "agent graph not negotiated".into(),
                ));
            }
            let graph: AgentGraph = self
                .connection
                .call(METHOD_AGENT_GRAPH, &params, Effect::None)
                .await?;
            graph.validate(&params).map_err(|_| {
                harw_protocol::PortError::Protocol("invalid agent graph response".into())
            })?;
            Ok(graph)
        })
    }

    fn agents_stop(&self, params: AgentStopParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_AGENTS_STOP, &params, Effect::None)
                .await
        })
    }

    fn agents_select(&self, params: AgentSelectParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(async move {
            self.connection
                .call(METHOD_AGENTS_SELECT, &params, Effect::None)
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::agent_tree::{
        AgentGraph, AgentGraphParams, AgentRunKind, GraphAgent, METHOD_AGENT_GRAPH,
    };
    use harw_protocol::device_access::{self, Choice, Command, OUTCOME_UNKNOWN, RequestId};
    use harw_protocol::dod;
    use harw_protocol::methods::{
        METHOD_CATALOG_GET, METHOD_COMMAND_RUN, METHOD_COMMANDS_LIST, METHOD_CONFIG_GET,
        METHOD_CONFIG_RESET, METHOD_CONFIG_SET, METHOD_DOD_SNAPSHOT, METHOD_PROJECT_CREATE,
        METHOD_PROJECT_MEMORY_DELETE, METHOD_PROJECT_MEMORY_GET, METHOD_PROJECT_MEMORY_RELINK,
        METHOD_PROJECT_MEMORY_SOURCES, METHOD_PROJECT_MEMORY_UPDATE, METHOD_SECRET_PUT,
        METHOD_STEPUP_CANCEL, METHOD_STEPUP_CONFIRM,
    };
    use harw_protocol::project_memory::{
        PartId, ProjectCreateParams, ProjectCreateResult, ProjectFolderDecision, ProjectId,
        ProjectMemoryChange, ProjectMemoryChoice, ProjectMemoryDeleteParams,
        ProjectMemoryRelinkParams, ProjectMemoryTarget, ProjectMemoryUpdateParams,
    };
    use harw_protocol::session_wire::{HelloAck, SESSION_WIRE_MINOR, error_codes, features};
    use harw_protocol::{ClientCaps, PortError, SessionPort};
    use harw_session_ws::codec::{Inbound, decode, encode_response, error_response, ok_response};
    use harw_session_ws::{Role, WebSocketStream, WsLimits};
    use harw_types::{ContentDigest, SessionId};

    use super::RemotePort;
    use crate::RemoteError;
    use crate::conn::{ConnectOptions, start};

    type Server = WebSocketStream<tokio::io::DuplexStream>;
    type TestError = Box<dyn std::error::Error + Send + Sync>;

    /// A port whose host granted `granted`, and the raw server side of it.
    async fn device_access_port(granted: &[&str]) -> Result<(RemotePort, Server), TestError> {
        port_granting(granted, ClientCaps::OBSERVE).await
    }

    async fn port_granting(
        granted: &[&str],
        caps: ClientCaps,
    ) -> Result<(RemotePort, Server), TestError> {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut options = ConnectOptions::new("device access fixture");
        options.features.push(device_access::FEATURE.into());
        let features = granted.iter().map(|name| (*name).to_owned()).collect();
        let (connection, hello) = tokio::join!(start(ws, &options, None, false), async {
            let message = server
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(hello) =
                decode(message, &WsLimits::default()).map_err(|_| "decode hello")?
            else {
                return Err("expected hello");
            };
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features,
                host_epoch: 1,
                granted: caps,
            };
            let response = ok_response(
                hello.id,
                serde_json::to_value(ack).map_err(|_| "encode hello ack")?,
            );
            server
                .send(encode_response(&response).map_err(|_| "encode response")?)
                .await
                .map_err(|_| "write hello")?;
            Ok::<_, &'static str>(())
        });
        hello?;
        Ok((RemotePort::new(connection?), server))
    }

    /// Count the requests of one connection. Answer each with `reply`, or
    /// close the connection when there is none.
    async fn count_requests(
        server: Server,
        reply: Option<serde_json::Value>,
    ) -> Result<usize, &'static str> {
        count_calls(server, device_access::METHOD, reply.map(Ok)).await
    }

    /// Like [`count_requests`] for `method`; an `Err` answers with that code.
    async fn count_calls(
        mut server: Server,
        method: &'static str,
        reply: Option<Result<serde_json::Value, i32>>,
    ) -> Result<usize, &'static str> {
        let mut requests = 0;
        while let Some(Ok(message)) = server.next().await {
            if !matches!(message, harw_session_ws::Message::Text(_)) {
                continue;
            }
            requests += 1;
            let Inbound::Request(request) =
                decode(message, &WsLimits::default()).map_err(|_| "decode request")?
            else {
                return Err("expected a request");
            };
            if request.method != method {
                return Err("unexpected method");
            }
            if let Some(reply) = &reply {
                let response = match reply {
                    Ok(value) => ok_response(request.id, value.clone()),
                    Err(code) => error_response(request.id, *code, "refused"),
                };
                server
                    .send(encode_response(&response).map_err(|_| "encode response")?)
                    .await
                    .map_err(|_| "write response")?;
            } else {
                // The client may already have closed its side.
                let _ = server.close(None).await;
            }
        }
        Ok(requests)
    }

    fn decide() -> Result<Command, PortError> {
        Ok(Command::Decide {
            id: RequestId::parse(&"a".repeat(32))?,
            revision: NonZeroU64::MIN,
            choice: Choice::Refuse,
            review: ContentDigest::of(b"review"),
        })
    }

    async fn requests_of(
        peer: tokio::task::JoinHandle<Result<usize, &'static str>>,
    ) -> Result<usize, TestError> {
        Ok(tokio::time::timeout(std::time::Duration::from_secs(5), peer).await???)
    }

    #[tokio::test]
    async fn device_access_without_the_feature_sends_nothing() -> Result<(), TestError> {
        let (port, server) = device_access_port(&[]).await?;
        let peer = tokio::spawn(count_requests(server, None));
        let refused = port.device_access(decide()?).await;
        assert!(matches!(refused, Err(PortError::Denied(_))));
        drop(port);
        assert_eq!(requests_of(peer).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn device_access_never_repeats_a_decision_after_a_lost_connection()
    -> Result<(), TestError> {
        let (port, server) = device_access_port(&[device_access::FEATURE]).await?;
        let peer = tokio::spawn(count_requests(server, None));
        let lost = port.device_access(decide()?).await;
        assert!(matches!(lost, Err(PortError::Transport(_))));
        drop(port);
        assert_eq!(requests_of(peer).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn device_access_reports_an_unreadable_answer_to_a_change_as_unknown()
    -> Result<(), TestError> {
        let (port, server) = device_access_port(&[device_access::FEATURE]).await?;
        let malformed = serde_json::json!({"row": {"note": "private text"}});
        let peer = tokio::spawn(count_requests(server, Some(malformed)));
        let decided = port.device_access(decide()?).await.err();
        assert_eq!(decided, Some(PortError::Busy(OUTCOME_UNKNOWN.into())));
        let read = Command::List {
            after: None,
            limit: 1,
        };
        let listed = port.device_access(read).await.err();
        assert_eq!(
            listed,
            Some(PortError::Protocol("invalid device access reply".into()))
        );
        drop(port);
        assert_eq!(requests_of(peer).await?, 2);
        Ok(())
    }

    /// Answer every DoD read with `snapshot` and return the parameters seen.
    async fn dod_reads(
        mut server: Server,
        snapshot: dod::Snapshot,
    ) -> Result<Vec<serde_json::Value>, &'static str> {
        let mut seen = Vec::new();
        while let Some(Ok(message)) = server.next().await {
            if !matches!(message, harw_session_ws::Message::Text(_)) {
                continue;
            }
            let Inbound::Request(request) =
                decode(message, &WsLimits::default()).map_err(|_| "decode request")?
            else {
                return Err("expected a request");
            };
            if request.method != METHOD_DOD_SNAPSHOT {
                return Err("unexpected method");
            }
            seen.push(request.params);
            let answer = serde_json::to_value(&snapshot).map_err(|_| "encode snapshot")?;
            server
                .send(
                    encode_response(&ok_response(request.id, answer))
                        .map_err(|_| "encode response")?,
                )
                .await
                .map_err(|_| "write response")?;
        }
        Ok(seen)
    }

    #[tokio::test]
    async fn dod_origin_and_history_send_nothing_to_an_older_host() -> Result<(), TestError> {
        let (port, server) =
            device_access_port(&[features::DOD_READ_V1, features::DOD_VERDICTS_V1]).await?;
        let peer = tokio::spawn(count_requests(server, None));
        for request in [
            dod::SnapshotRequest {
                include_origin: true,
                ..dod::SnapshotRequest::default()
            },
            dod::SnapshotRequest {
                history: Some(dod::HistoryRequest::default()),
                ..dod::SnapshotRequest::default()
            },
        ] {
            assert_eq!(
                port.dod_snapshot(request).await.err(),
                Some(PortError::Denied("DoD history not negotiated".into()))
            );
        }
        drop(port);
        assert_eq!(requests_of(peer).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn an_ordinary_dod_read_reaches_an_older_host_unchanged() -> Result<(), TestError> {
        let (port, server) = device_access_port(&[features::DOD_READ_V1]).await?;
        let snapshot = dod::Snapshot::no_assignments();
        let peer = tokio::spawn(dod_reads(server, snapshot.clone()));
        assert_eq!(
            port.dod_snapshot(dod::SnapshotRequest::default()).await?,
            snapshot
        );
        drop(port);
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), peer).await???;
        assert_eq!(seen, [serde_json::json!({})]);
        Ok(())
    }

    #[tokio::test]
    async fn negotiated_dod_origin_and_history_are_requested_once() -> Result<(), TestError> {
        let (port, server) =
            device_access_port(&[features::DOD_READ_V1, features::DOD_HISTORY_V1]).await?;
        let mut snapshot = dod::Snapshot::no_assignments();
        snapshot.history = Some(dod::HistoryPage {
            rows: Vec::new(),
            next_before: None,
            cursor_lost: false,
            total: 0,
            oldest_unix: None,
            unreadable_lines: 0,
            complete: true,
        });
        let peer = tokio::spawn(dod_reads(server, snapshot.clone()));
        let request = dod::SnapshotRequest {
            include_origin: true,
            history: Some(dod::HistoryRequest::default()),
            ..dod::SnapshotRequest::default()
        };
        assert_eq!(port.dod_snapshot(request).await?, snapshot);
        drop(port);
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), peer).await???;
        assert_eq!(
            seen,
            [serde_json::json!({"include_origin": true, "history": {}})]
        );
        Ok(())
    }

    /// The four changes; the reads are checked on their own.
    const CHANGES: [&str; 4] = [
        METHOD_PROJECT_CREATE,
        METHOD_PROJECT_MEMORY_UPDATE,
        METHOD_PROJECT_MEMORY_RELINK,
        METHOD_PROJECT_MEMORY_DELETE,
    ];

    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Done,
        Confirm,
        Unknown,
        Other,
    }

    fn notes() -> ProjectMemoryTarget {
        ProjectMemoryTarget {
            project_key: "notes".into(),
            instance_id: None,
        }
    }

    fn notes_id() -> Result<ProjectId, PortError> {
        ProjectId::parse(&"a1".repeat(16))
    }

    fn update_notes() -> Result<ProjectMemoryUpdateParams, PortError> {
        Ok(ProjectMemoryUpdateParams {
            target: notes(),
            project_id: Some(notes_id()?),
            expected_revision: 3,
            read_general: Some(true),
            include_unknown_origin: None,
            read_projects: None,
            released: None,
            sources: None,
            confirmation: None,
        })
    }

    /// The host's view of the project after a change from revision 3.
    fn isolated_notes() -> serde_json::Value {
        serde_json::json!({
            "project_key": "notes", "label": "Notes", "project_id": "a1".repeat(16),
            "part_id": "b2".repeat(32), "revision": 4, "state": "isolated",
            "settings": {"read_general": true, "include_unknown_origin": false,
                         "read_projects": false, "released": false}
        })
    }

    /// `memory` as the successful answer to `method`.
    fn done(method: &str, memory: &serde_json::Value) -> serde_json::Value {
        let result = if method == METHOD_PROJECT_CREATE {
            "created"
        } else {
            "applied"
        };
        serde_json::json!({"result": result, "memory": memory})
    }

    /// Call the change `method` once with a valid request.
    async fn change(port: &RemotePort, method: &str) -> Result<Outcome, PortError> {
        let change = match method {
            METHOD_PROJECT_CREATE => {
                let created = port
                    .project_create(ProjectCreateParams {
                        request_id: "r-1".into(),
                        name: "Notes".into(),
                        memory: ProjectMemoryChoice::Isolated,
                        read_general: true,
                        read_projects: false,
                        released: false,
                        instance_id: None,
                        confirmation: None,
                    })
                    .await?;
                return Ok(match created {
                    ProjectCreateResult::Created { .. } => Outcome::Done,
                    ProjectCreateResult::ConfirmationRequired { .. } => Outcome::Confirm,
                    ProjectCreateResult::Unknown => Outcome::Unknown,
                    ProjectCreateResult::Refused { .. } => Outcome::Other,
                });
            }
            METHOD_PROJECT_MEMORY_UPDATE => port.project_memory_update(update_notes()?).await?,
            METHOD_PROJECT_MEMORY_RELINK => {
                port.project_memory_relink(ProjectMemoryRelinkParams {
                    project_key: "notes".into(),
                    project_id: notes_id()?,
                    expected_revision: 3,
                    decision: ProjectFolderDecision::Moved,
                    confirmation: None,
                })
                .await?
            }
            METHOD_PROJECT_MEMORY_DELETE => {
                port.project_memory_delete(ProjectMemoryDeleteParams {
                    target: notes(),
                    project_id: notes_id()?,
                    part_id: PartId::parse(&"b2".repeat(32))?,
                    expected_revision: 3,
                    name: "Notes".into(),
                    delete_chats: false,
                    confirmation: None,
                })
                .await?
            }
            _ => return Err(PortError::NotFound),
        };
        Ok(match change {
            ProjectMemoryChange::Applied { .. } => Outcome::Done,
            ProjectMemoryChange::ConfirmationRequired { .. } => Outcome::Confirm,
            ProjectMemoryChange::Unknown => Outcome::Unknown,
            ProjectMemoryChange::Conflict { .. } | ProjectMemoryChange::Unavailable => {
                Outcome::Other
            }
        })
    }

    /// Outcome and number of requests of one change that is answered with
    /// `reply`.
    async fn change_answered(
        method: &'static str,
        reply: Result<serde_json::Value, i32>,
    ) -> Result<(Result<Outcome, PortError>, usize), TestError> {
        let (port, server) =
            port_granting(&[features::PROJECT_MEMORY_V1], ClientCaps::OPERATE).await?;
        let peer = tokio::spawn(count_calls(server, method, Some(reply)));
        let outcome = change(&port, method).await;
        drop(port);
        Ok((outcome, requests_of(peer).await?))
    }

    #[tokio::test]
    async fn project_memory_without_the_full_grant_sends_nothing() -> Result<(), TestError> {
        let grants: [(&[&str], ClientCaps); 2] = [
            (&[], ClientCaps::OPERATE),
            (&[features::PROJECT_MEMORY_V1], ClientCaps::OBSERVE),
        ];
        for (granted, caps) in grants {
            let (port, server) = port_granting(granted, caps).await?;
            let peer = tokio::spawn(count_calls(server, METHOD_PROJECT_CREATE, None));
            let denied = Some(PortError::Denied("project memory not negotiated".into()));
            for method in CHANGES {
                assert_eq!(change(&port, method).await.err(), denied, "{method}");
            }
            assert_eq!(port.project_memory(notes()).await.err(), denied);
            assert_eq!(port.project_memory_sources(notes()).await.err(), denied);
            drop(port);
            assert_eq!(requests_of(peer).await?, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_invalid_project_memory_request_is_not_sent() -> Result<(), TestError> {
        let (port, server) =
            port_granting(&[features::PROJECT_MEMORY_V1], ClientCaps::OPERATE).await?;
        let peer = tokio::spawn(count_calls(server, METHOD_PROJECT_MEMORY_GET, None));
        let invalid = Some(PortError::Protocol("invalid project memory request".into()));
        let nameless = || ProjectMemoryTarget {
            project_key: String::new(),
            instance_id: None,
        };
        assert_eq!(port.project_memory(nameless()).await.err(), invalid);
        assert_eq!(port.project_memory_sources(nameless()).await.err(), invalid);
        let mut unchanged = update_notes()?;
        unchanged.read_general = None;
        assert_eq!(port.project_memory_update(unchanged).await.err(), invalid);
        drop(port);
        assert_eq!(requests_of(peer).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_project_change_is_unknown_and_never_repeated_after_a_lost_connection()
    -> Result<(), TestError> {
        for method in CHANGES {
            let (port, server) =
                port_granting(&[features::PROJECT_MEMORY_V1], ClientCaps::OPERATE).await?;
            let peer = tokio::spawn(count_calls(server, method, None));
            assert_eq!(change(&port, method).await?, Outcome::Unknown, "{method}");
            // The connection is known to be dead now, so nothing is in doubt.
            assert!(change(&port, method).await.is_err(), "{method}");
            drop(port);
            assert_eq!(requests_of(peer).await?, 1, "{method}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_mismatching_answer_to_a_project_change_is_unknown() -> Result<(), TestError> {
        for method in CHANGES {
            let good = done(method, &isolated_notes());
            let (outcome, requests) = change_answered(method, Ok(good.clone())).await?;
            assert_eq!((outcome?, requests), (Outcome::Done, 1), "{method}");

            let mut empty = good;
            if let Some(answer) = empty.as_object_mut() {
                answer.remove("memory");
            }
            let mut foreign = isolated_notes();
            if method == METHOD_PROJECT_CREATE {
                // A new key is the host's choice, other settings are not.
                foreign["settings"]["released"] = serde_json::json!(true);
            } else {
                foreign["project_key"] = serde_json::json!("private");
            }
            let mut replies = vec![empty, done(method, &foreign), serde_json::json!(null)];
            if matches!(
                method,
                METHOD_PROJECT_MEMORY_UPDATE | METHOD_PROJECT_MEMORY_DELETE
            ) {
                let mut unchanged = isolated_notes();
                unchanged["revision"] = serde_json::json!(3);
                replies.push(done(method, &unchanged));
            }
            for reply in replies {
                let (outcome, requests) = change_answered(method, Ok(reply)).await?;
                assert_eq!((outcome?, requests), (Outcome::Unknown, 1), "{method}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_a_conclusive_refusal_of_a_project_change_is_an_error() -> Result<(), TestError> {
        for method in CHANGES {
            let (outcome, requests) = change_answered(method, Err(error_codes::DENIED)).await?;
            assert_eq!(outcome.err(), Some(PortError::Denied("refused".into())));
            assert_eq!(requests, 1, "{method}");
            let (outcome, requests) = change_answered(method, Err(error_codes::INTERNAL)).await?;
            assert_eq!((outcome?, requests), (Outcome::Unknown, 1), "{method}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_project_change_never_confirms_itself() -> Result<(), TestError> {
        let question = serde_json::json!({
            "result": "confirmation_required",
            "challenge": {"confirmation": "c3".repeat(32), "expires_at": "2026-12-22T00:00:00Z"}
        });
        for method in CHANGES {
            let (outcome, requests) = change_answered(method, Ok(question.clone())).await?;
            assert_eq!((outcome?, requests), (Outcome::Confirm, 1), "{method}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unreadable_project_memory_read_hides_the_answer() -> Result<(), TestError> {
        let unreadable = Some(PortError::Protocol("invalid project memory response".into()));
        let mut foreign = isolated_notes();
        foreign["project_key"] = serde_json::json!("private");
        let garbled = serde_json::json!({"project_key": "notes", "sources": "private"});
        for reply in [garbled.clone(), foreign] {
            let (port, server) =
                port_granting(&[features::PROJECT_MEMORY_V1], ClientCaps::OPERATE).await?;
            let peer = tokio::spawn(count_calls(
                server,
                METHOD_PROJECT_MEMORY_GET,
                Some(Ok(reply)),
            ));
            assert_eq!(port.project_memory(notes()).await.err(), unreadable);
            drop(port);
            assert_eq!(requests_of(peer).await?, 1);
        }
        let (port, server) =
            port_granting(&[features::PROJECT_MEMORY_V1], ClientCaps::OPERATE).await?;
        let peer = tokio::spawn(count_calls(
            server,
            METHOD_PROJECT_MEMORY_SOURCES,
            Some(Ok(garbled)),
        ));
        assert_eq!(port.project_memory_sources(notes()).await.err(), unreadable);
        drop(port);
        assert_eq!(requests_of(peer).await?, 1);
        Ok(())
    }

    fn graph_of(session: &str) -> Result<AgentGraph, serde_json::Error> {
        let root = GraphAgent {
            id: session.into(),
            parent: None,
            role: "root".into(),
            kind: AgentRunKind::Foreground,
            own_turn_active: true,
            terminal: None,
            task: None,
            started_at: None,
            job_work_id: None,
            last_milestone: None,
            tokens: None,
            tool_calls: None,
            model: None,
        };
        let checked_at = serde_json::from_value("2026-12-22T00:00:00Z".into())?;
        AgentGraph::build(checked_at, root, Vec::new(), None)
    }

    #[tokio::test]
    async fn an_agent_graph_is_only_asked_for_with_its_feature() -> Result<(), TestError> {
        let (port, server) = device_access_port(&[features::OVERVIEW]).await?;
        let peer = tokio::spawn(count_calls(server, METHOD_AGENT_GRAPH, None));
        let params = AgentGraphParams {
            session_id: SessionId::from_str("chat"),
            after: None,
        };
        assert_eq!(
            port.agent_graph(params).await.err(),
            Some(PortError::Denied("agent graph not negotiated".into()))
        );
        drop(port);
        assert_eq!(requests_of(peer).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn only_a_matching_agent_graph_is_accepted() -> Result<(), TestError> {
        let params = AgentGraphParams {
            session_id: SessionId::from_str("chat"),
            after: None,
        };
        let good = graph_of("chat")?;
        let unasked = good.clone().since(Some(&good.revision));
        let invalid = Some(PortError::Protocol("invalid agent graph response".into()));
        for (reply, error) in [
            (good, None),
            (graph_of("other")?, invalid.clone()),
            (unasked, invalid),
        ] {
            let (port, server) =
                device_access_port(&[features::OVERVIEW, features::AGENT_GRAPH_V1]).await?;
            let reply = serde_json::to_value(reply)?;
            let peer = tokio::spawn(count_calls(server, METHOD_AGENT_GRAPH, Some(Ok(reply))));
            assert_eq!(port.agent_graph(params.clone()).await.err(), error);
            drop(port);
            assert_eq!(requests_of(peer).await?, 1);
        }
        Ok(())
    }

    #[test]
    fn remote_errors_map_to_port_errors() {
        let error = PortError::from(RemoteError::NotImplemented("x"));
        assert!(matches!(error, PortError::Transport(_)));
        let error = PortError::from(RemoteError::Protocol("p".into()));
        assert!(matches!(error, PortError::Protocol(_)));
    }

    #[test]
    fn busy_code_maps_to_port_busy_not_transport() {
        let error = PortError::from_code(error_codes::BUSY, "synthetic reason".into());
        assert_eq!(error, PortError::Busy("synthetic reason".into()));
        assert!(!matches!(error, PortError::Transport(_)));
    }

    #[test]
    fn manage_method_names_are_wired() {
        let table = [
            (METHOD_COMMANDS_LIST, "commands.list"),
            (METHOD_COMMAND_RUN, "command.run"),
            (METHOD_CATALOG_GET, "catalog.get"),
            (METHOD_CONFIG_GET, "config.get"),
            (METHOD_CONFIG_SET, "config.set"),
            (METHOD_CONFIG_RESET, "config.reset"),
            (METHOD_SECRET_PUT, "secret.put"),
            (METHOD_STEPUP_CONFIRM, "stepup.confirm"),
            (METHOD_STEPUP_CANCEL, "stepup.cancel"),
        ];
        for (constant, name) in table {
            assert_eq!(constant, name);
        }
    }
}

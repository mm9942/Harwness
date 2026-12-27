//! Manual Local Assistant → ordinary on-device session actions.
//! Not part of the model's tool registry or private-room protocol.

use std::sync::{Arc, Weak};

use harw_protocol::session_wire::{RenameParams, SetProjectParams, features};

#[cfg(feature = "onion")]
pub use exposure::LocalSessionExposure;
#[cfg(feature = "local-host")]
mod memory;
#[cfg(feature = "local-host")]
pub(crate) use memory::review_sources_current;

use super::{
    BackendKind, ConnectionPhase, CoreState, Link, MobileCore, MobileError, link_supports_projects,
    parse_session_id,
};

/// Identifies the exact embedded host link. Never owns it and cannot
/// be retargeted to a remote connection or a replacement embedded host.
#[derive(uniffi::Object)]
pub struct LocalAssistantSessionAccess {
    link: Weak<Link>,
    stop_review: std::sync::atomic::AtomicBool,
    #[cfg(feature = "onion")]
    shared: Weak<super::Shared>,
    #[cfg(feature = "onion")]
    runtime: Option<tokio::runtime::Handle>,
}

#[derive(Default, uniffi::Record)]
pub struct MobileLocalMemoryPage {
    pub scanned: u32,
    pub skipped: u32,
    pub suggestions: Vec<String>,
    pub next_cursor: Option<String>,
    pub limited: bool,
    pub existing_keys: Vec<String>,
    pub suppressed: bool,
    /// Opaque version of the active profile, assignment and memory settings.
    pub revision: Option<String>,
    /// One source per ordinary chat excerpt. Never sent to a provider.
    pub sources: Vec<MobileLocalReviewSource>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileLocalReviewSource {
    pub session_id: String,
    pub snapshot: String,
}

#[uniffi::export]
impl LocalAssistantSessionAccess {
    /// Each scan holds a separate access. Stop its blocking transcript reads
    /// without shutting down the local host or affecting other visitors.
    pub fn cancel_memory_review(&self) {
        self.stop_review
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Finds suggestions in one already authorized local room segment.
#[uniffi::export]
pub fn local_memory_suggestions(
    messages: Vec<String>,
    saved: Vec<String>,
) -> MobileLocalMemoryPage {
    room_memory_suggestions(messages, saved, false)
}

/// Finds suggestions for an explicitly broader review of an authorized room segment.
#[uniffi::export]
pub fn local_broad_memory_suggestions(
    messages: Vec<String>,
    saved: Vec<String>,
) -> MobileLocalMemoryPage {
    room_memory_suggestions(messages, saved, true)
}

#[cfg(feature = "local-host")]
fn chat_review(saved: &[String], broader: bool) -> harw_memory::chat_review::ChatReview {
    let review = harw_memory::chat_review::ChatReview::excluding(saved);
    if broader { review.broader() } else { review }
}

fn room_memory_suggestions(
    messages: Vec<String>,
    saved: Vec<String>,
    broader: bool,
) -> MobileLocalMemoryPage {
    #[cfg(feature = "local-host")]
    {
        let mut review = chat_review(&saved, broader);
        for message in messages {
            review.observe(&message);
        }
        MobileLocalMemoryPage {
            scanned: 1,
            limited: review.limited(),
            existing_keys: review.existing().map(str::to_owned).collect(),
            suppressed: review.suppressed(),
            suggestions: review.finish(),
            ..MobileLocalMemoryPage::default()
        }
    }
    #[cfg(not(feature = "local-host"))]
    {
        let _ = (messages, saved, broader);
        MobileLocalMemoryPage {
            skipped: 1,
            limited: true,
            ..MobileLocalMemoryPage::default()
        }
    }
}

/// Exclusive cumulative ends for independently submitted broader-review prompts.
#[uniffi::export]
pub fn broad_memory_page_ends(excerpts: Vec<String>) -> Option<Vec<u32>> {
    #[cfg(feature = "local-host")]
    {
        harw_memory::chat_review::review_pages_with_context(
            &excerpts,
            crate::temporary_chat::REVIEW_SYSTEM_BYTES,
        )?
        .into_iter()
        .map(|page| u32::try_from(page.end).ok())
        .collect()
    }
    #[cfg(not(feature = "local-host"))]
    {
        let _ = excerpts;
        None
    }
}

/// A bounded prompt containing only prefiltered owner wording.
#[uniffi::export]
pub fn memory_review_prompt(excerpts: Vec<String>) -> Option<String> {
    #[cfg(feature = "local-host")]
    {
        harw_memory::chat_review::review_prompt(&excerpts)
            .filter(|prompt| prompt.len() + crate::temporary_chat::REVIEW_SYSTEM_BYTES <= 8192)
    }
    #[cfg(not(feature = "local-host"))]
    {
        let _ = excerpts;
        None
    }
}

/// A selection of the original excerpts. Generated text is never returned.
#[uniffi::export]
pub fn memory_review_selection(excerpts: Vec<String>, answer: String) -> Option<Vec<u32>> {
    #[cfg(feature = "local-host")]
    {
        harw_memory::chat_review::review_selection(&excerpts, &answer)?
            .into_iter()
            .map(|index| u32::try_from(index).ok())
            .collect()
    }
    #[cfg(not(feature = "local-host"))]
    {
        let _ = (excerpts, answer);
        None
    }
}

impl MobileCore {
    fn memory_page(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
        cursor: Option<String>,
        uia_id: String,
        saved: Vec<String>,
        broader: bool,
    ) -> Result<MobileLocalMemoryPage, MobileError> {
        #[cfg(feature = "local-host")]
        {
            self.scan_local_memory_page(access, cursor, uia_id, saved, broader)
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (access, cursor, uia_id, saved, broader);
            Err(MobileError::Session {
                detail: crate::local::LOCAL_HOST_UNAVAILABLE.into(),
            })
        }
    }
}

#[uniffi::export]
impl MobileCore {
    /// Reads one bounded page of ordinary, on-device conversations.
    pub fn local_assistant_memory_page(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
        cursor: Option<String>,
        uia_id: String,
        saved: Vec<String>,
    ) -> Result<MobileLocalMemoryPage, MobileError> {
        self.memory_page(access, cursor, uia_id, saved, false)
    }

    /// Reads one bounded page of ordinary, on-device conversations for a broader review.
    pub fn local_assistant_broad_memory_page(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
        cursor: Option<String>,
        uia_id: String,
        saved: Vec<String>,
    ) -> Result<MobileLocalMemoryPage, MobileError> {
        self.memory_page(access, cursor, uia_id, saved, true)
    }

    pub fn local_assistant_session_access(&self) -> Option<Arc<LocalAssistantSessionAccess>> {
        let state = self.shared.state();
        let link = state.active().ok()?;
        is_local(&state, &link).then(|| {
            Arc::new(LocalAssistantSessionAccess {
                link: Arc::downgrade(&link),
                stop_review: std::sync::atomic::AtomicBool::new(false),
                #[cfg(feature = "onion")]
                shared: Arc::downgrade(&self.shared),
                #[cfg(feature = "onion")]
                runtime: self
                    .runtime
                    .as_ref()
                    .map(|runtime| runtime.handle().clone()),
            })
        })
    }

    pub fn local_assistant_session_access_current(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
    ) -> bool {
        access
            .link
            .upgrade()
            .is_some_and(|link| is_local(&self.shared.state(), &link))
    }

    pub fn local_assistant_can_rename_session(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
    ) -> bool {
        access
            .link
            .upgrade()
            .is_some_and(|link| is_local(&self.shared.state(), &link) && can_rename(&link))
    }

    pub fn local_assistant_assign_existing_project(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
        session_id: String,
        project_key: String,
    ) -> Result<(), MobileError> {
        let session_id = parse_session_id(session_id)?;
        super::validate_existing_project_key(&project_key)?;
        let link = access.link.upgrade().ok_or(MobileError::Disconnected)?;
        if !is_local(&self.shared.state(), &link) {
            return Err(MobileError::Disconnected);
        }
        if !can_rename(&link)
            || !link
                .backend
                .features()
                .iter()
                .any(|name| name == features::EXISTING_PROJECT_ASSIGNMENT_V1)
        {
            return Err(MobileError::Denied {
                detail: "Existing project assignment not negotiated".into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            link.request(link.backend.port().set_existing_project(SetProjectParams {
                session_id,
                project_key,
            }))
            .await?;
            if !is_local(&shared.state(), &link) {
                return Err(MobileError::Disconnected);
            }
            Ok(())
        })
    }

    pub fn local_assistant_rename_session(
        &self,
        access: Arc<LocalAssistantSessionAccess>,
        session_id: String,
        title: String,
    ) -> Result<(), MobileError> {
        let session_id = parse_session_id(session_id)?;
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 200 || title.chars().any(char::is_control) {
            return Err(MobileError::Denied {
                detail: "Invalid local session title".into(),
            });
        }
        let title = title.to_owned();
        let link = access.link.upgrade().ok_or(MobileError::Disconnected)?;
        if !is_local(&self.shared.state(), &link) {
            return Err(MobileError::Disconnected);
        }
        if !can_rename(&link) {
            return Err(MobileError::Denied {
                detail: "The embedded host does not grant session rename".into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            // Ordinary host checks the selected session and permits the
            // metadata update. Its ordinary result does not leave Rust.
            link.request(
                link.backend
                    .port()
                    .rename(RenameParams { session_id, title }),
            )
            .await?;
            if !is_local(&shared.state(), &link) {
                return Err(MobileError::Disconnected);
            }
            Ok(())
        })
    }
}

fn is_local(state: &CoreState, link: &Arc<Link>) -> bool {
    state.phase == ConnectionPhase::Connected
        && state.profile.is_none()
        && state.same_link(link)
        && link.backend.kind() == BackendKind::Local
        && link.backend.granted().observe
}

fn can_rename(link: &Link) -> bool {
    link.backend.granted().steer && link_supports_projects(link)
}

/// What another device may see of one normal chat which runs on this phone.
/// Its only user is the remote diagnosis over Onion.
#[cfg(feature = "onion")]
pub(super) mod exposure {
    use std::{
        sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
        time::Duration,
    };

    use harw_protocol::{
        ApprovalKind, HostedState,
        endpoint::{
            ApprovalClass, DiagnosticOperation, DiagnosticStage, Observed, PendingApproval,
            SessionInspect, SessionOwner, WorkCounts,
        },
        session_wire::features,
    };
    use harw_types::{ApprovalId, SessionId};
    use tokio::runtime::Handle;
    use tokio_util::task::AbortOnDropHandle;

    use super::{LocalAssistantSessionAccess, is_local};
    use crate::{
        MobileAgent, MobileAgentState,
        core::{Link, Shared, now_ms},
        projection::SessionState,
    };

    /// For the list of the local host. Its state is unknown after that.
    const LIST_TIMEOUT: Duration = Duration::from_secs(2);

    /// Whether another device may see the state of one local session. It is
    /// never stored.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum ExposurePolicy {
        #[default]
        Hidden,
        Inspectable,
    }

    /// One normal session of the embedded host. Only an exact local link can
    /// make it, so a private room, a temporary chat or a session of a server
    /// never can. It dies with that link.
    #[derive(uniffi::Object)]
    pub struct LocalSessionExposure {
        shared: Weak<Shared>,
        link: Weak<Link>,
        runtime: Handle,
        session: SessionId,
        policy: Mutex<ExposurePolicy>,
    }

    #[uniffi::export]
    impl LocalAssistantSessionAccess {
        /// An open chat which this phone may write to. It stays hidden until a
        /// grant names it. `None` has no reason, so that a hidden session is
        /// not revealed.
        pub fn session_exposure(&self, session_id: String) -> Option<Arc<LocalSessionExposure>> {
            let session = SessionId::try_from_str(session_id).ok()?;
            let named = DiagnosticOperation::InspectV2 {
                session: session.clone(),
            };
            if !named.valid() {
                return None;
            }
            let runtime = self.runtime.clone()?;
            let link = self.link.upgrade()?;
            let shared = self.shared.upgrade()?;
            let open = {
                let state = shared.state();
                is_local(&state, &link)
                    && state
                        .sessions
                        .get(&session)
                        .is_some_and(SessionState::can_submit)
            };
            open.then(|| {
                Arc::new(LocalSessionExposure {
                    shared: self.shared.clone(),
                    link: self.link.clone(),
                    runtime,
                    session,
                    policy: Mutex::default(),
                })
            })
        }
    }

    impl LocalSessionExposure {
        pub(in crate::core) fn session(&self) -> &SessionId {
            &self.session
        }

        /// Whether the chat is still open on the same local host.
        pub(in crate::core) fn eligible(&self) -> bool {
            let (Some(shared), Some(link)) = (self.shared.upgrade(), self.link.upgrade()) else {
                return false;
            };
            let state = shared.state();
            is_local(&state, &link) && state.sessions.contains_key(&self.session)
        }

        /// False if the chat is gone. It stays hidden then.
        pub(in crate::core) fn expose(&self) -> bool {
            let eligible = self.eligible();
            if eligible {
                *self.policy() = ExposurePolicy::Inspectable;
            }
            eligible
        }

        pub(in crate::core) fn hide(&self) {
            *self.policy() = ExposurePolicy::Hidden;
        }

        /// Whether another device can read the chat now. A chat which its host
        /// has listed as closed is hidden, also while its window is open.
        pub(in crate::core) fn shown(&self) -> bool {
            self.inspectable() && self.eligible()
        }

        pub(in crate::core) fn inspectable(&self) -> bool {
            *self.policy() == ExposurePolicy::Inspectable
        }

        fn policy(&self) -> MutexGuard<'_, ExposurePolicy> {
            self.policy.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// The link while the chat may be read.
        fn readable(&self) -> Option<Arc<Link>> {
            if !self.inspectable() {
                return None;
            }
            let (shared, link) = (self.shared.upgrade()?, self.link.upgrade()?);
            let current = is_local(&shared.state(), &link);
            current.then_some(link)
        }

        /// The state of this one chat and the age of its last event. `None` if
        /// it may not be read. A slow list never ends the local connection.
        pub(in crate::core) async fn sample(&self) -> Option<(SessionInspect, Option<u64>)> {
            let link = self.readable()?;
            let list = self
                .runtime
                .spawn(async move { link.backend.port().list().await });
            let listed = tokio::time::timeout(LIST_TIMEOUT, AbortOnDropHandle::new(list)).await;
            let row = if let Ok(Ok(Ok(rows))) = listed {
                // Its title and model stay here.
                let row = rows
                    .into_iter()
                    .find(|row| row.session_id == self.session)?;
                if row.state == HostedState::Closed {
                    self.hide();
                    return None;
                }
                Some((row.state, row.attached > 0))
            } else {
                None
            };
            self.read(row)
        }

        fn read(&self, row: Option<(HostedState, bool)>) -> Option<(SessionInspect, Option<u64>)> {
            // Locked, paused or withdrawn while the list was read.
            let link = self.readable()?;
            let shared = self.shared.upgrade()?;
            let detail = {
                let state = shared.state();
                if !is_local(&state, &link) {
                    return None;
                }
                state
                    .sessions
                    .get(&self.session)
                    .and_then(|entry| Detail::of(entry, &self.session, link.backend.features()))
            };
            Some(describe(
                self.session.clone(),
                row,
                detail.as_ref(),
                now_ms(),
            ))
        }
    }

    #[derive(Clone)]
    enum Request {
        Nothing,
        /// There is one, but its kind is not known.
        Unnamed,
        Pending(PendingApproval),
    }

    /// The closed facts which the open window of the chat knows.
    #[derive(Clone)]
    struct Detail {
        turn: bool,
        answer: bool,
        reasoning: bool,
        request: Request,
        /// The window reports a gap, so no request does not prove that there
        /// is none.
        notice: bool,
        /// `None` without the frames which would report them.
        workers: Option<WorkCounts>,
        jobs: Option<WorkCounts>,
        /// Unix milliseconds of the last frame.
        event_ms: Option<i64>,
    }

    impl Detail {
        /// `None` while the window is not attached. What it shows is old then.
        fn of(entry: &SessionState, session: &SessionId, features: &[String]) -> Option<Self> {
            let shown = entry.snapshot(session, true);
            if !shown.online {
                return None;
            }
            let reports = |name: &str| features.iter().any(|feature| feature == name);
            let request = match shown.approvals.first() {
                None => Request::Nothing,
                Some(first) => ApprovalId::try_from_str(&first.id)
                    .ok()
                    .and_then(|id| {
                        let kind = approval_class(&entry.approval_request(&id)?.kind);
                        Some(Request::Pending(PendingApproval { id, kind }))
                    })
                    .unwrap_or(Request::Unnamed),
            };
            Some(Self {
                turn: shown.running_turn_id.is_some(),
                answer: shown.live_text.is_some(),
                reasoning: shown.live_reasoning.is_some(),
                request,
                notice: shown.detail.is_some(),
                workers: reports(features::CHILD_FRAMES).then(|| count_agents(&shown.agents)),
                jobs: reports(features::JOB_FRAMES)
                    .then(|| count_jobs(shown.jobs.iter().map(|job| job.state.as_str()))),
                event_ms: shown.last_sync_millis,
            })
        }

        /// The latest step of a running turn. Without its time it is unknown.
        fn progress(&self, age: Option<u64>) -> Observed<DiagnosticStage> {
            let stage = if !matches!(self.request, Request::Nothing) {
                DiagnosticStage::WaitingForApproval
            } else if self.answer {
                DiagnosticStage::AnswerProgress
            } else if self.reasoning {
                DiagnosticStage::ReasoningProgress
            } else if self.turn {
                DiagnosticStage::TurnStarted
            } else {
                return Observed::Unknown;
            };
            age.map_or(Observed::Unknown, |age_ms| Observed::Partial {
                value: stage,
                age_ms,
            })
        }
    }

    /// Read for this very answer.
    fn known<T>(value: T) -> Observed<T> {
        Observed::Known { value, age_ms: 0 }
    }

    /// The window keeps a bounded number of agents and jobs.
    fn counted(counts: Option<WorkCounts>) -> Observed<WorkCounts> {
        counts.map_or(Observed::Unknown, |value| Observed::Partial {
            value,
            age_ms: 0,
        })
    }

    fn approval_class(kind: &ApprovalKind) -> ApprovalClass {
        if kind.question_arguments().is_some() {
            return ApprovalClass::Question;
        }
        match kind {
            ApprovalKind::Exec { .. } => ApprovalClass::Command,
            ApprovalKind::Patch { .. } => ApprovalClass::Patch,
            ApprovalKind::DynamicTool { .. } => ApprovalClass::Tool,
        }
    }

    fn count_agents(agents: &[MobileAgent]) -> WorkCounts {
        let mut counts = WorkCounts::default();
        for agent in agents {
            if agent.id == crate::mission::ROOT_ID {
                continue;
            }
            let count = match agent.state {
                MobileAgentState::Running => &mut counts.running,
                MobileAgentState::Waiting => &mut counts.waiting,
                MobileAgentState::Done => &mut counts.done,
                MobileAgentState::Failed => &mut counts.failed,
            };
            *count = count.saturating_add(1);
        }
        counts
    }

    /// The names of the session host. Another one is not counted.
    fn count_jobs<'a>(states: impl IntoIterator<Item = &'a str>) -> WorkCounts {
        let mut counts = WorkCounts::default();
        for state in states {
            let count = match state {
                "running" => &mut counts.running,
                "waiting" | "queued" | "blocked" => &mut counts.waiting,
                "done" | "succeeded" => &mut counts.done,
                "failed" | "timed_out" | "cancelled" => &mut counts.failed,
                _ => continue,
            };
            *count = count.saturating_add(1);
        }
        counts
    }

    fn stage(
        state: Option<&HostedState>,
        detail: Option<&Detail>,
        age: Option<u64>,
    ) -> Observed<DiagnosticStage> {
        let (Some(state), Some(detail)) = (state, detail) else {
            return Observed::Unknown;
        };
        known(match state {
            HostedState::Running => return detail.progress(age),
            // An input which waits behind a turn replaces the state of it.
            HostedState::Queued { .. } if detail.turn => return detail.progress(age),
            HostedState::WaitingForApproval => DiagnosticStage::WaitingForApproval,
            HostedState::WaitingForChild => DiagnosticStage::WaitingForChild,
            HostedState::Queued { .. } => DiagnosticStage::Queued,
            HostedState::Idle => DiagnosticStage::Idle,
            HostedState::Interrupted => DiagnosticStage::TurnAborted,
            HostedState::Failed => DiagnosticStage::TurnFailed,
            HostedState::Closed => DiagnosticStage::EndOfStream,
        })
    }

    fn approval(
        state: Option<&HostedState>,
        detail: Option<&Detail>,
    ) -> Observed<Option<PendingApproval>> {
        match (detail, state) {
            (Some(detail), state) => match &detail.request {
                Request::Pending(pending) => known(Some(pending.clone())),
                Request::Nothing
                    if !detail.notice
                        && state.is_some_and(|state| *state != HostedState::WaitingForApproval) =>
                {
                    known(None)
                }
                Request::Nothing | Request::Unnamed => Observed::Unknown,
            },
            (None, _) => Observed::Unknown,
        }
    }

    /// `row` is what the local host has just listed, `detail` what the open
    /// window knows. Anything missing stays unknown and is never zero.
    fn describe(
        session: SessionId,
        row: Option<(HostedState, bool)>,
        detail: Option<&Detail>,
        now: u64,
    ) -> (SessionInspect, Option<u64>) {
        let (state, attached) = row.unzip();
        let age = detail
            .and_then(|detail| detail.event_ms)
            .and_then(|at| u64::try_from(at).ok())
            .and_then(|at| now.checked_sub(at));
        let inspect = SessionInspect {
            session,
            owner: SessionOwner::Device,
            observed_at: now.max(1),
            attached: attached.map_or(Observed::Unknown, known),
            stage: stage(state.as_ref(), detail, age),
            approval: approval(state.as_ref(), detail),
            state: state.map_or(Observed::Unknown, known),
            workers: counted(detail.and_then(|detail| detail.workers)),
            jobs: counted(detail.and_then(|detail| detail.jobs)),
            // This phone does not measure them.
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        };
        (inspect, age)
    }

    #[cfg(test)]
    pub(in crate::core) mod tests {
        use std::collections::HashMap;

        use harw_protocol::{
            FrameSource, PortError, PortFuture, SessionFrame, SessionPort,
            endpoint::WaitReason,
            session_wire::{
                ApprovalRespondParams, AttachAck, AttachParams, ClientCaps, CreateParams, Cursor,
                FrameEnvelope, HelloAck, HelloParams, HistoryParams, InterruptParams,
                RespondResult, SESSION_WIRE_MINOR, SessionSummary, SetEffortParams, SetModeParams,
                SetModelParams, SubmitParams, SubmitResult,
            },
        };
        use harw_types::TurnId;
        use tokio::sync::{Semaphore, watch};
        use tokio_util::sync::CancellationToken;

        use super::*;
        use crate::{ConnectionPhase, MobileCore, backend::Backend};

        type TestResult = Result<(), Box<dyn std::error::Error>>;

        const NOW: u64 = 1_700_000_000_000;

        /// Lists its chats, or fails without an answer.
        struct Port(Mutex<Option<Vec<SessionSummary>>>);

        macro_rules! refused {
            ($($name:ident: $params:ty => $reply:ty,)+) => {
                $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
                    Box::pin(async { Err(PortError::NotFound) })
                })+
            };
        }

        impl SessionPort for Port {
            fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
                let rows = self
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                Box::pin(async move { rows.ok_or(PortError::NotFound) })
            }
            refused! {
                hello: HelloParams => HelloAck,
                create: CreateParams => SessionSummary,
                attach: AttachParams => (AttachAck, Box<dyn FrameSource>),
                detach: SessionId => (),
                history: HistoryParams => Vec<FrameEnvelope>,
                submit: SubmitParams => SubmitResult,
                resume: SessionId => (),
                close: SessionId => (),
                interrupt: InterruptParams => (),
                respond: ApprovalRespondParams => RespondResult,
                set_model: SetModelParams => (),
                set_mode: SetModeParams => (),
                set_effort: SetEffortParams => (),
            }
        }

        fn row(id: &SessionId, state: HostedState) -> SessionSummary {
            SessionSummary {
                session_id: id.clone(),
                title: Some("private title".into()),
                tenant: None,
                state,
                attached: 1,
                updated_at: jiff::Timestamp::UNIX_EPOCH,
                model: Some("private model".into()),
            }
        }

        /// Replace the connection of `core` with a local host and open `chats`.
        pub(in crate::core) fn open_chats(core: &MobileCore, chats: &[&str]) -> TestResult {
            serve(core, chats).map(|_| ())
        }

        fn serve(
            core: &MobileCore,
            chats: &[&str],
        ) -> Result<Arc<Port>, Box<dyn std::error::Error>> {
            let ids = chats
                .iter()
                .map(|id| SessionId::try_from_str(*id))
                .collect::<Result<Vec<_>, _>>()?;
            let rows = ids.iter().map(|id| row(id, HostedState::Idle)).collect();
            let port = Arc::new(Port(Mutex::new(Some(rows))));
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![features::CHILD_FRAMES.into()],
                host_epoch: 1,
                granted: ClientCaps::OPERATE,
            };
            let serving: Arc<dyn SessionPort> = port.clone();
            let mut state = core.shared.state();
            state.stop("replaced");
            state.sessions.clear();
            state.phase = ConnectionPhase::Connected;
            state.link = Some(Arc::new(Link {
                overview_id: format!("visit-{}", chats.len()),
                backend: Backend::local(serving, ack, Box::new(())),
                stop: CancellationToken::new(),
                failure: watch::channel(None).0,
                attaching: Semaphore::new(1),
                dod: None,
            }));
            let head = Cursor {
                generation: 0,
                durable: 1,
                live: 0,
            };
            for id in ids {
                let mut entry = SessionState::default();
                entry.attached(
                    &AttachAck {
                        session: row(&id, HostedState::Idle),
                        granted: ClientCaps::OPERATE,
                        head,
                        replay_from: head,
                        host_epoch: 1,
                    },
                    true,
                );
                entry.observe(&FrameEnvelope {
                    session_id: id.clone(),
                    cursor: head,
                    frame: SessionFrame::Presence {
                        attached: Vec::new(),
                    },
                });
                state.sessions.insert(id, entry);
            }
            Ok(port)
        }

        fn phone() -> Result<Arc<MobileCore>, Box<dyn std::error::Error>> {
            let material = crate::generate_identity("Phone".into())?;
            Ok(MobileCore::new(material.private_key, "Phone".into())?)
        }

        /// The exposure of one open chat of [`open_chats`].
        pub(in crate::core) fn exposed(
            core: &MobileCore,
            id: &str,
        ) -> Option<Arc<LocalSessionExposure>> {
            core.local_assistant_session_access()?
                .session_exposure(id.into())
        }

        #[test]
        fn only_an_open_chat_of_a_local_host_can_be_exposed() -> TestResult {
            let core = phone()?;
            assert!(exposed(&core, "chat").is_none());
            serve(&core, &["chat"])?;
            for id in ["", "other", "a\u{202e}b"] {
                assert!(exposed(&core, id).is_none());
            }
            // Not attached yet, or read-only.
            let unread = SessionId::try_from_str("unread")?;
            core.shared
                .state()
                .sessions
                .insert(unread, SessionState::default());
            assert!(exposed(&core, "unread").is_none());

            let access = core.local_assistant_session_access().ok_or("access")?;
            let chat = access.session_exposure("chat".into()).ok_or("exposure")?;
            assert!(chat.eligible() && !chat.inspectable());
            assert!(chat.expose() && chat.inspectable());
            chat.hide();
            assert!(!chat.inspectable());
            // The chat was left.
            core.shared.state().sessions.clear();
            assert!(!chat.eligible() && !chat.expose() && !chat.inspectable());
            assert!(access.session_exposure("chat".into()).is_none());

            // Another local host is another visit, also with the same chat.
            serve(&core, &["chat"])?;
            let chat = exposed(&core, "chat").ok_or("exposure")?;
            serve(&core, &["chat", "second"])?;
            assert!(!chat.eligible() && !chat.expose());
            Ok(())
        }

        #[test]
        fn a_sample_needs_the_policy_and_names_no_content() -> TestResult {
            let core = phone()?;
            let port = serve(&core, &["chat"])?;
            let chat = exposed(&core, "chat").ok_or("exposure")?;
            let runtime = core.runtime.as_ref().ok_or("runtime")?;
            let sample = || runtime.block_on(chat.sample());
            let list = |rows| *port.0.lock().unwrap_or_else(PoisonError::into_inner) = rows;
            assert!(sample().is_none());
            assert!(chat.expose());
            let (inspect, age) = sample().ok_or("sample")?;
            assert!(inspect.valid() && age.is_some());
            assert_eq!(inspect.owner, SessionOwner::Device);
            assert_eq!(inspect.state, known(HostedState::Idle));
            assert_eq!(inspect.attached, known(true));
            assert_eq!(inspect.approval, known(None));
            assert_eq!(inspect.workers, counted(Some(WorkCounts::default())));
            // This host does not report jobs.
            assert_eq!(inspect.jobs, Observed::Unknown);
            assert!(!serde_json::to_string(&inspect)?.contains("private"));

            // A failed list leaves the state unknown and the link alive.
            list(None);
            let (inspect, _) = sample().ok_or("sample")?;
            assert_eq!(inspect.state, Observed::Unknown);
            assert_eq!(inspect.attached, Observed::Unknown);
            assert!(chat.eligible());

            // Left, but still running on the phone.
            let id = SessionId::try_from_str("chat")?;
            core.shared
                .state()
                .sessions
                .insert(id.clone(), SessionState::default());
            list(Some(vec![row(&id, HostedState::Queued { depth: 2 })]));
            let (inspect, age) = sample().ok_or("sample")?;
            assert_eq!(inspect.state, known(HostedState::Queued { depth: 2 }));
            assert_eq!(inspect.stage, Observed::Unknown);
            assert_eq!(inspect.workers, Observed::Unknown);
            assert_eq!(age, None);

            list(Some(Vec::new()));
            assert!(sample().is_none() && chat.inspectable());
            list(Some(vec![row(&id, HostedState::Closed)]));
            assert!(chat.shown());
            assert!(sample().is_none() && !chat.inspectable());
            // Its window is still open, but nobody can read it.
            assert!(chat.eligible() && !chat.shown());
            Ok(())
        }

        fn quiet() -> Detail {
            Detail {
                turn: false,
                answer: false,
                reasoning: false,
                request: Request::Nothing,
                notice: false,
                workers: None,
                jobs: None,
                event_ms: Some(1_699_999_988_000),
            }
        }

        fn described(
            state: Option<HostedState>,
            detail: Option<&Detail>,
            now: u64,
        ) -> Result<(SessionInspect, Option<u64>), Box<dyn std::error::Error>> {
            let (inspect, age) = describe(
                SessionId::try_from_str("chat")?,
                state.map(|state| (state, false)),
                detail,
                now,
            );
            assert!(inspect.valid());
            Ok((inspect, age))
        }

        #[test]
        fn every_state_has_its_stage_and_reason() -> TestResult {
            use DiagnosticStage as Stage;
            use WaitReason as Reason;
            for (state, stage, reason) in [
                (HostedState::Idle, Stage::Idle, None),
                (
                    HostedState::WaitingForApproval,
                    Stage::WaitingForApproval,
                    Some(Reason::Approval),
                ),
                (
                    HostedState::WaitingForChild,
                    Stage::WaitingForChild,
                    Some(Reason::Child),
                ),
                (
                    HostedState::Queued { depth: 3 },
                    Stage::Queued,
                    Some(Reason::Queue),
                ),
                (
                    HostedState::Interrupted,
                    Stage::TurnAborted,
                    Some(Reason::Interrupted),
                ),
                (HostedState::Failed, Stage::TurnFailed, Some(Reason::Failed)),
            ] {
                let (inspect, age) = described(Some(state.clone()), Some(&quiet()), NOW)?;
                assert_eq!(inspect.state, known(state));
                assert_eq!(inspect.stage, known(stage));
                assert_eq!(age, Some(12_000));
                assert_eq!(inspect.wait_reason(age), reason);
            }

            let turn = Detail {
                turn: true,
                ..quiet()
            };
            for (detail, stage) in [
                (turn.clone(), Stage::TurnStarted),
                (
                    Detail {
                        reasoning: true,
                        ..turn.clone()
                    },
                    Stage::ReasoningProgress,
                ),
                (
                    Detail {
                        reasoning: true,
                        answer: true,
                        ..turn.clone()
                    },
                    Stage::AnswerProgress,
                ),
            ] {
                for state in [HostedState::Running, HostedState::Queued { depth: 1 }] {
                    let (inspect, _) = described(Some(state), Some(&detail), NOW)?;
                    assert_eq!(
                        inspect.stage,
                        Observed::Partial {
                            value: stage,
                            age_ms: 12_000,
                        }
                    );
                }
            }
            let (inspect, age) = described(Some(HostedState::Running), Some(&turn), NOW)?;
            assert_eq!(inspect.wait_reason(age), Some(Reason::NoProgress));
            let (inspect, _) = described(Some(HostedState::Running), Some(&quiet()), NOW)?;
            assert_eq!(inspect.stage, Observed::Unknown);
            Ok(())
        }

        #[test]
        fn a_missing_fact_is_unknown_and_never_zero_or_none() -> TestResult {
            for detail in [None, Some(&quiet())] {
                let (inspect, _) = described(None, detail, NOW)?;
                assert_eq!(inspect.state, Observed::Unknown);
                assert_eq!(inspect.attached, Observed::Unknown);
                assert_eq!(inspect.stage, Observed::Unknown);
                assert_eq!(inspect.approval, Observed::Unknown);
                assert_eq!(inspect.workers, Observed::Unknown);
                assert_eq!(inspect.jobs, Observed::Unknown);
                assert_eq!(inspect.provider_class, Observed::Unknown);
                assert_eq!(inspect.provider_stage, Observed::Unknown);
            }
            let turn = Detail {
                turn: true,
                ..quiet()
            };
            let undated = Detail {
                event_ms: None,
                ..turn.clone()
            };
            // Never seen, a clock set back and an unreadable clock.
            for (detail, now) in [(&undated, NOW), (&turn, 1_699_999_987_999), (&turn, 0)] {
                let (inspect, age) = described(Some(HostedState::Running), Some(detail), now)?;
                assert_eq!(age, None);
                assert_eq!(inspect.stage, Observed::Unknown);
                assert_eq!(inspect.wait_reason(age), None);
            }
            Ok(())
        }

        #[test]
        fn a_request_is_named_only_by_its_id_and_kind() -> TestResult {
            let turn_id = TurnId::try_from_str("turn")?;
            let tool = |name: &str| ApprovalKind::DynamicTool {
                turn_id: turn_id.clone(),
                tool_name: name.into(),
                arguments: serde_json::Value::Null,
            };
            for (kind, class) in [
                (
                    ApprovalKind::Exec {
                        turn_id: turn_id.clone(),
                        command: vec!["private".into()],
                        cwd: "/private".into(),
                        reasoning: None,
                    },
                    ApprovalClass::Command,
                ),
                (
                    ApprovalKind::Patch {
                        turn_id: turn_id.clone(),
                        changes: HashMap::new(),
                    },
                    ApprovalClass::Patch,
                ),
                (tool("other"), ApprovalClass::Tool),
                (tool("ask_user"), ApprovalClass::Question),
            ] {
                assert_eq!(approval_class(&kind), class);
            }

            let read = |state, detail: &Detail| {
                described(state, Some(detail), NOW).map(|(inspect, _)| inspect.approval)
            };
            let pending = PendingApproval {
                id: ApprovalId::try_from_str("approval")?,
                kind: ApprovalClass::Question,
            };
            let mut detail = quiet();
            assert_eq!(read(Some(HostedState::Running), &detail)?, known(None));
            let waiting = Some(HostedState::WaitingForApproval);
            assert_eq!(read(waiting, &detail)?, Observed::Unknown);
            detail.notice = true;
            let unproven = read(Some(HostedState::Running), &detail)?;
            assert_eq!(unproven, Observed::Unknown);
            detail.request = Request::Unnamed;
            let unnamed = read(Some(HostedState::Running), &detail)?;
            assert_eq!(unnamed, Observed::Unknown);
            detail.request = Request::Pending(pending.clone());
            assert_eq!(read(None, &detail)?, known(Some(pending)));
            Ok(())
        }

        #[test]
        fn agents_and_jobs_are_counted_by_state() {
            let agent = |id: &str, state| MobileAgent {
                id: id.into(),
                parent: None,
                role: "private".into(),
                model: None,
                state,
                current_tool: None,
                started_ms: 0,
                tool_calls: 0,
            };
            assert_eq!(
                count_agents(&[
                    agent(crate::mission::ROOT_ID, MobileAgentState::Running),
                    agent("a", MobileAgentState::Running),
                    agent("b", MobileAgentState::Waiting),
                    agent("c", MobileAgentState::Done),
                    agent("d", MobileAgentState::Failed),
                ]),
                WorkCounts {
                    running: 1,
                    waiting: 1,
                    done: 1,
                    failed: 1,
                }
            );
            assert_eq!(
                count_jobs([
                    "running",
                    "queued",
                    "blocked",
                    "succeeded",
                    "timed_out",
                    "x"
                ]),
                WorkCounts {
                    running: 1,
                    waiting: 2,
                    done: 1,
                    failed: 1,
                }
            );
        }
    }
}

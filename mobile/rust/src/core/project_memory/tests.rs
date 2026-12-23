use std::collections::VecDeque;

use harw_protocol::project_memory::{
    PartId, ProjectConfirmation, ProjectCreateParams, ProjectCreateResult, ProjectId,
    ProjectMemoryBadge, ProjectMemoryChallenge, ProjectMemoryChange, ProjectMemoryDeleteParams,
    ProjectMemoryName, ProjectMemoryRelinkParams, ProjectMemorySettings, ProjectMemoryState,
    ProjectMemoryUpdateParams, ProjectMemoryView,
};
use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachAck, AttachParams, ClientCaps, CreateParams, FrameEnvelope,
    HelloAck, HelloParams, HistoryParams, InterruptParams, RespondResult, SESSION_WIRE_MINOR,
    SessionSummary, SetEffortParams, SetModeParams, SetModelParams, SubmitParams, SubmitResult,
    features,
};
use harw_protocol::{FrameSource, PortFuture, SessionPort};
use harw_types::SessionId;
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::backend::Backend;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const KEY: &str = "project-key";

/// Records the changes it gets and answers each with the next queued reply.
#[derive(Default)]
struct Port {
    created: Mutex<Vec<ProjectCreateParams>>,
    updated: Mutex<Vec<ProjectMemoryUpdateParams>>,
    deleted: Mutex<Vec<ProjectMemoryDeleteParams>>,
    relinked: Mutex<Vec<ProjectMemoryRelinkParams>>,
    create_replies: Mutex<VecDeque<Result<ProjectCreateResult, PortError>>>,
    change_replies: Mutex<VecDeque<Result<ProjectMemoryChange, PortError>>>,
}

fn lock<T>(slot: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hello() -> HelloAck {
    HelloAck {
        wire_minor: SESSION_WIRE_MINOR,
        features: vec![features::PROJECT_MEMORY_V1.into()],
        host_epoch: 1,
        granted: ClientCaps::OPERATE,
    }
}

macro_rules! refused {
    ($($name:ident: $params:ty => $reply:ty,)+) => {
        $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
            Box::pin(async { Err(PortError::NotFound) })
        })+
    };
}

impl Port {
    fn next_change(&self) -> PortFuture<'_, ProjectMemoryChange> {
        let reply = lock(&self.change_replies).pop_front();
        Box::pin(async move { reply.unwrap_or(Err(PortError::NotFound)) })
    }
}

impl SessionPort for Port {
    fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async { Ok(hello()) })
    }
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn project_create(&self, params: ProjectCreateParams) -> PortFuture<'_, ProjectCreateResult> {
        lock(&self.created).push(params);
        let reply = lock(&self.create_replies).pop_front();
        Box::pin(async move { reply.unwrap_or(Err(PortError::NotFound)) })
    }
    fn project_memory_update(
        &self,
        params: ProjectMemoryUpdateParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        lock(&self.updated).push(params);
        self.next_change()
    }
    fn project_memory_relink(
        &self,
        params: ProjectMemoryRelinkParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        lock(&self.relinked).push(params);
        self.next_change()
    }
    fn project_memory_delete(
        &self,
        params: ProjectMemoryDeleteParams,
    ) -> PortFuture<'_, ProjectMemoryChange> {
        lock(&self.deleted).push(params);
        self.next_change()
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

fn link(port: &Arc<Port>) -> Arc<Link> {
    let port: Arc<dyn SessionPort> = port.clone();
    Arc::new(Link {
        overview_id: "visit".into(),
        backend: Backend::local(port, hello(), Box::new(())),
        stop: CancellationToken::new(),
        failure: watch::channel(None).0,
        attaching: Semaphore::new(1),
        dod: None,
    })
}

fn project_id() -> String {
    "a".repeat(32)
}

fn part_id() -> String {
    "b".repeat(64)
}

fn token() -> Result<ProjectConfirmation, PortError> {
    ProjectConfirmation::parse(&"c".repeat(64))
}

fn challenge() -> Result<ProjectMemoryChallenge, PortError> {
    Ok(ProjectMemoryChallenge {
        confirmation: token()?,
        expires_at: jiff::Timestamp::UNIX_EPOCH,
    })
}

fn isolated(released: bool) -> MobileNewProject {
    MobileNewProject {
        request_id: "request-1".into(),
        name: "Garden".into(),
        isolated: true,
        read_general: false,
        read_projects: false,
        released,
    }
}

fn view(revision: u64, released: bool) -> Result<ProjectMemoryView, PortError> {
    Ok(ProjectMemoryView {
        project_key: KEY.into(),
        label: "Garden".into(),
        instance_id: None,
        project_id: Some(ProjectId::parse(&project_id())?),
        part_id: Some(PartId::parse(&part_id())?),
        revision,
        state: ProjectMemoryState::Isolated,
        settings: Some(ProjectMemorySettings {
            read_general: false,
            include_unknown_origin: false,
            read_projects: false,
            released,
        }),
        selected: Vec::new(),
        unknown_origin_entries: None,
    })
}

fn release() -> MobileProjectMemoryEdit {
    MobileProjectMemoryEdit {
        project_key: KEY.into(),
        project_id: Some(project_id()),
        expected_revision: 3,
        read_general: None,
        include_unknown_origin: None,
        read_projects: None,
        released: Some(true),
        sources: None,
    }
}

#[test]
fn a_missing_value_stays_unknown() -> TestResult {
    let badge: MobileProjectMemoryBadge = ProjectMemoryBadge {
        state: ProjectMemoryState::Unavailable,
        project_id: None,
        part_id: None,
        settings: None,
        learned_in: None,
    }
    .into();
    assert_eq!(badge.state, MobileProjectMemoryState::Unavailable);
    assert!(badge.settings.is_none());

    let mut wire = view(3, true)?;
    wire.unknown_origin_entries = Some(0);
    let counted: MobileProjectMemory = wire.clone().into();
    assert_eq!(counted.unknown_origin_entries, Some(0));
    assert!(counted.settings.is_some_and(|settings| settings.released));
    wire.unknown_origin_entries = None;
    wire.settings = None;
    wire.state = ProjectMemoryState::Locked;
    let locked: MobileProjectMemory = wire.into();
    assert!(locked.unknown_origin_entries.is_none() && locked.settings.is_none());
    assert_eq!(locked.state, MobileProjectMemoryState::Locked);
    Ok(())
}

#[test]
fn the_project_that_new_knowledge_goes_to_is_shown_cleaned() {
    let badge = |learned_in: Option<(&str, &str)>| -> MobileProjectMemoryBadge {
        ProjectMemoryBadge {
            state: ProjectMemoryState::Ordinary,
            project_id: None,
            part_id: None,
            settings: None,
            learned_in: learned_in.map(|(project_key, label)| ProjectMemoryName {
                project_key: project_key.into(),
                label: label.into(),
            }),
        }
        .into()
    };
    let shown = |key: &str, label: &str| badge(Some((key, label))).learned_in;

    assert_eq!(shown(KEY, "Garden").as_deref(), Some("Garden"));
    assert_eq!(shown(KEY, " Gar\nden\u{202e} ").as_deref(), Some("Garden"));
    assert_eq!(shown(KEY, &"a".repeat(200)), Some("a".repeat(80)));
    assert_eq!(shown(KEY, " \n ").as_deref(), Some(KEY));
    assert_eq!(shown(" ", ""), None);
    assert_eq!(badge(None).learned_in, None);
    assert!(!format!("{:?}", badge(Some((KEY, "Garden")))).contains("Garden"));
}

#[test]
fn unknown_wire_values_stay_unknown() -> TestResult {
    let state: ProjectMemoryState = serde_json::from_str("\"from_a_newer_host\"")?;
    assert_eq!(
        MobileProjectMemoryState::from(state),
        MobileProjectMemoryState::Unknown
    );
    let reason: wire::ProjectCreateRefusal = serde_json::from_str("\"from_a_newer_host\"")?;
    assert_eq!(
        MobileProjectCreateRefusal::from(reason),
        MobileProjectCreateRefusal::Unknown
    );
    Ok(())
}

#[test]
fn only_a_definite_refusal_is_an_error() {
    let detail = || "x".to_owned();
    let settled = |error, closed| settle(Err(error), closed, 0_u8, |_| Ok(()));
    for error in [
        MobileError::Disconnected,
        MobileError::Transport { detail: detail() },
        MobileError::Ambiguous { detail: detail() },
        MobileError::Internal { detail: detail() },
        MobileError::Connect { detail: detail() },
    ] {
        assert!(matches!(settled(error, false), Ok(0)));
    }
    assert!(matches!(settled(MobileError::Revoked, true), Ok(0)));
    assert!(matches!(
        settled(MobileError::Revoked, false),
        Err(MobileError::Revoked)
    ));
    for closed in [false, true] {
        assert!(matches!(
            settled(MobileError::Denied { detail: detail() }, closed),
            Err(MobileError::Denied { .. })
        ));
        assert!(matches!(
            settled(MobileError::Busy { detail: detail() }, closed),
            Err(MobileError::Busy { .. })
        ));
        assert!(matches!(
            settled(MobileError::Session { detail: detail() }, closed),
            Err(MobileError::Session { .. })
        ));
    }
    assert!(matches!(settle(Ok(1_u8), false, 0, |_| Ok(())), Ok(1)));
    let mismatch = |_: &u8| Err(PortError::Protocol("x".into()));
    assert!(matches!(settle(Ok(1_u8), false, 0, mismatch), Ok(0)));
}

#[test]
fn requests_address_no_assistant_and_no_chats() -> TestResult {
    let create = create_params(isolated(true))?;
    assert!(create.instance_id.is_none() && create.confirmation.is_none());
    let update = update_params(release())?;
    assert!(update.target.instance_id.is_none() && update.confirmation.is_none());
    let delete = delete_params(KEY.into(), &project_id(), &part_id(), 3, "Garden".into())?;
    assert!(delete.target.instance_id.is_none() && !delete.delete_chats);

    // Normal memory has no switches, and an update needs a change.
    let mut normal = isolated(true);
    normal.isolated = false;
    assert!(create_params(normal).is_err());
    let mut unchanged = release();
    unchanged.released = None;
    assert!(update_params(unchanged).is_err());
    let mut epoch = release();
    epoch.sources = Some(vec![MobileProjectSourceSelection {
        project_id: "d".repeat(32),
        release_epoch: 0,
    }]);
    assert!(update_params(epoch).is_err());
    Ok(())
}

#[tokio::test]
async fn a_confirmation_repeats_the_same_request_only_when_told() -> TestResult {
    let port = Arc::new(Port::default());
    let link = link(&port);
    let sent = AtomicBool::new(false);
    lock(&port.create_replies).push_back(Ok(ProjectCreateResult::ConfirmationRequired {
        challenge: challenge()?,
    }));
    let asked = send_create(&link, &sent, create_params(isolated(true))?).await?;
    let MobileProjectCreateOutcome::ConfirmationRequired { confirmation } = asked else {
        return Err("no confirmation".into());
    };
    assert_eq!(lock(&port.created).len(), 1);

    let Some(PendingRequest::Create(held)) =
        confirmation.take().and_then(|pending| pending.on(&link))
    else {
        return Err("no held request".into());
    };
    let first = lock(&port.created).first().cloned().ok_or("nothing sent")?;
    assert!(first.confirmation.is_none());
    assert!(
        held == ProjectCreateParams {
            confirmation: Some(token()?),
            ..first
        }
    );
    // Spent: a second tap finds nothing, and nothing else was sent.
    assert!(confirmation.take().is_none());
    assert_eq!(lock(&port.created).len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_change_keeps_its_kind_and_its_connection() -> TestResult {
    let port = Arc::new(Port::default());
    let first = link(&port);
    let sent = AtomicBool::new(false);
    for _ in 0..3 {
        lock(&port.change_replies).push_back(Ok(ProjectMemoryChange::ConfirmationRequired {
            challenge: challenge()?,
        }));
    }
    let mut held = Vec::new();
    for change in [
        MemoryChange::Update(update_params(release())?),
        MemoryChange::Relink(relink_params(
            KEY.into(),
            &project_id(),
            3,
            MobileProjectFolderDecision::PartOf,
        )?),
        MemoryChange::Delete(delete_params(
            KEY.into(),
            &project_id(),
            &part_id(),
            3,
            "Garden".into(),
        )?),
    ] {
        let asked = send_change(&first, &sent, change).await?;
        let MobileProjectMemoryOutcome::ConfirmationRequired { confirmation } = asked else {
            return Err("no confirmation".into());
        };
        held.push(confirmation.take().ok_or("nothing held")?);
    }
    let mut held = held.into_iter();
    let expected = Some(token()?);
    assert!(matches!(
        held.next().and_then(|pending| pending.on(&first)),
        Some(PendingRequest::Memory(MemoryChange::Update(params)))
            if params.confirmation == expected && params.released == Some(true)
    ));
    // Another connection, also one of the same visit, spends nothing.
    let second = link(&port);
    assert!(
        held.next()
            .is_some_and(|pending| pending.on(&second).is_none())
    );
    let last = held.next().ok_or("nothing held")?;
    drop(first);
    assert!(last.on(&second).is_none());
    assert_eq!(lock(&port.updated).len(), 1);
    assert_eq!(lock(&port.relinked).len(), 1);
    assert_eq!(lock(&port.deleted).len(), 1);
    Ok(())
}

#[tokio::test]
async fn an_impossible_or_lost_answer_is_unknown_and_sent_once() -> TestResult {
    let port = Arc::new(Port::default());
    let sent = AtomicBool::new(false);
    // The revision did not grow, so this cannot be the answer.
    lock(&port.change_replies).push_back(Ok(ProjectMemoryChange::Applied {
        memory: Box::new(view(3, true)?),
    }));
    lock(&port.change_replies).push_back(Err(PortError::Transport("host error".into())));
    for _ in 0..2 {
        let update = MemoryChange::Update(update_params(release())?);
        let outcome = send_change(&link(&port), &sent, update).await?;
        assert!(matches!(outcome, MobileProjectMemoryOutcome::Unknown));
    }
    assert_eq!(lock(&port.updated).len(), 2);

    lock(&port.create_replies).push_back(Ok(ProjectCreateResult::Created {
        memory: Box::new(view(1, false)?),
        session_id: None,
    }));
    let create = create_params(isolated(true))?;
    let outcome = send_create(&link(&port), &sent, create).await?;
    assert!(matches!(outcome, MobileProjectCreateOutcome::Unknown));
    assert_eq!(lock(&port.created).len(), 1);
    Ok(())
}

#[tokio::test]
async fn answers_reach_the_app_unchanged() -> TestResult {
    let port = Arc::new(Port::default());
    let sent = AtomicBool::new(false);
    lock(&port.create_replies).push_back(Ok(ProjectCreateResult::Created {
        memory: Box::new(view(1, false)?),
        session_id: None,
    }));
    let outcome = send_create(&link(&port), &sent, create_params(isolated(false))?).await?;
    assert!(matches!(
        outcome,
        MobileProjectCreateOutcome::Created { memory, session_id: None } if memory.project_key == KEY
    ));

    lock(&port.create_replies).push_back(Ok(ProjectCreateResult::Refused {
        reason: wire::ProjectCreateRefusal::KnownParent,
        existing: Some(ProjectMemoryName {
            project_key: "other".into(),
            label: "Other".into(),
        }),
    }));
    let outcome = send_create(&link(&port), &sent, create_params(isolated(false))?).await?;
    assert!(matches!(
        outcome,
        MobileProjectCreateOutcome::Refused {
            reason: MobileProjectCreateRefusal::KnownParent,
            existing_key: Some(key),
            existing_label: Some(label),
        } if key == "other" && label == "Other"
    ));

    lock(&port.change_replies).push_back(Ok(ProjectMemoryChange::Conflict { revision: 4 }));
    let update = MemoryChange::Update(update_params(release())?);
    let outcome = send_change(&link(&port), &sent, update).await?;
    assert!(matches!(
        outcome,
        MobileProjectMemoryOutcome::Conflict { revision: 4 }
    ));
    Ok(())
}

#[tokio::test]
async fn a_closed_connection_or_a_refusal_changes_nothing() -> TestResult {
    let port = Arc::new(Port::default());
    let sent = AtomicBool::new(false);
    let closed = link(&port);
    closed.stop.cancel();
    let result = send_create(&closed, &sent, create_params(isolated(false))?).await;
    assert!(matches!(result, Err(MobileError::Disconnected)));
    assert!(!sent.load(Ordering::Acquire));

    lock(&port.change_replies).push_back(Err(PortError::Busy("a chat is running".into())));
    let open = link(&port);
    let delete = delete_params(KEY.into(), &project_id(), &part_id(), 3, "Garden".into())?;
    let result = send_change(&open, &sent, MemoryChange::Delete(delete)).await;
    assert!(matches!(result, Err(MobileError::Busy { .. })));
    // The refusal does not end the connection.
    assert!(sent.load(Ordering::Acquire) && !open.stop.is_cancelled());
    Ok(())
}

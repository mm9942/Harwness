//! Verbindung des Web-Servers zum laufenden Sitzungs-Host.
//!
//! # Verantwortungsbereich
//! [`HostLink`] erfüllt [`SessionHostLink`] über den vorhandenen lokalen
//! Socket des Sitzungs-Hosts (`harw session serve`). Der Host erkennt diesen
//! Prozess an seiner UID und entscheidet jeden Aufruf mit dieser Identität.
//! Diese Datei liest und reicht weiter; sie schreibt nie in einen
//! Genehmigungsspeicher und vergleicht keine Actor-Namen.
//!
//! # Verbindung
//! Jeder Aufruf öffnet eine eigene Verbindung und beendet sie sofort wieder:
//! der Host nimmt nur wenige zugleich an, und solange dieser Server an einem
//! Chat hängt, erscheint er dort als anwesend. Die UID der Gegenstelle wird
//! geprüft, bevor ein Byte geschrieben ist. Verlangt wird nur das Leserecht,
//! für eine Antwort zusätzlich `approve`, für Projekte (`super::projects`)
//! zusätzlich `steer`, nie Verwalten. Für Projekte bleibt eine Verbindung bis
//! zur zweiten Bestätigung des Besitzers offen.
//!
//! # Antworten
//! `approval.respond` trägt keinen Chat. Deshalb sucht
//! [`HostLink::answer`] die Anfrage zuerst in genau dem genannten Chat. Die
//! Antwort wird höchstens einmal gesendet; ohne lesbare Quittung ist das
//! Ergebnis [`HostLinkError::Uncertain`].
//!
//! # Protokoll
//! Ins Log kommt nur die Fehlerklasse, nie Kennungen, Titel, Fragetexte,
//! Kommentare oder der Pfad des Sockets.

use std::cmp::Reverse;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_operations::context::tenant_admits;
use harw_protocol::agent_tree::AgentGraphParams;
use harw_protocol::approvals::APPROVAL_REPLAY_INCOMPLETE_NOTICE;
use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachParams, RespondResult, SessionSummary, features,
};
use harw_protocol::{
    ApprovalRequest, ClientCaps, FrameSource, HostedState, PortError, SessionEvent, SessionFrame,
    SessionPort, StreamProfile,
};
use harw_session_remote::{ConnectOptions, RemotePort};
use harw_types::{
    APPROVAL_TIMEOUT_REASON, ApprovalActor, ApprovalId, ItemId, ReviewDecision, SessionId, TenantId,
};
use harw_web::security::{
    HostAgents, HostAnswer, HostAnswerOutcome, HostChat, HostFuture, HostGraph, HostLinkError,
    HostPending, HostPendingRequest, SessionHostLink,
};
use jiff::Timestamp;
use tokio::net::UnixStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, timeout, timeout_at};

use crate::session_serve::SessionServeConfig;

/// Frist für alles Lesen eines Aufrufs, einschließlich Verbindungsaufbau.
const READ_DEADLINE: Duration = Duration::from_secs(10);

/// Frist für die Quittung einer gesendeten Antwort.
const ANSWER_DEADLINE: Duration = Duration::from_secs(15);

/// Gleichzeitige Verbindungen dieses Servers. Der Host teilt seine Plätze mit
/// Terminal und Telefon.
const MAX_CONNECTIONS: usize = 2;

/// Höchstzahl der Chats, die `pending_approvals` durchsucht.
const MAX_SEARCHED_CHATS: usize = 64;

/// Höchstzahl der Chats in `agents`.
const MAX_LISTED_CHATS: usize = 100;

/// Name dieses Clients beim Host.
const CLIENT_LABEL: &str = "Harw web";

type Result<T, E = HostLinkError> = std::result::Result<T, E>;

/// Der laufende Sitzungs-Host des aktiven Profils (siehe Moduldoku).
#[derive(Clone)]
pub(crate) struct HostLink {
    socket: PathBuf,
    slots: Arc<Semaphore>,
}

impl HostLink {
    /// Der Host des aktiven Profils unter `home`. Ob er läuft, zeigt erst ein
    /// Aufruf. `None` mit einer Warnung, wenn das Profil nicht auflösbar ist.
    pub(crate) fn for_home(home: &Path, cwd: &Path) -> Option<Self> {
        let name = harw_home::active_profile_name(home);
        let Ok(profile) = harw_home::profile_dir(home, &name) else {
            tracing::warn!("Das aktive Profil ist nicht auflösbar; laufende Chats fehlen im Web");
            return None;
        };
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
        let config =
            SessionServeConfig::for_profile(home, cwd, &profile, None, runtime_dir.as_deref());
        Some(Self::with_socket(config.socket))
    }

    /// Der Host hinter genau diesem Socket.
    pub(crate) fn with_socket(socket: PathBuf) -> Self {
        Self {
            socket,
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        }
    }

    pub(super) async fn connect(&self, caps: ClientCaps, wanted: &[&str]) -> Result<Connection> {
        let slot = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .map_err(|_| HostLinkError::Unavailable)?;
        let stream =
            UnixStream::connect(&self.socket)
                .await
                .map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                        HostLinkError::NoHost
                    }
                    _ => HostLinkError::Unavailable,
                })?;
        // Vor dem ersten Byte: nur der eigene Host darf den Aufruf lesen.
        let peer = stream.peer_cred().map_err(|_| HostLinkError::Unavailable)?;
        if peer.uid() != own_uid() {
            return Err(HostLinkError::Unavailable);
        }
        let mut options = ConnectOptions::new(CLIENT_LABEL);
        options.requested_caps = Some(caps);
        options.features = wanted.iter().map(|name| (*name).to_owned()).collect();
        let connection = harw_session_remote::conn::connect_io(stream, options)
            .await
            .map_err(|_| HostLinkError::Unavailable)?;
        let host = Connection {
            port: RemotePort::new(connection),
            _slot: slot,
        };
        let granted = host.port.connection().hello_ack().granted;
        if !granted.observe || (caps.approve && !granted.approve) {
            return Err(HostLinkError::Refused);
        }
        Ok(host)
    }

    async fn pending(&self, tenant: Option<TenantId>) -> Result<HostPending> {
        let deadline = Instant::now() + READ_DEADLINE;
        let opened = async {
            let host = self
                .connect(ClientCaps::OBSERVE, &[features::PROJECTS])
                .await?;
            let chats = host.chats(tenant.as_ref()).await?;
            Ok::<_, HostLinkError>((host, chats))
        };
        let (host, mut chats) = within(deadline, opened).await?;
        chats.retain(|chat| chat.state != HostedState::Closed);
        let total = chats.len();
        let actor = ApprovalActor::Operator {
            id: format!("uid:{}", own_uid()),
        };
        let mut pending = HostPending::default();
        let mut searched = 0;
        for chat in chats.into_iter().take(MAX_SEARCHED_CHATS) {
            let session = chat.session_id;
            let Ok(replay) = timeout_at(deadline, host.replay(&session)).await else {
                // Dieser und alle weiteren Chats zählen als nicht durchsucht.
                pending.incomplete = true;
                break;
            };
            let replay = replay?;
            searched += 1;
            pending.incomplete |= replay.incomplete;
            let now = Timestamp::now();
            pending.requests.extend(
                replay
                    .open
                    .into_iter()
                    .filter(|request| request.timeout_at > now)
                    .map(|request| pending_request(&session, &actor, request)),
            );
        }
        pending.unsearched_chats = u64::try_from(total - searched).unwrap_or(u64::MAX);
        Ok(pending)
    }

    async fn answer(
        &self,
        tenant: Option<TenantId>,
        answer: HostAnswer,
    ) -> Result<HostAnswerOutcome> {
        let deadline = Instant::now() + READ_DEADLINE;
        let request_id = ApprovalId::from_str(answer.request.as_str());
        let found = async {
            let caps = ClientCaps {
                approve: true,
                ..ClientCaps::OBSERVE
            };
            let host = self.connect(caps, &[features::PROJECTS]).await?;
            let chats = host.chats(tenant.as_ref()).await?;
            let hosted = chats
                .iter()
                .any(|chat| chat.session_id == answer.session && chat.state != HostedState::Closed);
            if !hosted {
                return Ok::<_, HostLinkError>(None);
            }
            let replay = host.replay(&answer.session).await?;
            Ok(replay.find(&request_id)?.map(|request| (host, request)))
        };
        let Some((host, request)) = within(deadline, found).await? else {
            return Ok(HostAnswerOutcome::NotHeld);
        };
        check_answer(&request, &answer, Timestamp::now())?;
        let params = ApprovalRespondParams {
            request_id,
            decision: answer.decision,
            reason: answer.comment,
        };
        // Genau einmal. Ab hier ist jedes Ergebnis ohne Quittung unklar.
        match timeout(ANSWER_DEADLINE, host.port.respond(params)).await {
            Ok(result) => answer_outcome(result),
            Err(_) => Err(HostLinkError::Uncertain),
        }
    }

    async fn graph(
        &self,
        tenant: Option<TenantId>,
        session: Option<SessionId>,
        after: Option<String>,
    ) -> Result<HostAgents> {
        let wanted = [
            features::PROJECTS,
            features::OVERVIEW,
            features::AGENT_GRAPH_V1,
        ];
        let host = self.connect(ClientCaps::OBSERVE, &wanted).await?;
        let mut chats = host.chats(tenant.as_ref()).await?;
        let graph = match session {
            None => None,
            // In der ungekürzten Liste: ein fremder Chat ist wie ein unbekannter.
            Some(session) if !chats.iter().any(|chat| chat.session_id == session) => {
                return Err(HostLinkError::NotFound);
            }
            Some(session_id) => Some(host.agent_graph(session_id, after).await?),
        };
        let chats_truncated = chats.len() > MAX_LISTED_CHATS;
        chats.truncate(MAX_LISTED_CHATS);
        Ok(HostAgents {
            chats: chats.into_iter().map(hosted_chat).collect(),
            chats_truncated,
            graph,
        })
    }
}

impl SessionHostLink for HostLink {
    fn serves(&self, uid: u32) -> bool {
        uid == own_uid()
    }

    fn pending_approvals(&self, tenant: Option<TenantId>) -> HostFuture<'_, HostPending> {
        Box::pin(async move { logged(self.pending(tenant).await) })
    }

    fn answer_approval(
        &self,
        tenant: Option<TenantId>,
        answer: HostAnswer,
    ) -> HostFuture<'_, HostAnswerOutcome> {
        let link = self.clone();
        Box::pin(async move {
            // Eigener Task: bricht der Browser ab, wird die Quittung trotzdem gelesen.
            let sent = tokio::spawn(async move { link.answer(tenant, answer).await });
            logged(sent.await.unwrap_or(Err(HostLinkError::Uncertain)))
        })
    }

    fn agents(
        &self,
        tenant: Option<TenantId>,
        session: Option<SessionId>,
        after: Option<String>,
    ) -> HostFuture<'_, HostAgents> {
        Box::pin(async move {
            let deadline = Instant::now() + READ_DEADLINE;
            logged(within(deadline, self.graph(tenant, session, after)).await)
        })
    }
}

/// Eine Verbindung samt ihrem Platz; beide enden mit diesem Wert.
pub(super) struct Connection {
    pub(super) port: RemotePort,
    _slot: OwnedSemaphorePermit,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.port.connection().abort_transport();
    }
}

impl Connection {
    /// Die Chats, die dieser Mandant sehen darf, wartende und laufende zuerst.
    async fn chats(&self, tenant: Option<&TenantId>) -> Result<Vec<SessionSummary>> {
        let chats = self
            .port
            .list()
            .await
            .map_err(|_| HostLinkError::Unavailable)?;
        Ok(visible_chats(chats, tenant))
    }

    /// Liest die offenen Anfragen eines Chats und trennt sich wieder von ihm.
    ///
    /// # Errors
    /// [`HostLinkError::Unavailable`], wenn die Verbindung beendet ist. Lässt
    /// sich nur dieser Chat nicht lesen, ist das Ergebnis unvollständig.
    async fn replay(&self, session: &SessionId) -> Result<Replay> {
        let attached = self
            .port
            .attach(AttachParams {
                session_id: session.clone(),
                from: None,
                profile: StreamProfile::Compact,
                tail_items: 0,
            })
            .await;
        let replay = match attached {
            Ok((_, mut frames)) => {
                let replay = Replay::read(frames.as_mut()).await;
                drop(frames);
                // Die Anwesenheit endet spätestens mit der Verbindung.
                let _ = self.port.detach(session.clone()).await;
                replay
            }
            Err(_) => Replay {
                incomplete: true,
                ..Replay::default()
            },
        };
        if replay.incomplete
            && self
                .port
                .connection()
                .check_session_link(READ_DEADLINE)
                .is_err()
        {
            return Err(HostLinkError::Unavailable);
        }
        Ok(replay)
    }

    async fn agent_graph(&self, session_id: SessionId, after: Option<String>) -> Result<HostGraph> {
        let granted = &self.port.connection().hello_ack().features;
        if !granted.iter().any(|name| name == features::AGENT_GRAPH_V1) {
            return Ok(HostGraph::Unsupported);
        }
        let graph = self
            .port
            .agent_graph(AgentGraphParams { session_id, after })
            .await
            .map_err(|error| match error {
                PortError::NotFound => HostLinkError::NotFound,
                PortError::Denied(_) | PortError::Revoked => HostLinkError::Refused,
                _ => HostLinkError::Unavailable,
            })?;
        serde_json::to_value(graph)
            .map(HostGraph::Graph)
            .map_err(|_| HostLinkError::Unavailable)
    }
}

/// Was der Host beim Anhängen über offene Anfragen eines Chats sagt.
#[derive(Default)]
struct Replay {
    open: Vec<ApprovalRequest>,
    resolved: Vec<ApprovalId>,
    incomplete: bool,
}

impl Replay {
    /// Liest bis `Presence`: davor stehen alle offenen Anfragen.
    async fn read(frames: &mut dyn FrameSource) -> Self {
        let mut replay = Self::default();
        loop {
            let Ok(Some(envelope)) = frames.next().await else {
                replay.incomplete = true;
                return replay;
            };
            if replay.take(envelope.frame) {
                return replay;
            }
        }
    }

    /// Nimmt ein Frame auf; `true` heißt, dass keines mehr gebraucht wird.
    fn take(&mut self, frame: SessionFrame) -> bool {
        match frame {
            SessionFrame::ApprovalRequested(request) => {
                self.open.retain(|open| open.id != request.id);
                self.open.push(request);
            }
            SessionFrame::ApprovalResolved { request_id, .. } => {
                self.open.retain(|open| open.id != request_id);
                self.resolved.push(request_id);
            }
            SessionFrame::Session(SessionEvent::SessionError { message, .. })
                if message == APPROVAL_REPLAY_INCOMPLETE_NOTICE =>
            {
                self.incomplete = true;
            }
            SessionFrame::Presence { .. } => return true,
            SessionFrame::Lagged { .. }
            | SessionFrame::Resync { .. }
            | SessionFrame::Revoked
            | SessionFrame::HostDraining { .. } => {
                self.incomplete = true;
                return true;
            }
            _ => {}
        }
        false
    }

    /// Die Anfrage `id`; `None` nur, wenn der Host sie sicher nicht hält.
    fn find(self, id: &ApprovalId) -> Result<Option<ApprovalRequest>> {
        if self.resolved.contains(id) {
            return Err(HostLinkError::Closed);
        }
        match self.open.into_iter().find(|open| open.id == *id) {
            Some(request) => Ok(Some(request)),
            None if self.incomplete => Err(HostLinkError::Unavailable),
            None => Ok(None),
        }
    }
}

fn own_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Eine Lesephase mit Frist. Vor ihrem Ende wurde nichts mit Wirkung gesendet.
async fn within<T>(deadline: Instant, read: impl Future<Output = Result<T>>) -> Result<T> {
    timeout_at(deadline, read)
        .await
        .unwrap_or(Err(HostLinkError::Unavailable))
}

/// Meldet Störungen; ein fehlender Host und eine Ablehnung sind keine.
fn logged<T>(result: Result<T>) -> Result<T> {
    if let Err(error @ (HostLinkError::Unavailable | HostLinkError::Uncertain)) = &result {
        tracing::warn!(?error, "Der Sitzungs-Host lieferte kein lesbares Ergebnis");
    }
    result
}

/// Filtert nach Mandant und ordnet: wartend, laufend, ruhend, geschlossen;
/// darin die zuletzt geänderten zuerst.
fn visible_chats(mut chats: Vec<SessionSummary>, tenant: Option<&TenantId>) -> Vec<SessionSummary> {
    chats.retain(|chat| tenant_admits(tenant, chat.tenant.as_ref()));
    chats.sort_by_key(|chat| {
        let rank = match chat.state {
            HostedState::WaitingForApproval => 0,
            HostedState::Running | HostedState::Queued { .. } | HostedState::WaitingForChild => 1,
            HostedState::Idle | HostedState::Interrupted | HostedState::Failed => 2,
            HostedState::Closed => 3,
        };
        (rank, Reverse(chat.updated_at))
    });
    chats
}

fn hosted_chat(chat: SessionSummary) -> HostChat {
    let state = serde_json::to_value(&chat.state)
        .ok()
        .and_then(|value| value.get("state")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    HostChat {
        id: chat.session_id,
        title: chat.title,
        state,
        updated_at: chat.updated_at,
    }
}

/// Die Entscheidungen, die das Web anbieten darf. Eine Frage braucht eine
/// Antwort im Chat; hier lässt sie sich nur ablehnen.
fn offered(request: &ApprovalRequest) -> Vec<ReviewDecision> {
    let question = request.kind.question_arguments().is_some();
    request
        .decisions
        .iter()
        .copied()
        .filter(|decision| !question || *decision == ReviewDecision::Rejected)
        .collect()
}

fn pending_request(
    session: &SessionId,
    actor: &ApprovalActor,
    request: ApprovalRequest,
) -> HostPendingRequest {
    HostPendingRequest {
        request: ItemId::from_str(request.id.as_str()),
        session: session.clone(),
        call_id: request.work_id.as_str().to_owned(),
        actor: actor.clone(),
        issued_at: request.requested_at,
        expires_at: request.timeout_at,
        decisions: offered(&request),
        question: request.kind.question_arguments().is_some(),
        summary: request.summary,
    }
}

/// Prüft vor dem Senden, was der Host ohnehin ablehnen würde.
fn check_answer(request: &ApprovalRequest, answer: &HostAnswer, now: Timestamp) -> Result<()> {
    if request.timeout_at <= now {
        return Err(HostLinkError::Closed);
    }
    // Der Kommentar eines Zeitablaufs gehört nur dem Host.
    if !offered(request).contains(&answer.decision)
        || answer.comment.as_deref() == Some(APPROVAL_TIMEOUT_REASON)
    {
        return Err(HostLinkError::Refused);
    }
    Ok(())
}

/// Übersetzt die Quittung einer gesendeten Antwort.
fn answer_outcome(result: Result<RespondResult, PortError>) -> Result<HostAnswerOutcome> {
    match result {
        Ok(RespondResult::Resolved) => Ok(HostAnswerOutcome::Resolved {
            actor: ApprovalActor::Operator {
                id: format!("uid:{}", own_uid()),
            },
        }),
        Ok(RespondResult::AlreadyResolved { .. } | RespondResult::Expired)
        | Err(PortError::NotFound) => Err(HostLinkError::Closed),
        Ok(RespondResult::Denied { .. })
        | Err(PortError::Denied(_) | PortError::Busy(_) | PortError::Revoked) => {
            Err(HostLinkError::Refused)
        }
        Err(PortError::Transport(_) | PortError::Protocol(_) | PortError::ToolRefused { .. }) => {
            Err(HostLinkError::Uncertain)
        }
    }
}

#[cfg(test)]
mod tests;

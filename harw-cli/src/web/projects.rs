//! Projekte und ihr Gedächtnis auf der Webseite, über den Sitzungs-Host.
//!
//! # Verantwortungsbereich
//! [`Projects`] erfüllt [`BrowserProjects`]: lesen, eine Änderung als Vorschau
//! zeigen und sie erst nach einer Bestätigung senden. Alles geht über die
//! vorhandene Verbindung [`HostLink`]; diese Datei liest und schreibt nie
//! selbst in der Projektregistry. Verlangt werden nur Lesen und Steuern, nie
//! `approve` oder `control`.
//!
//! # Vorschau vor dem Senden
//! Der Host fragt nur bei Erweiterungen, beim Neuverbinden und beim Löschen
//! nach. Alles andere wirkt mit dem ersten Senden. Deshalb liest eine Vorschau
//! nur, und erst [`ProjectRequest::Confirm`] sendet, ohne Zeichen des Hosts.
//! Fragt der Host nach, ist das eine zweite Vorschau derselben Wirkung mit
//! eigener Bestätigung. Diese Datei beantwortet eine Nachfrage nie von selbst.
//!
//! # Eine Nachfrage gehört zu einer Verbindung
//! Das Zeichen gilt nur auf der Verbindung, die es bekam, und nur für dieselbe
//! Anfrage. Beide bleiben deshalb bis zur zweiten Bestätigung liegen. Eine
//! gehaltene Verbindung belegt einen der wenigen Plätze beim Host: es gibt
//! höchstens eine offene Vorschau, und ihr Ablauf beendet die Verbindung.
//!
//! # Höchstens einmal
//! Eine Bestätigung nimmt die Vorschau zuerst heraus und sendet dann einmal, in
//! einer eigenen Task, damit ein geschlossener Browser sie nicht abschneidet.
//! Ein Ergebnis ohne lesbare Antwort ist `unknown` und wird nie wiederholt.
//!
//! # Antworten
//! Jede Antwort ist ein Objekt mit `state`, gleich als Text und als `data`.
//! Texte des Hosts kommen nicht vor. `null` heißt überall „nicht bekannt“.
//!
//! # Protokoll
//! Ins Log kommt nur das Zustandswort, nie Namen, Schlüssel, Kennungen oder
//! Zeichen.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harw_operations::OpOutput;
use harw_operations::operation::OpFuture;
use harw_protocol::project_memory::{
    self, ProjectConfirmation, ProjectCreateParams, ProjectCreateRefusal, ProjectCreateResult,
    ProjectMemoryChallenge, ProjectMemoryChange, ProjectMemoryDeleteParams,
    ProjectMemoryRelinkParams, ProjectMemorySource, ProjectMemoryTarget, ProjectMemoryUpdateParams,
    ProjectMemoryView,
};
use harw_protocol::session_wire::{ProjectSummary, ProjectsParams, features};
use harw_protocol::{ClientCaps, PortError, SessionPort};
use harw_web::projects::{BrowserProjects, ProjectRequest};
use harw_web::security::{HostLinkError, SessionHostLink};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep_until, timeout};

use super::host_link::{Connection, HostLink};

mod draft;
use draft::Draft;

/// Frist für alles Lesen einer Anfrage, einschließlich Verbindungsaufbau.
const READ_DEADLINE: Duration = Duration::from_secs(10);

/// Frist für die Antwort auf eine gesendete Änderung.
const SEND_DEADLINE: Duration = Duration::from_secs(60);

/// Wie lange eine Vorschau bestätigt werden kann.
const PREVIEW_LIFETIME: Duration = Duration::from_secs(300);

/// Höchste Lebensdauer einer Nachfrage, wie beim Host.
const CHALLENGE_LIFETIME: Duration = Duration::from_secs(120);

/// So viel früher endet eine Nachfrage hier, damit das Senden noch ankommt.
const CHALLENGE_MARGIN: Duration = Duration::from_secs(5);

const PAGE_ROWS: u32 = 200;
const MAX_PAGES: usize = 3;

const OFFLINE: State = "offline";
const DENIED: State = "denied";
const INVALID: State = "invalid";
const UNAVAILABLE: State = "unavailable";
const UNSUPPORTED: State = "unsupported";
const CHANGED: State = "changed";
const UNKNOWN: State = "unknown";
const EXPIRED: State = "review_expired";

/// Das Zustandswort einer Antwort ohne weitere Angaben.
type State = &'static str;

type Result<T, E = State> = std::result::Result<T, E>;

/// Eine offene Verbindung zum Host. Sie endet mit diesem Wert.
trait Line: Send + Sync {
    fn port(&self) -> &dyn SessionPort;
}

impl Line for Connection {
    fn port(&self) -> &dyn SessionPort {
        &self.port
    }
}

type LineFuture<'a> = Pin<Box<dyn Future<Output = Result<Box<dyn Line>>> + Send + 'a>>;

/// Der Weg zum Host. Getrennt, damit Tests Gesendetes mitlesen können.
trait Door: Send + Sync {
    fn serves(&self, uid: u32) -> bool;

    /// Eine neue Verbindung, auf der der Host Projekte mit eigenem Gedächtnis
    /// anbietet.
    fn open(&self) -> LineFuture<'_>;
}

impl Door for HostLink {
    fn serves(&self, uid: u32) -> bool {
        SessionHostLink::serves(self, uid)
    }

    fn open(&self) -> LineFuture<'_> {
        Box::pin(async move {
            let caps = ClientCaps {
                steer: true,
                ..ClientCaps::OBSERVE
            };
            let host = self
                .connect(caps, &[features::PROJECTS, features::PROJECT_MEMORY_V1])
                .await
                .map_err(|error| match error {
                    HostLinkError::NoHost => "no_host",
                    HostLinkError::Refused => DENIED,
                    _ => OFFLINE,
                })?;
            if !project_memory::negotiated(host.port.connection().hello_ack()) {
                return Err(UNSUPPORTED);
            }
            Ok(Box::new(host) as Box<dyn Line>)
        })
    }
}

/// Eine Änderung, wie sie gesendet wird. Das Zeichen des Hosts fehlt hier
/// immer; nur [`send`] ergänzt es.
enum Change {
    Create(ProjectCreateParams),
    Update(ProjectMemoryUpdateParams),
    Relink(ProjectMemoryRelinkParams),
    Delete(ProjectMemoryDeleteParams),
}

impl Change {
    fn kind(&self) -> &'static str {
        match self {
            Self::Create(_) => "create",
            Self::Update(_) => "update",
            Self::Relink(_) => "relink",
            Self::Delete(_) => "delete",
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::Create(params) => params.validate(),
            Self::Update(params) => params.validate(),
            Self::Relink(params) => params.validate(),
            Self::Delete(params) => params.validate(),
        }
        .map_err(|_| INVALID)
    }
}

/// Die eine Vorschau, die auf eine Bestätigung wartet. Ohne `Debug`, weil sie
/// Namen und das Zeichen des Hosts trägt.
struct Review {
    id: String,
    expires: Instant,
    effect: Value,
    change: Change,
    /// Gesetzt, sobald der Host nachgefragt hat.
    host: Option<(Box<dyn Line>, ProjectConfirmation)>,
}

/// Was der Host zu einer gesendeten Änderung sagt.
enum Outcome {
    Done(Box<ProjectMemoryView>),
    Confirm(ProjectMemoryChallenge),
    Refused {
        reason: ProjectCreateRefusal,
        existing: Option<String>,
    },
    Changed,
    Unavailable,
    Unknown,
}

/// Projekte des laufenden Sitzungs-Hosts (siehe Moduldoku).
#[derive(Clone)]
pub(super) struct Projects {
    door: Arc<dyn Door>,
    open: Arc<Mutex<Option<Review>>>,
}

impl Projects {
    pub(super) fn new(link: HostLink) -> Self {
        Self::through(Arc::new(link))
    }

    fn through(door: Arc<dyn Door>) -> Self {
        Self {
            door,
            open: Arc::default(),
        }
    }

    async fn answer(&self, request: ProjectRequest) -> Value {
        let preview = match request {
            ProjectRequest::Support {} => {
                return reply(
                    within(self.door.open())
                        .await
                        .map(|_| json!({"state": "ok"})),
                );
            }
            ProjectRequest::List {} => return reply(within(self.list()).await),
            ProjectRequest::Open { project } => {
                return reply(within(self.read_project(&project)).await);
            }
            ProjectRequest::Confirm { review } => return self.confirm(&review).await,
            ProjectRequest::Discard { review } => {
                self.discard(&review).await;
                return say("ok");
            }
            ProjectRequest::PreviewCreate { name, isolated } => {
                // Nur ein Host, der das anbietet, bekommt eine Vorschau.
                within(async {
                    self.door.open().await?;
                    Draft::create(name, isolated)
                })
                .await
            }
            ProjectRequest::PreviewUpdate {
                project,
                revision,
                change,
            } => {
                within(async {
                    let (view, sources) = self.current(&project, &revision).await?;
                    Draft::update(&view, sources.as_deref(), change)
                })
                .await
            }
            ProjectRequest::PreviewRelink {
                project,
                revision,
                decision,
            } => {
                within(async {
                    let (view, _) = self.current(&project, &revision).await?;
                    Draft::relink(&view, decision)
                })
                .await
            }
            ProjectRequest::PreviewDelete {
                project,
                revision,
                name,
                delete_chats,
            } => {
                within(async {
                    let (view, _) = self.current(&project, &revision).await?;
                    Draft::delete(&view, name, delete_chats)
                })
                .await
            }
        };
        match preview {
            Ok(Draft { change, effect }) => self.hold(change, effect, None, PREVIEW_LIFETIME).await,
            Err(state) => say(state),
        }
    }

    // -----------------------------------------------------------------------
    // Lesen
    // -----------------------------------------------------------------------

    async fn list(&self) -> Result<Value> {
        let line = self.door.open().await?;
        let mut rows = Vec::new();
        let mut cursor = None;
        for _ in 0..MAX_PAGES {
            let page = line
                .port()
                .projects(ProjectsParams {
                    query: None,
                    limit: Some(PAGE_ROWS),
                    cursor: cursor.take(),
                })
                .await
                .map_err(|error| read_failure(&error))?;
            // Der leere Schlüssel steht für Chats ohne Projekt.
            rows.extend(
                page.projects
                    .iter()
                    .filter(|project| !project.project_key.is_empty())
                    .map(project_row),
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        Ok(json!({"state": "ok", "projects": rows, "truncated": cursor.is_some()}))
    }

    async fn read_project(&self, key: &str) -> Result<Value> {
        let (view, sources) = self.view(key).await?;
        let rows = sources.as_ref().map(|sources| {
            sources
                .iter()
                .map(|source| {
                    json!({
                        "id": source.project_id.as_str(),
                        "epoch": source.release_epoch.to_string(),
                        "label": source.label,
                    })
                })
                .collect::<Vec<_>>()
        });
        Ok(json!({
            "state": "ok",
            "project": project_data(&view, sources.as_deref()),
            "sources": rows,
        }))
    }

    /// Ansicht und freigegebene Projekte. `None` heißt, dass die Liste nicht
    /// lesbar war, nie dass sie leer ist.
    async fn view(
        &self,
        key: &str,
    ) -> Result<(ProjectMemoryView, Option<Vec<ProjectMemorySource>>)> {
        let line = self.door.open().await?;
        let target = ProjectMemoryTarget {
            project_key: key.to_owned(),
            instance_id: None,
        };
        let view = line
            .port()
            .project_memory(target.clone())
            .await
            .map_err(|error| read_failure(&error))?;
        let sources = line.port().project_memory_sources(target).await.ok();
        Ok((view, sources.map(|reply| reply.sources)))
    }

    /// Wie [`Self::view`], aber nur, wenn die Seite noch diese Revision zeigt.
    async fn current(
        &self,
        key: &str,
        revision: &str,
    ) -> Result<(ProjectMemoryView, Option<Vec<ProjectMemorySource>>)> {
        let read = self.view(key).await?;
        if read.0.revision.to_string() != revision {
            return Err(CHANGED);
        }
        Ok(read)
    }

    // -----------------------------------------------------------------------
    // Vorschau und Bestätigung
    // -----------------------------------------------------------------------

    /// Legt eine Vorschau bereit; sie ersetzt die vorige samt Verbindung.
    async fn hold(
        &self,
        change: Change,
        effect: Value,
        host: Option<(Box<dyn Line>, ProjectConfirmation)>,
        lifetime: Duration,
    ) -> Value {
        let Some(id) = random_id() else {
            return say(OFFLINE);
        };
        let answer = json!({
            "state": "review",
            "step": if host.is_some() { "host" } else { "preview" },
            "review": id,
            "expires_in": lifetime.as_secs(),
            "effect": effect,
        });
        let expires = Instant::now() + lifetime;
        let review = Review {
            id: id.clone(),
            expires,
            effect,
            change,
            host,
        };
        *self.open.lock().await = Some(review);

        let open = Arc::downgrade(&self.open);
        tokio::spawn(async move {
            sleep_until(expires).await;
            if let Some(open) = open.upgrade() {
                discard(&open, &id).await;
            }
        });
        answer
    }

    async fn discard(&self, id: &str) {
        discard(&self.open, id).await;
    }

    /// Nimmt die Vorschau heraus. Eine fremde Kennung lässt sie liegen.
    async fn take(&self, id: &str) -> Option<Review> {
        let mut open = self.open.lock().await;
        if open.as_ref().is_none_or(|review| review.id != id) {
            return None;
        }
        open.take().filter(|review| Instant::now() < review.expires)
    }

    async fn confirm(&self, id: &str) -> Value {
        let Some(review) = self.take(id).await else {
            return say(EXPIRED);
        };
        let projects = self.clone();
        tokio::spawn(async move { projects.run(review).await })
            .await
            .unwrap_or_else(|_| say(UNKNOWN))
    }

    /// Sendet die bestätigte Änderung genau einmal.
    async fn run(&self, review: Review) -> Value {
        let Review {
            effect,
            change,
            host,
            ..
        } = review;
        let (line, token) = match host {
            Some((line, token)) => (line, Some(token)),
            // Hier ist noch nichts gesendet; ein Fehler ist eindeutig.
            None => match within(self.door.open()).await {
                Ok(line) => (line, None),
                Err(state) => return say(state),
            },
        };
        let Ok(sent) = timeout(SEND_DEADLINE, send(line.port(), &change, token)).await else {
            return say(UNKNOWN);
        };
        match sent {
            Ok(Outcome::Done(memory)) => json!({
                "state": "done",
                "kind": change.kind(),
                "project": project_data(&memory, None),
            }),
            Ok(Outcome::Confirm(challenge)) => {
                let Some(lifetime) = challenge_lifetime(challenge.expires_at) else {
                    return say(EXPIRED);
                };
                let host = Some((line, challenge.confirmation));
                self.hold(change, effect, host, lifetime).await
            }
            Ok(Outcome::Refused { reason, existing }) => json!({
                "state": "refused",
                "reason": reason,
                "existing": existing,
            }),
            Ok(Outcome::Changed) => say(CHANGED),
            Ok(Outcome::Unavailable) => say(UNAVAILABLE),
            Ok(Outcome::Unknown) => say(UNKNOWN),
            Err(error) => say(change_failure(&error)),
        }
    }
}

impl BrowserProjects for Projects {
    fn serves(&self, uid: u32) -> bool {
        self.door.serves(uid)
    }

    fn execute(&self, request: ProjectRequest) -> OpFuture<'_> {
        Box::pin(async move {
            let data = self.answer(request).await;
            if let Some(state @ (OFFLINE | UNKNOWN)) = data["state"].as_str() {
                tracing::warn!(state, "Der Sitzungs-Host lieferte kein lesbares Ergebnis");
            }
            Ok(OpOutput {
                text: data.to_string(),
                data: Some(data),
            })
        })
    }
}

/// Sendet `change` einmal, mit `token` nur nach einer eigenen Bestätigung.
///
/// # Errors
/// Nur wenn nichts gesendet wurde oder der Host abgelehnt hat. Alles
/// Ungewisse ist [`Outcome::Unknown`].
async fn send(
    port: &dyn SessionPort,
    change: &Change,
    token: Option<ProjectConfirmation>,
) -> Result<Outcome, PortError> {
    let changed = match change {
        Change::Create(params) => {
            let params = ProjectCreateParams {
                confirmation: token,
                ..params.clone()
            };
            return port.project_create(params).await.map(created);
        }
        Change::Update(params) => {
            port.project_memory_update(ProjectMemoryUpdateParams {
                confirmation: token,
                ..params.clone()
            })
            .await?
        }
        Change::Relink(params) => {
            port.project_memory_relink(ProjectMemoryRelinkParams {
                confirmation: token,
                ..params.clone()
            })
            .await?
        }
        Change::Delete(params) => {
            port.project_memory_delete(ProjectMemoryDeleteParams {
                confirmation: token,
                ..params.clone()
            })
            .await?
        }
    };
    Ok(match changed {
        ProjectMemoryChange::Applied { memory } => Outcome::Done(memory),
        ProjectMemoryChange::Conflict { .. } => Outcome::Changed,
        ProjectMemoryChange::ConfirmationRequired { challenge } => Outcome::Confirm(challenge),
        ProjectMemoryChange::Unavailable => Outcome::Unavailable,
        ProjectMemoryChange::Unknown => Outcome::Unknown,
    })
}

fn created(result: ProjectCreateResult) -> Outcome {
    match result {
        ProjectCreateResult::Created { memory, .. } => Outcome::Done(memory),
        ProjectCreateResult::ConfirmationRequired { challenge } => Outcome::Confirm(challenge),
        ProjectCreateResult::Refused { reason, existing } => Outcome::Refused {
            reason,
            existing: existing.map(|project| project.label),
        },
        ProjectCreateResult::Unknown => Outcome::Unknown,
    }
}

async fn discard(open: &Mutex<Option<Review>>, id: &str) {
    let mut open = open.lock().await;
    if open.as_ref().is_some_and(|review| review.id == id) {
        *open = None;
    }
}

/// Eine Lesephase mit Frist. In ihr wird nichts mit Wirkung gesendet.
async fn within<T>(read: impl Future<Output = Result<T>>) -> Result<T> {
    timeout(READ_DEADLINE, read).await.unwrap_or(Err(OFFLINE))
}

fn say(state: State) -> Value {
    json!({"state": state})
}

fn reply(result: Result<Value>) -> Value {
    result.unwrap_or_else(say)
}

fn read_failure(error: &PortError) -> State {
    match error {
        PortError::NotFound => "not_found",
        PortError::Denied(_) | PortError::Revoked | PortError::ToolRefused { .. } => DENIED,
        PortError::Busy(_) => "busy",
        PortError::Transport(_) | PortError::Protocol(_) => OFFLINE,
    }
}

/// Wie [`read_failure`]; hier lehnt `Protocol` den Inhalt der Änderung ab.
fn change_failure(error: &PortError) -> State {
    match error {
        PortError::Protocol(_) => INVALID,
        other => read_failure(other),
    }
}

/// Wie lange die Nachfrage des Hosts hier noch gilt; `None`, wenn zu kurz.
fn challenge_lifetime(expires_at: Timestamp) -> Option<Duration> {
    Duration::try_from(expires_at.duration_since(Timestamp::now()))
        .ok()?
        .min(CHALLENGE_LIFETIME)
        .checked_sub(CHALLENGE_MARGIN)
        .filter(|left| !left.is_zero())
}

/// 32 zufällige Hexzeichen.
fn random_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn project_row(project: &ProjectSummary) -> Value {
    json!({
        "key": project.project_key,
        "label": project.label,
        "path_hint": project.path_hint,
        "chats": project.session_count,
        "last_activity": project.last_activity.to_string(),
        "memory": project.memory.as_ref().map(|badge| badge.state),
    })
}

/// Die Ansicht für die Seite. Ein ausgewähltes Projekt bekommt nur dann einen
/// Namen, wenn die Liste es mit derselben Epoche nennt.
fn project_data(view: &ProjectMemoryView, sources: Option<&[ProjectMemorySource]>) -> Value {
    let selected: Vec<Value> = view
        .selected
        .iter()
        .map(|pin| {
            json!({
                "id": pin.project_id.as_str(),
                "epoch": pin.release_epoch.to_string(),
                "label": draft::source_label(sources, pin),
            })
        })
        .collect();
    json!({
        "key": view.project_key,
        "label": view.label,
        "state": view.state,
        "revision": view.revision.to_string(),
        "registered": view.project_id.is_some(),
        "has_part": view.part_id.is_some(),
        "settings": view.settings,
        "selected": selected,
        "unknown_origin_entries": view.unknown_origin_entries,
    })
}

#[cfg(test)]
mod tests;

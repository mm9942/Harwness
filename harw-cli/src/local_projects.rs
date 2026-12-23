//! Projekte dieses Rechners für `/project` im lokal gestarteten Chat.
//!
//! Gelesen und geändert wird allein über [`FsProfileIndex`], also mit denselben
//! Prüfungen wie über den Session-Host. Was dort der Host tut, übernimmt hier
//! dieses Modul: Es stellt die ausdrückliche zweite Rückfrage, bindet sie an genau
//! diese Anfrage und lässt weder Löschen noch Umziehen zu, solange ein Chat des
//! Projekts offen ist.
//!
//! - **Identität:** Der Index handelt für die UIA des laufenden Chats. Ein anderer
//!   Name träfe einen anderen, leeren Teil.
//! - **Ungewissheit:** Ab dem ersten Schreibschritt ist jeder Fehler `Unknown`.
//!   Eine Änderung wird genau einmal übergeben, nie abgebrochen und nie wiederholt.
//! - **Nur für den Menschen am Terminal:** Die Quelle gehört in keine
//!   Werkzeugfläche und in keinen Lauf mit festem Agenten.
//!
//! Schlüssel, Namen, Pfade, Kennungen und Bestätigungen erscheinen in keinem Log
//! und keinem Fehlertext; darum hat hier nichts `Debug`.
//!
//! Ein untätiger Chat in einem anderen Terminal hält keine Sperre und bleibt
//! unbemerkt, wie bei `harw project memory`. Geprüft wird nur bis zum ersten
//! Schreibschritt: Einen Chat, den ein anderer Prozess danach noch öffnet, bemerkt
//! dieses Modul nicht. Er hält spätestens an, wenn er sein Projekt erneut prüft.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use harw_home::{ProjectId, ProjectRegistry, RegistryState, UiaPrincipal};
use harw_protocol::project_memory::{
    ProjectConfirmation, ProjectCreateParams, ProjectCreateRefusal, ProjectCreateResult,
    ProjectFolderDecision, ProjectMemoryChallenge, ProjectMemoryChange, ProjectMemoryDeleteParams,
    ProjectMemoryRelinkParams, ProjectMemorySourcesResult, ProjectMemoryTarget,
    ProjectMemoryUpdateParams, ProjectMemoryView,
};
use harw_protocol::session_wire::{ProjectsParams, ProjectsResult, ShareInfo, ShareMode};
use harw_session_host::HostError;
use harw_session_host::index::{
    Admitted, ProfileIndex, ProjectMemoryAuthority, ProjectMemoryOutcome,
};
use harw_tui::{Answer, LocalPlace, NotDone, ProjectSource, ReadFault, SourceFuture};
use harw_types::IngressSurface;

use crate::profile_index::{FsProfileIndex, IndexOptions};
use crate::project_trust;
use crate::runtime_entry::{LocalMemory, local_principal, profile_sessions_root};

/// So lange gilt die Rückfrage, wie beim Session-Host.
const QUESTION_LIFETIME: Duration = Duration::from_secs(120);
/// Projekte einer Seite.
const PAGE_ROWS: u32 = 100;
const BUSY_CHAT: &str = "a chat of this project is open or cannot be checked";

/// Die Projektquelle des Chats, dessen Gedächtnis `memory` ist.
///
/// `share_root` ist `[session_listener] share_new_project_root`: Neue Projekte
/// liegen dann dort, sonst neben dem aktuellen Projekt. `agent` ist der Wert von
/// `--agent`, mit dem der Chat gestartet wurde. Liest und schreibt nichts.
///
/// # Rückgabe
/// `None`, wenn die UIA des Chats unbekannt ist oder das Home keinen absoluten
/// Pfad hat. Es wird nie ersatzweise das Profil genommen.
pub(crate) fn for_chat(
    home: &Path,
    memory: &LocalMemory,
    share_root: Option<&str>,
    agent: Option<&str>,
) -> Option<Arc<dyn ProjectSource>> {
    let principal = memory.principal()?.clone();
    let home = std::path::absolute(home).ok()?;
    let context = &memory.context().memory;
    let root = context.project_root();
    Some(Arc::new(LocalProjects(Arc::new(Place {
        profile: harw_home::active_profile_name(&home),
        principal,
        current_key: harw_home::project_key(root),
        current_id: context.project().cloned(),
        parent: parent_folder(share_root, root),
        agent: agent.map(str::to_owned),
        index: OnceLock::new(),
        question: Mutex::new(None),
        home,
    }))))
}

/// Der Ordner, in dem ein neues Projekt seinen eigenen bekommt. Eine ungültige
/// Einstellung wird nicht durch einen anderen Ordner ersetzt.
fn parent_folder(share_root: Option<&str>, current: &Path) -> Option<PathBuf> {
    match share_root {
        Some(raw) => {
            let plain = Path::new(raw).is_absolute()
                && !raw.split('/').any(|part| part == "." || part == "..");
            plain.then(|| PathBuf::from(raw))
        }
        None => current.parent().map(Path::to_path_buf),
    }
}

struct LocalProjects(Arc<Place>);

struct Place {
    home: PathBuf,
    profile: String,
    /// Die UIA des laufenden Chats.
    principal: UiaPrincipal,
    current_key: String,
    /// `None`: Das aktuelle Projekt ist nicht registriert.
    current_id: Option<ProjectId>,
    parent: Option<PathBuf>,
    agent: Option<String>,
    /// `None` darin: nicht alle Sitzungswurzeln sind bestimmbar, also ist nichts
    /// zuverlässig.
    index: OnceLock<Option<FsProfileIndex>>,
    /// Höchstens eine offene Rückfrage; eine neue ersetzt sie.
    question: Mutex<Option<Question>>,
}

/// Eine Anfrage ohne ihre Bestätigung, zum genauen Vergleich.
#[derive(Clone, PartialEq)]
enum Asked {
    Create(ProjectCreateParams),
    Update(ProjectMemoryUpdateParams),
    Relink(ProjectMemoryRelinkParams),
    Delete(ProjectMemoryDeleteParams),
}

struct Question {
    token: ProjectConfirmation,
    asked: Asked,
    until: Instant,
}

/// Die Antworten, die dieses Modul selbst gibt.
trait Reply: Send + 'static {
    /// Sicher nichts geändert.
    fn unavailable() -> Self;
    fn unknown() -> Self;
    fn confirm(challenge: ProjectMemoryChallenge) -> Self;
}

impl Reply for ProjectCreateResult {
    fn unavailable() -> Self {
        Self::Refused {
            reason: ProjectCreateRefusal::Unavailable,
            existing: None,
        }
    }

    fn unknown() -> Self {
        Self::Unknown
    }

    fn confirm(challenge: ProjectMemoryChallenge) -> Self {
        Self::ConfirmationRequired { challenge }
    }
}

impl Reply for ProjectMemoryChange {
    fn unavailable() -> Self {
        Self::Unavailable
    }

    fn unknown() -> Self {
        Self::Unknown
    }

    fn confirm(challenge: ProjectMemoryChallenge) -> Self {
        Self::ConfirmationRequired { challenge }
    }
}

impl Place {
    /// Blockiert beim ersten Mal, weil alle Profile durchsucht werden.
    fn index(&self) -> Option<&FsProfileIndex> {
        self.index
            .get_or_init(|| {
                let sessions_root = profile_sessions_root(&self.home).ok()?;
                let roots = project_trust::all_session_roots(&self.home)?;
                let options = IndexOptions {
                    since: None,
                    share_roots: Vec::new(),
                    new_project_root: self.parent.clone(),
                };
                Some(
                    FsProfileIndex::open(sessions_root, options).with_project_memory_as(
                        &self.home,
                        self.principal.clone(),
                        roots,
                    ),
                )
            })
            .as_ref()
    }

    // -- Lesen -----------------------------------------------------------

    /// Liest einmal außerhalb des Chat-Loops.
    async fn read<T: Send + 'static>(
        self: Arc<Self>,
        work: impl FnOnce(&Self, &FsProfileIndex) -> Result<T, ReadFault> + Send + 'static,
    ) -> Result<T, ReadFault> {
        tokio::task::spawn_blocking(move || {
            let index = self.index().ok_or(ReadFault::Failed)?;
            work(&self, index)
        })
        .await
        .unwrap_or(Err(ReadFault::Failed))
    }

    /// Ältere Einträge unbekannter Herkunft. `None` heißt nicht zählbar, nie null.
    fn unknown_entries(&self) -> Option<u64> {
        let base = harw_home::profile_dir(&self.home, &self.profile).ok()?;
        let count = project_trust::unknown_origin_entries(&base)?;
        u64::try_from(count).ok()
    }

    /// Der Startbefehl für das Projekt `key`, nur aus einem abgeschlossenen Eintrag
    /// mit vorhandenem Ordner.
    fn command(&self, key: &str) -> Option<String> {
        let RegistryState::Present(registry) = ProjectRegistry::load(&self.home).ok()? else {
            return None;
        };
        let record = registry
            .records()
            .iter()
            .find(|record| record.project_key() == key && record.pending.is_none())?;
        if !record.canonical_root.is_dir() {
            return None;
        }
        let mut words = vec![
            "harw --home".to_owned(),
            quoted(self.home.to_str()?)?,
            "--profile".to_owned(),
            quoted(&self.profile)?,
        ];
        if let Some(agent) = &self.agent {
            words.extend(["--agent".to_owned(), quoted(agent)?]);
        }
        words.extend(["-C".to_owned(), quoted(record.canonical_root.to_str()?)?]);
        Some(words.join(" "))
    }

    // -- Rückfrage -------------------------------------------------------

    /// Ob `token` genau diese Anfrage bestätigt. Es ist danach so oder so verbraucht.
    fn redeem(&self, token: &ProjectConfirmation, asked: &Asked) -> bool {
        let open = self
            .question
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        open.is_some_and(|open| {
            open.token == *token && open.asked == *asked && Instant::now() < open.until
        })
    }

    /// Stellt die Rückfrage zu `asked`. `None`: Sie ließ sich nicht erzeugen.
    fn ask(&self, asked: Asked) -> Option<ProjectMemoryChallenge> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).ok()?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let token = ProjectConfirmation::try_from(token).ok()?;
        let expires_at = jiff::Timestamp::now().checked_add(QUESTION_LIFETIME).ok()?;
        *self.question.lock().unwrap_or_else(PoisonError::into_inner) = Some(Question {
            token: token.clone(),
            asked,
            until: Instant::now() + QUESTION_LIFETIME,
        });
        Some(ProjectMemoryChallenge {
            confirmation: token,
            expires_at,
        })
    }

    // -- Ändern ----------------------------------------------------------

    /// Löschen und Umziehen brauchen ein Projekt ohne offenen Chat. Der laufende
    /// Chat hält seine Sperre nur während eines Turns; sein eigenes Projekt ist
    /// deshalb immer belegt.
    fn check_idle(&self, asked: &Asked) -> Result<(), HostError> {
        let project = match asked {
            Asked::Delete(params) => params.project_id.as_str(),
            Asked::Relink(params) if params.decision == ProjectFolderDecision::Moved => {
                params.project_id.as_str()
            }
            Asked::Create(_) | Asked::Update(_) | Asked::Relink(_) => return Ok(()),
        };
        let busy = || HostError::Busy(BUSY_CHAT.to_owned());
        if self
            .current_id
            .as_ref()
            .is_some_and(|current| current.as_str() == project)
        {
            return Err(busy());
        }
        let project: ProjectId = project.parse().map_err(|_| HostError::NotFound)?;
        match project_trust::project_chat_open(&self.home, &project) {
            Some(false) => Ok(()),
            Some(true) | None => Err(busy()),
        }
    }

    /// Übergibt eine Änderung genau einmal. `fits` prüft die Antwort gegen die
    /// Anfrage.
    async fn change<T: Reply>(
        self: Arc<Self>,
        asked: Asked,
        token: Option<ProjectConfirmation>,
        run: impl FnOnce(
            &FsProfileIndex,
            bool,
            Admitted<'_>,
        ) -> Result<ProjectMemoryOutcome<T>, HostError>
        + Send
        + 'static,
        fits: impl Fn(&T) -> bool + Send,
    ) -> Result<Answer<T>, NotDone> {
        let confirmed = token.is_some_and(|token| self.redeem(&token, &asked));
        let started = Arc::new(AtomicBool::new(false));
        let ended = tokio::task::spawn_blocking({
            let place = Arc::clone(&self);
            let asked = asked.clone();
            let started = Arc::clone(&started);
            move || {
                let index = place
                    .index()
                    .ok_or_else(|| HostError::Storage("projects are not readable".to_owned()))?;
                // Vor der Rückfrage und noch einmal vor dem ersten Schritt.
                place.check_idle(&asked)?;
                let admitted = || -> Result<(), HostError> {
                    if !started.load(Ordering::Acquire) {
                        place.check_idle(&asked)?;
                        started.store(true, Ordering::Release);
                    }
                    Ok(())
                };
                run(index, confirmed, &admitted)
            }
        })
        .await;
        let started = started.load(Ordering::Acquire);
        let value = match ended {
            Ok(Ok(ProjectMemoryOutcome::Done(value))) if fits(&value) => value,
            // Ab hier kann etwas geschrieben sein.
            _ if started => T::unknown(),
            Ok(Ok(ProjectMemoryOutcome::ConfirmFirst)) => {
                self.ask(asked).map_or_else(T::unavailable, T::confirm)
            }
            Ok(Err(HostError::Protocol(_))) => return Err(NotDone::Invalid),
            Ok(Err(HostError::NotFound)) => return Err(NotDone::Missing),
            Ok(Err(HostError::Busy(_))) => return Err(NotDone::Busy),
            Ok(Err(HostError::Denied(_) | HostError::Revoked)) => return Err(NotDone::Denied),
            Ok(Ok(ProjectMemoryOutcome::Done(_)) | Err(_)) | Err(_) => T::unavailable(),
        };
        Ok(Answer {
            value,
            // Ohne Verbindung gibt es kein Journal und keinen offenen Beleg.
            receipt_open: false,
        })
    }
}

/// Setzt `value` für eine POSIX-Shell in einfache Anführungszeichen. `None` bei
/// Steuerzeichen: Ein solcher Befehl ließe sich nicht unverändert zeigen.
fn quoted(value: &str) -> Option<String> {
    (!value.chars().any(char::is_control)).then(|| format!("'{}'", value.replace('\'', r"'\''")))
}

fn read_fault(error: &HostError) -> ReadFault {
    match error {
        HostError::Denied(_)
        | HostError::Revoked
        | HostError::HelloRequired
        | HostError::ToolRefused { .. } => ReadFault::Denied,
        HostError::NotFound => ReadFault::Missing,
        HostError::Busy(_) => ReadFault::Busy,
        _ => ReadFault::Failed,
    }
}

/// Immer die UIA des Chats selbst.
fn own_target(project_key: String) -> ProjectMemoryTarget {
    ProjectMemoryTarget {
        project_key,
        instance_id: None,
    }
}

impl ProjectSource for LocalProjects {
    fn local(&self) -> Option<LocalPlace> {
        Some(LocalPlace {
            current: Some(self.0.current_key.clone()),
            parent: self
                .0
                .parent
                .as_ref()
                .map(|parent| parent.display().to_string()),
        })
    }

    fn start_command(&self, key: String) -> SourceFuture<'_, Option<String>> {
        let place = Arc::clone(&self.0);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || place.command(&key))
                .await
                .ok()
                .flatten()
        })
    }

    fn projects(
        &self,
        cursor: Option<String>,
    ) -> SourceFuture<'_, Result<ProjectsResult, ReadFault>> {
        Box::pin(Arc::clone(&self.0).read(move |_, index| {
            let params = ProjectsParams {
                limit: Some(PAGE_ROWS),
                cursor,
                query: None,
            };
            let page = index
                .projects_with_isolated(&params)
                .map_err(|error| read_fault(&error))?;
            Ok(ProjectsResult {
                projects: page.projects,
                next_cursor: page.next_cursor,
                share: ShareInfo {
                    mode: ShareMode::Continue,
                    tier: local_principal(IngressSurface::Tui).tier(),
                },
            })
        }))
    }

    fn view(&self, key: String) -> SourceFuture<'_, Result<ProjectMemoryView, ReadFault>> {
        Box::pin(Arc::clone(&self.0).read(move |place, index| {
            let target = own_target(key);
            let mut view =
                ProjectMemoryAuthority::view(index, &target).map_err(|error| read_fault(&error))?;
            view.validate_for(&target).map_err(|_| ReadFault::Failed)?;
            if view.settings.is_some() {
                view.unknown_origin_entries = place.unknown_entries();
            }
            Ok(view)
        }))
    }

    fn sources(
        &self,
        key: String,
    ) -> SourceFuture<'_, Result<ProjectMemorySourcesResult, ReadFault>> {
        Box::pin(Arc::clone(&self.0).read(move |_, index| {
            let sources = ProjectMemoryAuthority::sources(index, &own_target(key))
                .map_err(|error| read_fault(&error))?;
            sources.validate().map_err(|_| ReadFault::Failed)?;
            Ok(sources)
        }))
    }

    fn create(
        &self,
        mut params: ProjectCreateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectCreateResult>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            if params.instance_id.is_some() {
                return Err(NotDone::Invalid);
            }
            let token = params.confirmation.take();
            let sent = params.clone();
            Arc::clone(&self.0)
                .change(
                    Asked::Create(params.clone()),
                    token,
                    move |index, confirmed, admitted| {
                        ProjectMemoryAuthority::create(index, &sent, confirmed, admitted)
                    },
                    |value: &ProjectCreateResult| value.validate_for(&params).is_ok(),
                )
                .await
        })
    }

    fn update(
        &self,
        mut params: ProjectMemoryUpdateParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            if params.target.instance_id.is_some() {
                return Err(NotDone::Invalid);
            }
            let token = params.confirmation.take();
            let sent = params.clone();
            Arc::clone(&self.0)
                .change(
                    Asked::Update(params.clone()),
                    token,
                    move |index, confirmed, admitted| {
                        ProjectMemoryAuthority::update(index, &sent, confirmed, admitted)
                    },
                    |value: &ProjectMemoryChange| {
                        value
                            .validate_for(&params.target, Some(params.expected_revision))
                            .is_ok()
                    },
                )
                .await
        })
    }

    fn relink(
        &self,
        mut params: ProjectMemoryRelinkParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            let token = params.confirmation.take();
            let target = own_target(params.project_key.clone());
            let sent = params.clone();
            Arc::clone(&self.0)
                .change(
                    Asked::Relink(params),
                    token,
                    move |index, confirmed, admitted| {
                        ProjectMemoryAuthority::relink(index, &sent, confirmed, admitted)
                    },
                    // Ein eigenständiger Ordner antwortet mit der Revision eines
                    // anderen Projekts.
                    |value: &ProjectMemoryChange| value.validate_for(&target, None).is_ok(),
                )
                .await
        })
    }

    fn delete(
        &self,
        mut params: ProjectMemoryDeleteParams,
    ) -> SourceFuture<'_, Result<Answer<ProjectMemoryChange>, NotDone>> {
        Box::pin(async move {
            params.validate().map_err(|_| NotDone::Invalid)?;
            // Mit `delete_chats` löscht der Index auch die Chats, aber nur, wenn keiner offen ist.
            if params.target.instance_id.is_some() {
                return Err(NotDone::Invalid);
            }
            let token = params.confirmation.take();
            let sent = params.clone();
            Arc::clone(&self.0)
                .change(
                    Asked::Delete(params.clone()),
                    token,
                    move |index, confirmed, admitted| {
                        ProjectMemoryAuthority::delete(index, &sent, confirmed, admitted)
                    },
                    |value: &ProjectMemoryChange| {
                        value
                            .validate_for(&params.target, Some(params.expected_revision))
                            .is_ok()
                    },
                )
                .await
        })
    }
}

#[cfg(test)]
mod tests;

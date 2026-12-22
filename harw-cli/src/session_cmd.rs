//! `harw session list|show|resume`: gespeicherte Sitzungen auflisten,
//! einzeln anzeigen und zum Fortsetzen auswählen.
//!
//! Nutzt dieselbe Sitzungssuche wie `harw -r` ([`crate::resume`]), damit
//! Liste, Detailansicht und Fortsetzen dieselben Sitzungen und denselben
//! Projektfilter sehen. In einem Projekt mit eigenem Gedächtnis sind das genau
//! dessen Sitzungen, überall sonst nie. `list --device` liest dagegen nur die
//! Sitzungen, die ein entfernter Host diesem Gerät freigibt.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use harw_protocol::session_wire::SessionSummary;
use harw_protocol::{ClientCaps, HostedState, SessionPort};
use harw_runtime::EntryKind;
use harw_session_remote::ConnectOptions;
use harw_types::{IngressSurface, SessionId};

use crate::attach_cmd::Target;
use crate::cli::{GlobalArgs, SessionAction};
use crate::output::Printer;
use crate::resume::{
    DiscoveredSession, ResumeError, hidden_session, metadata_unreadable_label,
    resolve_session_selector, resolve_visible_session, session_matches_project, visible_sessions,
};
use crate::runtime_entry::{LocalMemory, local_principal, profile_memory_context, runtime_spec};

/// Platzhalter für fehlende Angaben in Tabelle und Detailansicht.
const MISSING: &str = "–";

/// Höchstlänge eines aus der ersten Nachricht abgeleiteten Titels.
const MAX_TITLE_CHARS: usize = 60;

/// Führt `harw session …` aus.
///
/// # Returns
/// `Ok(Some(id))` bei `resume`: der Aufrufer startet danach den Chat mit
/// dieser Sitzung. `Ok(None)` bei `list`/`show` (Ausgabe bereits erfolgt).
///
/// # Errors
/// Ein deutscher Fehlertext, wenn das Home-/Sitzungsverzeichnis nicht
/// auflösbar ist, der Ordner nicht benutzbar ist, die Sitzungssuche scheitert,
/// eine Auswahl unbekannt oder mehrdeutig ist oder zu einem anderen Projekt
/// gehört, oder die Ausgabe fehlschlägt.
pub fn run(g: &GlobalArgs, a: SessionAction) -> Result<Option<String>, String> {
    if let SessionAction::List {
        device: Some(alias),
        ..
    } = &a
    {
        list_remote(g, alias)?;
        return Ok(None);
    }
    let home = crate::home::resolve_home(g.home.clone())?;
    let sessions_root = crate::runtime_entry::profile_sessions_root(&home)?;
    let printer = Printer::new(g.output());
    match a {
        #[cfg(all(target_os = "linux", feature = "onion"))]
        SessionAction::AllowPlanStatus {
            session,
            device,
            workspace,
            goal,
            plan,
            seconds,
        } => {
            let selection = crate::plan_status::Selection {
                goal,
                plan,
                board: None,
            };
            crate::session_serve_remote::plan_status::issue::run(
                g, &home, session, device, workspace, selection, seconds,
            )?;
            Ok(None)
        }
        SessionAction::List { all, .. } => {
            let cwd = crate::jobs_cmd::working_dir(g)?;
            list(&printer, g.json, &Scope::new(home, sessions_root, Some(cwd))?, all)?;
            Ok(None)
        }
        SessionAction::Show { id } => {
            let cwd = crate::jobs_cmd::working_dir(g).ok();
            show(&printer, &Scope::new(home, sessions_root, cwd)?, &id)?;
            Ok(None)
        }
        SessionAction::Resume { id } => {
            let cwd = crate::jobs_cmd::working_dir(g).ok();
            let scope = Scope::new(home, sessions_root, cwd)?;
            let resolved = scope
                .resolve(&scope.sessions()?, &id)
                .map_err(|error| format!("Sitzung kann nicht fortgesetzt werden: {error}"))?;
            Ok(Some(resolved.as_str().to_owned()))
        }
    }
}

/// Der Ordner, aus dem ein Befehl die Sitzungen sieht.
struct Scope {
    home: PathBuf,
    sessions_root: PathBuf,
    /// `None`, wenn das Arbeitsverzeichnis nicht lesbar ist.
    cwd: Option<PathBuf>,
    /// `None` in einem gewöhnlichen Projekt: dafür braucht es keine
    /// Konfiguration.
    memory: Option<LocalMemory>,
}

impl Scope {
    /// Löst den Ordner auf. Ist kein Projekt erkennbar, bleibt es bei den
    /// gewöhnlichen Sitzungen.
    ///
    /// # Errors
    /// Das Projekt darf nicht benutzt werden (der Text nennt Ordner und Grund),
    /// oder die Konfiguration eines isolierten Projekts ist nicht ladbar.
    fn new(home: PathBuf, sessions_root: PathBuf, cwd: Option<PathBuf>) -> Result<Self, String> {
        let memory = match &cwd {
            Some(cwd) if current_project_key(cwd).is_some() => {
                let context = profile_memory_context(&home, cwd)?;
                (context.memory.state() == harw_home::ProjectMemoryState::Isolated)
                    .then(|| local_memory(&home, cwd, &sessions_root))
                    .transpose()?
            }
            _ => None,
        };
        Ok(Self {
            home,
            sessions_root,
            cwd,
            memory,
        })
    }

    fn is_isolated(&self) -> bool {
        self.memory.as_ref().is_some_and(LocalMemory::is_isolated)
    }

    fn sessions(&self) -> Result<Vec<DiscoveredSession>, String> {
        visible_sessions(&self.sessions_root, self.memory.as_ref())
            .map_err(|error| format!("Sitzungen konnten nicht gelesen werden: {error}"))
    }

    /// Löst `selector` unter den sichtbaren `sessions` auf. Die vollständige ID
    /// einer Sitzung aus einem anderen Projekt wird mit dessen Ordner abgelehnt.
    fn resolve(
        &self,
        sessions: &[DiscoveredSession],
        selector: &str,
    ) -> Result<SessionId, String> {
        let hidden = self.memory.is_none()
            && matches!(
                resolve_session_selector(sessions, selector),
                Err(ResumeError::UnknownSelector { .. })
            )
            && hidden_session(&self.sessions_root, selector, false).is_some();
        // Erst die Identität aus der Konfiguration erkennt den Besitzer.
        let loaded = match &self.cwd {
            Some(cwd) if hidden => Some(local_memory(&self.home, cwd, &self.sessions_root)?),
            _ => None,
        };
        let memory = self.memory.as_ref().or(loaded.as_ref());
        resolve_visible_session(&self.sessions_root, sessions, selector, memory)
    }
}

/// Das Projekt-Gedächtnis, das `harw chat` in `cwd` hätte. Schreibt nichts.
fn local_memory(home: &Path, cwd: &Path, sessions_root: &Path) -> Result<LocalMemory, String> {
    let principal = local_principal(IngressSurface::Tui);
    let mut spec = runtime_spec(EntryKind::Tui, home, cwd, principal);
    let (config, agents, _trust) =
        harw_runtime::load_config_with_agents(&spec).map_err(|error| error.to_string())?;
    spec.active_agent = config.harness.active_agent_definition.clone();
    LocalMemory::resolve(&spec, &config, &agents, sessions_root)
}

/// Projekt-Schlüssel des Arbeitsverzeichnisses; `None`, wenn kein Projekt
/// erkannt wird (dann gelten nur Sitzungen ohne Projekt als passend).
fn current_project_key(cwd: &Path) -> Option<String> {
    match harw_home::project::discover_project(cwd, &[]) {
        Ok(project) => Some(harw_home::project::project_key(&project.root)),
        Err(error) => {
            tracing::debug!(%error, "session list: kein Projekt erkannt");
            None
        }
    }
}

fn list(printer: &Printer, json: bool, scope: &Scope, all: bool) -> Result<(), String> {
    let rows = rows(scope, all)?;
    if rows.is_empty() && !json {
        if scope.is_isolated() {
            println!("Keine Sitzungen für dieses Projekt gefunden.");
        } else if all {
            println!("Keine gespeicherten Sitzungen gefunden.");
        } else {
            println!(
                "Keine Sitzungen für dieses Projekt gefunden. Mit `--all` werden alle Sitzungen angezeigt."
            );
        }
        return Ok(());
    }
    printer.table(&["id", "titel", "zuletzt aktiv", "projekt"], &rows)
}

/// Die Tabellenzeilen der sichtbaren Sitzungen.
fn rows(scope: &Scope, all: bool) -> Result<Vec<Vec<String>>, String> {
    let project_key = scope.cwd.as_deref().and_then(current_project_key);
    // Die Sitzungen eines isolierten Projekts sind schon genau seine.
    let unfiltered = all || scope.is_isolated();
    let unreadable = metadata_unreadable_label(&scope.home);
    Ok(scope
        .sessions()?
        .iter()
        .filter(|session| unfiltered || session_matches_project(session, project_key.as_deref()))
        .map(|session| {
            vec![
                session.id.as_str().to_owned(),
                title(session),
                format_time(last_active(session)),
                project(session, unreadable),
            ]
        })
        .collect())
}

/// Listet die Sitzungen, die der ausgewählte Host diesem Gerät freigibt.
///
/// Fordert nur Leserechte an, hängt sich an keine Sitzung an und legt keine an.
///
/// # Errors
/// Ein deutscher Fehlertext, wenn der Alias keinen Knoten mit geprüfter
/// Identität bezeichnet oder Verbindung, Leserecht oder Abfrage fehlen.
fn list_remote(g: &GlobalArgs, alias: &str) -> Result<(), String> {
    let target = crate::attach_cmd::resolve_alias(alias).map_err(|error| plain(&error))?;
    if !matches!(target, Target::Node { .. }) {
        return Err("`--device` erwartet den Alias eines entfernten Hosts, keinen Socket.".into());
    }
    let mut options = ConnectOptions::new("harw session list");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("Runtime konnte nicht gestartet werden: {error}"))?;
    let sessions = runtime.block_on(async {
        let port = target
            .connect(g.home.clone(), options)
            .await
            .map_err(|error| plain(&error))?;
        if !port.connection().hello_ack().granted.observe {
            return Err("Der Host gibt diesem Gerät keine Sitzungen frei.".to_owned());
        }
        port.list().await.map_err(|error| {
            format!(
                "Sitzungen des Hosts konnten nicht gelesen werden: {}",
                plain(&error.to_string())
            )
        })
    })?;
    if g.json {
        return Printer::new(g.output()).value("", remote_json(&sessions));
    }
    if sessions.is_empty() {
        println!("Der Host gibt diesem Gerät derzeit keine Sitzungen frei.");
        return Ok(());
    }
    let rows: Vec<_> = sessions.iter().map(remote_row).collect();
    Printer::new(g.output()).table(
        &["id", "titel", "status", "verbunden", "zuletzt aktiv"],
        &rows,
    )
}

/// Maschinenlesbare Form mit unveränderten IDs, z. B. für `harw diagnose session`.
fn remote_json(sessions: &[SessionSummary]) -> serde_json::Value {
    sessions
        .iter()
        .map(|session| {
            serde_json::json!({
                "id": session.session_id.as_str(),
                "title": session.title,
                "state": session.state,
                "attached": session.attached,
                "updated_at": session.updated_at.to_string(),
                "model": session.model,
            })
        })
        .collect()
}

fn remote_row(session: &SessionSummary) -> Vec<String> {
    let title = session
        .title
        .as_deref()
        .map(plain)
        .filter(|title| !title.trim().is_empty())
        .map_or_else(|| MISSING.to_owned(), |title| truncate(&title));
    vec![
        plain(session.session_id.as_str()),
        title,
        state_label(&session.state),
        session.attached.to_string(),
        format_time(SystemTime::from(session.updated_at)),
    ]
}

fn state_label(state: &HostedState) -> String {
    match state {
        HostedState::Idle => "bereit",
        HostedState::Running => "läuft",
        HostedState::WaitingForApproval => "wartet auf Freigabe",
        HostedState::WaitingForChild => "wartet auf Unteragent",
        HostedState::Queued { depth } => return format!("eingereiht ({depth})"),
        HostedState::Interrupted => "unterbrochen",
        HostedState::Failed => "fehlgeschlagen",
        HostedState::Closed => "geschlossen",
    }
    .to_owned()
}

/// Text eines entfernten Hosts ohne Steuer- und Schreibrichtungszeichen, damit
/// er das Terminal nicht verändern kann.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => char::REPLACEMENT_CHARACTER,
            c if c.is_control() => char::REPLACEMENT_CHARACTER,
            c => c,
        })
        .collect()
}

fn show(printer: &Printer, scope: &Scope, selector: &str) -> Result<(), String> {
    let (text, json) = details(scope, selector)?;
    printer.value(&text, json)
}

/// Detailansicht einer Sitzung als Text und JSON.
fn details(scope: &Scope, selector: &str) -> Result<(String, serde_json::Value), String> {
    let sessions = scope.sessions()?;
    let id = scope
        .resolve(&sessions, selector)
        .map_err(|error| format!("Sitzung nicht gefunden: {error}"))?;
    let Some(session) = sessions.iter().find(|session| session.id == id) else {
        return Err(format!("Sitzung nicht gefunden: {}", id.as_str()));
    };
    let unreadable = metadata_unreadable_label(&scope.home);
    let meta = session.meta.as_ref();
    let created = meta.map(|meta| format_time(SystemTime::from(meta.created_at)));
    let cwd = meta
        .and_then(|meta| meta.cwd.as_ref())
        .map(|path| path.display().to_string());
    let turns = meta.map(|meta| meta.turns);
    let first_message = meta.and_then(|meta| meta.first_user_message.clone());

    let mut text = String::new();
    push_line(&mut text, "ID", session.id.as_str());
    push_line(&mut text, "Titel", &title(session));
    push_line(&mut text, "Erstellt", created.as_deref().unwrap_or(MISSING));
    push_line(
        &mut text,
        "Zuletzt aktiv",
        &format_time(last_active(session)),
    );
    push_line(&mut text, "Projekt", &project(session, unreadable));
    push_line(
        &mut text,
        "Arbeitsverzeichnis",
        cwd.as_deref().unwrap_or(MISSING),
    );
    push_line(
        &mut text,
        "Turns",
        &turns.map_or_else(|| MISSING.to_owned(), |turns| turns.to_string()),
    );
    // Der Pfad einer Sitzung aus einem isolierten Projekt nennt dessen Teil.
    if !scope.is_isolated() {
        push_line(&mut text, "Transcript", &session.path.display().to_string());
    }
    if session.metadata_unreadable {
        push_line(&mut text, "Hinweis", unreadable);
    }
    if let Some(message) = &first_message {
        push_line(&mut text, "Erste Nachricht", message);
    }
    text.push_str(&format!(
        "\nFortsetzen mit: harw session resume {}",
        session.id.as_str()
    ));

    let mut json = serde_json::json!({
        "id": session.id.as_str(),
        "title": meta.and_then(|meta| meta.title.clone()),
        "created_at": meta.map(|meta| meta.created_at.to_string()),
        "last_active": format_time(last_active(session)),
        "project_root": meta
            .and_then(|meta| meta.project_root.as_ref())
            .map(|path| path.display().to_string()),
        "project_key": meta.and_then(|meta| meta.project_key.clone()),
        "cwd": cwd,
        "turns": turns,
        "first_user_message": first_message,
    });
    if !scope.is_isolated() {
        json["transcript"] = session.path.display().to_string().into();
    }
    if session.metadata_unreadable {
        json["metadata_unreadable"] = true.into();
    }
    Ok((text, json))
}

fn push_line(text: &mut String, label: &str, value: &str) {
    text.push_str(&format!("{label:<20}{value}\n"));
}

/// Titel der Sitzung: gesetzter Titel, sonst die gekürzte erste Nachricht.
fn title(session: &DiscoveredSession) -> String {
    let Some(meta) = session.meta.as_ref() else {
        return MISSING.to_owned();
    };
    if let Some(title) = meta
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
    {
        return title.trim().to_owned();
    }
    match meta.first_user_message.as_deref() {
        Some(message) if !message.trim().is_empty() => truncate(message.trim()),
        _ => MISSING.to_owned(),
    }
}

fn truncate(text: &str) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= MAX_TITLE_CHARS {
        return single_line;
    }
    let mut short: String = single_line.chars().take(MAX_TITLE_CHARS - 1).collect();
    short.push('…');
    short
}

/// Projekt der Sitzung; `unreadable` statt eines geratenen Projekts, wenn ihre
/// Metadaten unlesbar sind.
fn project(session: &DiscoveredSession, unreadable: &str) -> String {
    if session.metadata_unreadable {
        return unreadable.to_owned();
    }
    let Some(meta) = session.meta.as_ref() else {
        return MISSING.to_owned();
    };
    if let Some(root) = &meta.project_root {
        return root.display().to_string();
    }
    meta.project_key
        .clone()
        .unwrap_or_else(|| MISSING.to_owned())
}

/// "Zuletzt aktiv": Metadaten-Zeitpunkt, sonst Änderungszeit der Datei.
fn last_active(session: &DiscoveredSession) -> SystemTime {
    session
        .meta
        .as_ref()
        .map(|meta| SystemTime::from(meta.last_opened_at))
        .unwrap_or(session.modified_at)
}

/// Formatiert einen Zeitpunkt in der lokalen Zeitzone (`JJJJ-MM-TT HH:MM`).
fn format_time(time: SystemTime) -> String {
    match jiff::Timestamp::try_from(time) {
        Ok(timestamp) => timestamp
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M")
            .to_string(),
        Err(_) => MISSING.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, Command};
    use crate::runtime_entry::memory_fixture::{World, part_name};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn remote_list_selects_one_host_and_excludes_local_scope() -> TestResult {
        let argv = ["harw", "sessions", "list", "--device", "server", "--json"];
        let cli = Cli::try_parse_from(argv)?;
        assert!(cli.global.json);
        assert!(matches!(
            cli.command,
            Some(Command::Session {
                action: SessionAction::List { all: false, device: Some(alias) }
            }) if alias == "server"
        ));
        let local = Cli::try_parse_from(["harw", "session", "list"])?;
        assert!(matches!(
            local.command,
            Some(Command::Session {
                action: SessionAction::List {
                    all: false,
                    device: None
                }
            })
        ));
        assert!(
            Cli::try_parse_from(["harw", "session", "list", "--all", "--device", "server"])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn remote_rows_keep_exact_ids_and_neutralize_host_text() -> TestResult {
        let session = SessionSummary {
            session_id: SessionId::try_from_str("0192-exact-id")?,
            title: Some("Bau\u{1b}[2J\u{202e}plan".into()),
            tenant: None,
            state: HostedState::Queued { depth: 2 },
            attached: 1,
            updated_at: "2026-12-01T10:00:00Z".parse()?,
            model: None,
        };
        let row = remote_row(&session);
        assert_eq!(row[0], "0192-exact-id");
        assert_eq!(row[1], "Bau\u{fffd}[2J\u{fffd}plan");
        assert_eq!(row[2], "eingereiht (2)");
        let json = remote_json(std::slice::from_ref(&session));
        assert_eq!(json[0]["id"], "0192-exact-id");
        assert_eq!(json[0]["state"]["state"], "queued");
        assert!(json[0]["model"].is_null());
        assert_eq!(remote_json(&[]), serde_json::json!([]));
        Ok(())
    }

    fn scope(world: &World, folder: &Path) -> Result<Scope, Box<dyn std::error::Error>> {
        Ok(Scope::new(
            world.home.clone(),
            world.sessions()?,
            Some(folder.to_path_buf()),
        )?)
    }

    fn ids(rows: &[Vec<String>]) -> Vec<&str> {
        rows.iter().map(|row| row[0].as_str()).collect()
    }

    #[test]
    fn list_and_show_stay_inside_the_project_of_the_folder() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        world.session(&garden, "garden-1")?;
        world.session(&shop, "shop-1")?;
        let part = part_name(&world.memory(&garden)?)?;
        let garden_text = garden.display().to_string();
        let (inside, outside) = (scope(&world, &garden)?, scope(&world, &shop)?);

        for all in [false, true] {
            assert_eq!(ids(&rows(&inside, all)?), ["garden-1"]);
            assert_eq!(ids(&rows(&outside, all)?), ["shop-1"]);
        }

        let (text, json) = details(&inside, "garden-1")?;
        assert!(!text.contains("Transcript") && json.get("transcript").is_none());
        assert!(!text.contains(&part) && !json.to_string().contains(&part));
        let (text, json) = details(&outside, "shop-1")?;
        assert!(text.contains("Transcript") && json["transcript"].is_string());
        assert!(json.get("metadata_unreadable").is_none());

        for (scope, hidden) in [(&inside, "shop-1"), (&outside, "garden-1")] {
            let error = details(scope, hidden).err().ok_or("refusal")?;
            assert!(error.contains(&garden_text), "{error}");
            assert!(!error.contains(&part), "{error}");
        }
        let error = details(&outside, "garden").err().ok_or("unknown prefix")?;
        assert_eq!(
            error,
            "Sitzung nicht gefunden: unbekannte Session-Auswahl: garden"
        );
        Ok(())
    }

    #[test]
    fn unreadable_metadata_is_named_and_healthy_rows_stay_the_same() -> TestResult {
        let world = World::new()?;
        let shop = world.folder("shop")?;
        let broken = world.session(&shop, "broken-1")?;
        world.session(&shop, "healthy-1")?;
        let sessions_root = world.sessions()?;
        let row = |id: &str| -> Result<Vec<String>, Box<dyn std::error::Error>> {
            let rows = rows(&scope(&world, &shop)?, false)?;
            Ok(rows.into_iter().find(|row| row[0] == id).ok_or("row")?)
        };
        let healthy = row("healthy-1")?;
        assert_eq!(healthy[3], shop.display().to_string());
        let sidecar = harw_session_store::meta::meta_path(&sessions_root, &broken);
        std::fs::write(&sidecar, "{broken")?;

        assert_eq!(row("broken-1")?[3], "metadata unreadable");
        assert_eq!(row("healthy-1")?, healthy);
        let (text, json) = details(&scope(&world, &shop)?, "broken-1")?;
        assert!(text.contains("metadata unreadable"), "{text}");
        assert_eq!(json["metadata_unreadable"], true);
        assert_eq!(std::fs::read(&sidecar)?, b"{broken");
        Ok(())
    }

    #[test]
    fn a_folder_that_cannot_be_used_lists_nothing() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        world.damage_registry()?;
        let error = scope(&world, &garden).err().ok_or("refusal")?;
        assert!(error.to_string().contains(&garden.display().to_string()));
        Ok(())
    }
}

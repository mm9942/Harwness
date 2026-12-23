//! Composition-Root-Helfer für `harw`-Einstiege über [`harw_runtime`].
//!
//! # Beschreibung
//! Kleine, seiteneffektarme Bausteine, aus denen ein Einstieg (TUI,
//! One-Shot, Gateway, Job-Worker, Doctor, …) seinen Aufruf von
//! [`harw_runtime::RuntimeAssembly::builder`] zusammensetzt, statt die
//! Montage-Reihenfolge (Spec → Sitzungswurzel → Speicher → Modell → Bau) an
//! jeder Aufrufstelle erneut hinzuschreiben (Vertrag:
//! `docs/design/runtime-contracts.md` §1.3):
//!
//! - [`runtime_spec`] — die Eingangsbeschreibung eines Laufs ohne Overrides.
//! - [`profile_sessions_root`] — das Transkriptverzeichnis des aktiven Profils
//!   (`[session].store_dir`, `[session].journal_format`), angelegt bei Bedarf.
//! - [`transcript_state_store`] — der durable [`StateStore`] darüber.
//! - [`build_assembly`] — die eine Bau-Aufrufstelle, Fehler als `String` für
//!   Aufrufer, die (noch) keinen eigenen Fehlertyp tragen.
//! - [`local_principal`] — der vertrauenswürdige Principal eines lokalen
//!   (TUI/CLI-)Aufrufers, über die vom Kernel bezeugte Prozess-UID.
//! - [`configured_secret_resolver`] — Wrapper um
//!   `crate::secret_store::open_configured_secret_resolver` für lokale
//!   Einstiege.
//! - [`doctor_assembly`] — die Runtime-Montage für `harw doctor`
//!   ([`EntryKind::Doctor`], flüchtiger Speicher, keine Jobs/Freigaben).
//! - [`LocalMemory`] — das eine aufgelöste Projekt-Gedächtnis eines lokalen
//!   Chats; Ledger, Tier- und Fakten-Speicher werden erst danach geöffnet.
//! - [`profile_memory_context`], [`refuse_isolated`] — dieselbe Auflösung für
//!   Einstiege, die nur im Namen des Profils laufen.
//!
//! # Nebenläufigkeit
//! Alle Funktionen sind zustandslos bezüglich `self`;
//! [`profile_sessions_root`] legt ein Verzeichnis an
//! (`std::fs::create_dir_all`), [`LocalMemory::open`] registriert ein
//! gewöhnliches Projekt und legt das Projekt-Home an. Sonst kein I/O außer dem
//! Lesen der Projekt-Registry und dem, das [`build_assembly`]/
//! [`doctor_assembly`] über den Builder und [`configured_secret_resolver`]
//! über den versiegelten Speicher auslösen.
//!
//! # Fehler
//! [`profile_sessions_root`], [`build_assembly`], [`configured_secret_resolver`]
//! und [`doctor_assembly`] geben `Err(String)` ohne Geheimnisse zurück — nur
//! Pfade und die `Display`-Form der Fach-Fehler (siehe
//! [`harw_runtime::RuntimeError`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_config::{ResolvedConfig, SessionSection};
use harw_core::{InMemoryStateStore, SessionThreadMapper, StateStore, TranscriptStateStore};
use harw_home::{
    MemoryRequest, ProjectMemoryState, ResolvedHomeContext, SessionBinding, UiaPrincipal,
    active_profile_name, profile_dir,
};
use harw_protocol::SessionEvent;
use harw_registry_defaults::ConfigAgents;
use harw_registry_defaults::embedded_agents::builtin_agent_definitions;
use harw_runtime::{
    EmbeddedAgent, EntryKind, ModelSource, RuntimeAssembly, RuntimeSpec, RuntimeStores,
    discover_memory_project, open_home_context, resolve_home_context, session_binding,
};
use harw_session_store::{PartId, TranscriptStore};
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind, SessionId};
use tokio::sync::mpsc::UnboundedSender;

/// Baut das [`EmbeddedAgent`] aus der verifizierten eingebetteten UIA
/// ([`crate::embedded_uia::EmbeddedUia`]), falls dieser Prozess eine native,
/// personalisierte harw ist.
///
/// # Beschreibung
/// [`crate::embedded_uia::verify_embedded`] verifiziert das Artefakt und
/// dessen `user-interface`-Rolle bereits beim Start; diese Funktion baut
/// daraus zusätzlich das vollständige [`EmbeddedAgent`]
/// (`harw-runtime`, Welle 3A), über das die Montage die UIA erreicht
/// ([`RuntimeSpec::embedded`]) — dieselbe Struktur, die
/// `EntryKind::CompiledAgent` für einen eigenständigen kompilierten Agenten
/// nutzt. `None`, wenn dieser Prozess keine eingebettete UIA trägt oder das
/// Artefakt (das schon einmal verifiziert wurde) sich unerwartet nicht noch
/// einmal als Bundle lesen lässt.
fn embedded_uia_agent() -> Option<Arc<EmbeddedAgent>> {
    #[cfg(all(
        target_os = "linux",
        any(feature = "eop-client-gateway", feature = "eop-dual-plane")
    ))]
    if crate::embedded_uia::gateway_selected() {
        return crate::embedded_uia::profiled::gateway_agent();
    }
    let uia = crate::embedded_uia::embedded_uia()?;
    let bundle = harw_agent_artifact::Bundle::from_artifact(&uia.artifact).ok()?;
    EmbeddedAgent::from_bundle(bundle, &uia.artifact)
        .ok()
        .map(Arc::new)
}

/// Baut die Eingangsbeschreibung eines Laufs ohne explizite Overrides.
///
/// # Beschreibung
/// `mode_override`, `active_agent`, `reasoning_effort`, `approval_override`
/// und `model_override` bleiben `None`: sie sind Sache des Einstiegs
/// (`--agent`, `--effort`, `--approval`, `--model`, expliziter Modus), nicht
/// dieser Vorlage. `home`/`cwd` werden über [`Path::to_path_buf`] übernommen.
///
/// # Argumente
/// - `entry` ([`EntryKind`]): der Einstieg; bestimmt über
///   [`EntryKind::profile`] alle Rechte des Laufs.
/// - `home` (`&Path`): aufgelöster Root-Space (`~/.harw` bzw. `HARW_HOME`).
/// - `cwd` (`&Path`): Arbeitsverzeichnis des Laufs.
/// - `principal` ([`Principal`]): vertrauenswürdig ermittelter Aufrufer.
///
/// # Rückgabe
/// Eine [`RuntimeSpec`] mit den vier übergebenen Werten und keinem Override.
#[must_use]
pub(crate) fn runtime_spec(
    entry: EntryKind,
    home: &Path,
    cwd: &Path,
    principal: Principal,
) -> RuntimeSpec {
    RuntimeSpec {
        entry,
        home: home.to_path_buf(),
        cwd: cwd.to_path_buf(),
        principal,
        mode_override: None,
        active_agent: None,
        reasoning_effort: None,
        approval_override: None,
        model_override: None,
        // #22 Welle 3: eine native, personalisierte harw trägt ihre UIA im
        // Binary (`crate::embedded_uia::embedded_uia`); die Laufzeit selbst
        // kennt `harw-cli` nicht und bekommt sie ausschließlich hierüber
        // (`RuntimeAssembly` bevorzugt sie dann über
        // `harness.active_uia_definition`, siehe
        // `harw-runtime/src/assembly.rs::resolve_embedded_uia`). `None` in
        // jedem gewöhnlichen (nicht personalisierten) Build.
        embedded: embedded_uia_agent(),
        // A DualPlane gateway may install a private child backend after
        // revalidating the hosted creator for the selected root.
        child_backend: None,
    }
}

/// Einziges vom [`TranscriptStore`] unterstütztes Journal-Format
/// (`[session].journal_format`): eine JSON-Zeile je Datensatz.
const SUPPORTED_JOURNAL_FORMAT: &str = "jsonl";

/// Löst das Transkriptverzeichnis des aktiven Profils auf und legt es an.
///
/// # Beschreibung
/// Das aktive Profil folgt `HARW_PROFILE`/der `active_profile`-Zeigerdatei
/// ([`active_profile_name`]); der Profilordner selbst folgt
/// [`profile_dir`]. Der Speicherort kommt aus `[session].store_dir` der
/// vertrauten Home- und Profil-Layer ([`session_store_settings`]):
/// ein absoluter Pfad wird unverändert übernommen, ein relativer gegen den
/// Profilordner (innerhalb des HARW-Homes) aufgelöst — der Default
/// `"sessions"` ergibt damit wie bisher `<profil>/sessions`.
/// `[session].journal_format` wird geprüft: der [`TranscriptStore`] kennt
/// nur `"jsonl"`; jeder andere Wert erzeugt eine `tracing::warn!`-Zeile und
/// es wird trotzdem JSONL geschrieben. Das Verzeichnis wird über
/// [`std::fs::create_dir_all`] angelegt, falls es noch nicht existiert —
/// ohne durables Transkriptverzeichnis gibt es keinen [`StateStore`] für
/// diesen Lauf.
///
/// # Argumente
/// - `home` (`&Path`): aufgelöster Root-Space.
///
/// # Rückgabe
/// Den angelegten Pfad (Default `<profil>/sessions`).
///
/// # Fehler
/// `Err(String)`, wenn der Profilname ungültig ist
/// ([`harw_home::HomeError`]) oder das Verzeichnis nicht angelegt werden
/// kann. Der Fehlertext nennt den Pfad, aber keine Geheimnisse — es gibt
/// hier keine. Eine nicht ladbare Konfiguration ist hier **kein** Fehler:
/// sie wird gewarnt und der Default verwendet (die eigentliche
/// Konfigurationsprüfung meldet sie beim Montieren der Runtime).
pub(crate) fn profile_sessions_root(home: &Path) -> Result<PathBuf, String> {
    let profile = active_profile_name(home);
    let dir = profile_dir(home, &profile).map_err(|error| {
        format!("could not resolve the profile directory for profile '{profile}': {error}")
    })?;
    let settings = session_store_settings(home, &dir);
    let sessions_root = resolve_store_dir(&dir, &settings.store_dir);
    check_journal_format(&settings.journal_format);
    std::fs::create_dir_all(&sessions_root).map_err(|error| {
        format!(
            "could not create the sessions directory at '{}': {error}",
            sessions_root.display()
        )
    })?;
    Ok(sessions_root)
}

/// Liest `[session]` aus den vertrauten Home- und Profil-Layern.
///
/// # Beschreibung
/// Lädt ausschließlich `home` und `profile_dir` über
/// [`harw_config::discover_config`] — kein Repo-Layer, denn `[session]` ist
/// profilbezogen und wird aus nicht vertrauten Repos nie übernommen.
/// Scheitert das Laden, wird gewarnt und [`SessionSection::default`]
/// zurückgegeben.
///
/// # Argumente
/// - `home` (`&Path`): aufgelöster Root-Space.
/// - `profile_dir` (`&Path`): Ordner des aktiven Profils.
///
/// # Rückgabe
/// Die wirksame [`SessionSection`].
fn session_store_settings(home: &Path, profile_dir: &Path) -> SessionSection {
    let layers = [home.to_path_buf(), profile_dir.to_path_buf()];
    match harw_config::discover_config(&layers) {
        Ok(config) => config.harness.session,
        Err(error) => {
            tracing::warn!(
                %error,
                "session store: configuration not loadable, using default [session] settings"
            );
            SessionSection::default()
        }
    }
}

/// Löst `[session].store_dir` gegen den Profilordner auf.
///
/// # Argumente
/// - `profile_dir` (`&Path`): Ordner des aktiven Profils.
/// - `store_dir` (`&str`): konfigurierter Wert; leer (nach `trim`) bedeutet
///   Default `"sessions"`.
///
/// # Rückgabe
/// `store_dir` selbst, wenn absolut; sonst `profile_dir.join(store_dir)`.
fn resolve_store_dir(profile_dir: &Path, store_dir: &str) -> PathBuf {
    let trimmed = store_dir.trim();
    if trimmed.is_empty() {
        tracing::warn!("session store: empty [session].store_dir, using 'sessions'");
        return profile_dir.join("sessions");
    }
    let configured = Path::new(trimmed);
    if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        profile_dir.join(configured)
    }
}

/// Prüft `[session].journal_format` gegen das einzige unterstützte Format.
///
/// # Beschreibung
/// Groß-/Kleinschreibung und umgebende Leerzeichen werden ignoriert. Jeder
/// andere Wert als `"jsonl"` erzeugt eine Warnung; der Lauf schreibt
/// trotzdem JSONL.
///
/// # Rückgabe
/// `true`, wenn das Format unterstützt wird.
fn check_journal_format(journal_format: &str) -> bool {
    let supported = journal_format
        .trim()
        .eq_ignore_ascii_case(SUPPORTED_JOURNAL_FORMAT);
    if !supported {
        tracing::warn!(
            journal_format = %journal_format,
            supported = SUPPORTED_JOURNAL_FORMAT,
            "session store: unsupported [session].journal_format, writing jsonl instead"
        );
    }
    supported
}

/// Baut den durablen Verlaufsspeicher eines Laufs über [`TranscriptStore`].
///
/// # Argumente
/// - `sessions_root` (`&Path`): Wurzel der Transkript-Dateien, typischerweise
///   das Ergebnis von [`profile_sessions_root`].
/// - `mapper` ([`SessionThreadMapper`]): leitet aus einer [`harw_types::SessionId`]
///   deterministisch den [`harw_types::ThreadRef`] ab, unter dem der
///   Verlauf abgelegt wird (muss über Prozessneustarts hinweg stabil sein).
///
/// # Rückgabe
/// `Arc<dyn StateStore>` — ein [`TranscriptStateStore`] über einem frisch
/// gebauten [`TranscriptStore`] für `sessions_root`.
#[must_use]
pub(crate) fn transcript_state_store(
    sessions_root: &Path,
    mapper: SessionThreadMapper,
) -> Arc<dyn StateStore> {
    Arc::new(TranscriptStateStore::new(
        TranscriptStore::new(sessions_root),
        mapper,
    ))
}

/// Montiert eine [`RuntimeAssembly`] aus Spec, Modell und Speichern.
///
/// # Beschreibung
/// Dünner Wrapper um [`RuntimeAssembly::builder`]: setzt die beiden
/// Pflichtfelder ([`harw_runtime::RuntimeAssemblyBuilder::model`],
/// [`harw_runtime::RuntimeAssemblyBuilder::stores`]), hängt bei `Some`
/// den Sitzungs-Ereigniskanal an
/// ([`harw_runtime::RuntimeAssemblyBuilder::session_events`]) und baut. Ein
/// Einstieg mit [`harw_runtime::SpawnerPolicy::None`] (z. B.
/// [`EntryKind::LocalEcho`]) braucht keinen Kanal — `session_events: None`
/// baut dort unverändert durch, weil
/// [`harw_runtime::RuntimeAssemblyBuilder::build`] den Kanal nur für
/// [`harw_runtime::SpawnerPolicy::BuiltinRoles`] verlangt.
///
/// # Argumente
/// - `spec` ([`RuntimeSpec`]): die Eingangsbeschreibung, z. B. aus
///   [`runtime_spec`].
/// - `model` ([`ModelSource`]): Quelle des Wurzel-Modells.
/// - `stores` ([`RuntimeStores`]): die durablen Speicher des Laufs.
/// - `session_events` (`Option<UnboundedSender<SessionEvent>>`): Kanal der
///   Sitzungs-Ereignisse; `None`, wenn der Einstieg keine Kind-Agenten
///   spawnt.
///
/// # Rückgabe
/// Die fertig montierte [`RuntimeAssembly`].
///
/// # Fehler
/// `Err(String)` mit der `Display`-Form von [`harw_runtime::RuntimeError`],
/// wenn der Bau in einer der Montagephasen scheitert (Konfiguration,
/// Vertrauen, Projekterkennung, Sandbox, Registry, Provider, Speicher,
/// Spawner).
pub(crate) fn build_assembly(
    spec: RuntimeSpec,
    model: ModelSource,
    stores: RuntimeStores,
    session_events: Option<UnboundedSender<SessionEvent>>,
) -> Result<RuntimeAssembly, String> {
    let mut builder = RuntimeAssembly::builder(spec).model(model).stores(stores);
    if let Some(events) = session_events {
        builder = builder.session_events(events);
    }
    builder.build().map_err(|error| error.to_string())
}

/// Baut den vertrauenswürdigen [`Principal`] eines lokalen Aufrufers.
///
/// # Beschreibung
/// Deckt die beiden lokalen Eingangsflächen ab, an denen `harw` selbst den
/// Prozess-Eigentümer authentifiziert: [`IngressSurface::Tui`] und
/// [`IngressSurface::Cli`] (Vertrag `docs/design/runtime-contracts.md`
/// §1.3, E4: lokaler Principal Tier [`PermissionTier::Operator`]). Die
/// Kennung ist die vom Kernel bezeugte Prozess-UID
/// (`rustix::process::getuid`, dasselbe Muster wie
/// `crate::runtime_web::web_principal` für den Web-Einstieg,
/// `harw-cli/src/web.rs:198`) — nie ein Wert aus Konfiguration oder
/// Modelltext.
///
/// **Andere Eingangsflächen:** diese Funktion baut auch für jede andere
/// [`IngressSurface`] anstandslos einen Principal (kein `panic!`) — sie
/// prüft `surface` nicht gegen eine Zulassungsliste. Sinnvoll ist das
/// Ergebnis aber nur für `Tui`/`Cli`: alle anderen Flächen (Web, Mcp,
/// Telegram, Gateway, JobWorker, Child) haben eigene, an ihre
/// Vertrauensgrenze angepasste Principal-Konstruktoren
/// (`crate::runtime_web::web_principal`,
/// `crate::runtime_gateway::channel_principal`, `job_principal`, …) und
/// dürfen diese Funktion nicht für sich verwenden. Aufrufer sind dafür
/// verantwortlich, nur `Tui` oder `Cli` zu übergeben.
///
/// # Argumente
/// - `surface` ([`IngressSurface`]): die lokale Eingangsfläche des Laufs;
///   praktisch immer `Tui` oder `Cli`.
///
/// # Rückgabe
/// Ein [`Principal`] mit [`PrincipalKind::Human`], Kennung `"uid:<uid>"`
/// und Stufe [`PermissionTier::Operator`].
#[must_use]
pub(crate) fn local_principal(surface: IngressSurface) -> Principal {
    let uid = rustix::process::getuid().as_raw();
    Principal::trusted_ingress(
        PrincipalKind::Human,
        format!("uid:{uid}"),
        surface,
        PermissionTier::Operator,
    )
}

/// Öffnet — falls konfiguriert — den versiegelten Secret-Resolver für einen
/// lokalen Einstieg.
///
/// # Beschreibung
/// Dünner Wrapper um
/// `crate::secret_store::open_configured_secret_resolver_for_active_provider`,
/// der das konkrete `ConfiguredSecretResolver` auf dasselbe Trait-Objekt
/// castet wie
/// `harw-cli/src/gateway.rs::open_gateway_secret_resolver`
/// (`Arc::new(resolver) as Arc<dyn harw_provider_http::SecretResolver + Send + Sync>`),
/// damit lokale Einstiege (TUI, One-Shot, Doctor) denselben Vertrag
/// nutzen können, ohne den Gateway-spezifischen Fehlerpräfix `"gateway: "`
/// zu erben.
///
/// Anders als der Gateway-Pfad wertet dieser Wrapper die KEK-Pflicht
/// **verzögert** aus — nur für `config.harness.default_provider`, den
/// Provider, den `ModelSource::Configured` für diesen Lauf tatsächlich
/// verwendet (`crate::model::build_root_model_with_resolver`). Ein anderer,
/// aktivierter Provider mit `secrets:`-Referenz, den dieser Lauf nie
/// anspricht, verlangt dadurch kein KEK mehr — dieselbe Nicht-Fatal-Haltung
/// wie hängende Katalog-Referenzen
/// (`harw_config::ResolvedConfig::compute_diagnostics`).
///
/// # Argumente
/// - `home` (`&Path`): aufgelöster Root-Space (`~/.harw` bzw. `HARW_HOME`).
/// - `config` (`&ResolvedConfig`): die bereits aufgelöste Konfiguration des
///   Laufs (z. B. aus `harw_runtime::load_config`).
///
/// # Rückgabe
/// `Some(resolver)`, wenn der tatsächlich verwendete Provider
/// (`default_provider`) eine `secrets:`-Referenz nutzt und der versiegelte
/// Speicher geöffnet werden konnte; `None` sonst — auch dann, wenn ein
/// *anderer*, von diesem Lauf nicht verwendeter Provider `secrets:` nutzen
/// würde.
///
/// # Fehler
/// `Err(String)` ohne Geheimnisinhalt — fehlendes KEK, nicht ladbares
/// KEK-Material oder ein nicht zu öffnender versiegelter Speicher (siehe
/// `crate::secret_store::open_configured_secret_resolver_for_active_provider`).
pub(crate) fn configured_secret_resolver(
    home: &Path,
    config: &ResolvedConfig,
) -> Result<Option<Arc<dyn harw_provider_http::SecretResolver + Send + Sync>>, String> {
    let resolver =
        crate::secret_store::open_configured_secret_resolver_for_active_provider(home, config)?;
    // `doc.read_pdf` (docs/design/doc_read_pdf_design.md §W4): dieser Wrapper
    // ist der eine Ort, an dem sowohl `chat`/TUI (`chat.rs`) als auch `harw
    // analyze` (`main.rs::cmd_analyze`) ihren Secret-Resolver für einen
    // konfigurierten Provider öffnen; installiert hier statt an jeder
    // Aufrufstelle einzeln, ohne die Laufzeitpfade sonst zu ändern.
    crate::doc_ocr::install_doc_ocr(
        config,
        Some(home),
        resolver
            .as_ref()
            .map(|resolver| resolver as &dyn harw_provider_http::SecretResolver),
    );
    Ok(resolver.map(|resolver| {
        Arc::new(resolver) as Arc<dyn harw_provider_http::SecretResolver + Send + Sync>
    }))
}

/// Montiert die Runtime für `harw doctor`.
///
/// # Beschreibung
/// [`EntryKind::Doctor`] führt laut Reduktionstabelle keine Modell-Turns
/// aus; die Montage trägt deshalb ausschließlich ein
/// [`ModelSource::Echo`]-Root-Modell (`"doctor"`, nie aufgerufen) und einen
/// flüchtigen [`InMemoryStateStore`] — ein Doctor-Lauf hinterlässt keinen
/// durablen Verlauf. Weder Jobs noch durable Freigaben: `job_store` und
/// `approval_store` bleiben `None`. Principal über
/// [`local_principal`]`(`[`IngressSurface::Cli`]`)`, da `harw doctor` ein
/// nicht-interaktiver CLI-Aufruf ist. Baut über [`build_assembly`], ohne
/// Sitzungsereignis-Kanal (`session_events: None`) — passend zu
/// [`EntryKind::Doctor`]s `SpawnerPolicy::None`.
///
/// # Argumente
/// - `home` (`&Path`): aufgelöster Root-Space.
/// - `cwd` (`&Path`): Arbeitsverzeichnis des Aufrufs.
///
/// # Rückgabe
/// Die fertig montierte [`RuntimeAssembly`] für Doctor-Nachweise
/// (`rights_snapshot`, `spawn_context`, …).
///
/// # Fehler
/// `Err(String)` mit Präfix `"doctor: "` und der `Display`-Form von
/// [`harw_runtime::RuntimeError`], wenn der Bau in einer der
/// Montagephasen scheitert (Konfiguration, Vertrauen, Projekterkennung,
/// Sandbox, Registry, Speicher).
pub(crate) fn doctor_assembly(home: &Path, cwd: &Path) -> Result<RuntimeAssembly, String> {
    let principal = local_principal(IngressSurface::Cli);
    let spec = runtime_spec(EntryKind::Doctor, home, cwd, principal);
    let stores = RuntimeStores {
        state_store: Arc::new(InMemoryStateStore::new()),
        job_store: None,
        approval_store: None,
    };
    // Ein Eintrag mit Kind-Spawner (z. B. eine aktive UIA) verlangt einen
    // Sitzungs-Ereigniskanal. Doctor liest nur den Rechte-Schnappschuss und
    // startet keine Sitzung; der Empfänger wird bewusst nicht gehalten, damit
    // `harw doctor` (ein kurzlebiger Aufruf) ihn nicht durchreichen muss — der
    // kleine Rest endet mit dem Prozess.
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    std::mem::forget(event_rx);
    build_assembly(
        spec,
        ModelSource::Echo("doctor".to_owned()),
        stores,
        Some(event_tx),
    )
    .map_err(|error| format!("doctor: {error}"))
}

/// Gemeldet, wenn sich Zustand, Teil oder Schreibwurzel seit dem Start
/// geändert haben: die geöffneten Speicher gehören dann nicht mehr zum Projekt.
const MEMORY_CHANGED: &str = "Das Projekt-Gedächtnis hat sich geändert; bitte neu starten.";

/// Die Identität, unter der ein lokaler Lauf Projekt-Gedächtnis schreibt.
///
/// Folgt der Auswahl der Montage: `--agent` bzw. ein konfigurierter
/// Wurzel-Agent und jeder Einstieg ohne UIA laufen im Namen des Profils;
/// Tui und One-Shot unter der eingebetteten, sonst der konfigurierten UIA. Es
/// zählt die ID der Definition, nicht ihr Name in der Konfiguration.
/// `spec.active_agent` muss deshalb vorher gesetzt sein.
///
/// `None`: die konfigurierte UIA ist nicht bekannt. Ob das ein Fehler ist,
/// entscheidet die Montage; die persönliche UIA-Arbeit ersetzt die Auswahl.
///
/// # Errors
/// Die eingebauten Definitionen sind nicht ladbar oder die Identität ist
/// ungültig.
pub(crate) fn memory_principal(
    spec: &RuntimeSpec,
    config: &ResolvedConfig,
    agents: &ConfigAgents,
    profile: &str,
) -> Result<Option<UiaPrincipal>, String> {
    let uia_entry = matches!(spec.entry, EntryKind::Tui | EntryKind::OneShot);
    let principal = if spec.active_agent.is_some() || !uia_entry {
        UiaPrincipal::profile_root(profile)
    } else if let Some(embedded) = spec.embedded.as_deref() {
        let ir = harw_agent_dsl::executable::ExecutableAgentIr::from(embedded.root_ir());
        UiaPrincipal::local_definition(profile, ir.id().to_string())
    } else if let Some(name) = config.harness.active_uia_definition.as_deref() {
        let definition = match agents.executable_agents.get(name) {
            Some(ir) => Some(ir.id().to_string()),
            None => builtin_agent_definitions(&agents.executable_agents)
                .map_err(|error| error.to_string())?
                .get(name)
                .map(|ir| ir.id().to_string()),
        };
        let Some(definition) = definition else {
            return Ok(None);
        };
        UiaPrincipal::local_definition(profile, definition)
    } else {
        // Ohne UIA lehnt die Montage den Einstieg mit ihrer eigenen Meldung ab.
        UiaPrincipal::profile_root(profile)
    };
    principal.map(Some).map_err(|error| error.to_string())
}

/// Das einmal aufgelöste Projekt-Gedächtnis eines lokalen Chats.
///
/// Alles, was der Chat an Projektspeichern öffnet, stammt aus
/// [`Self::context`]. Vor jedem Start und jeder Übernahme einer Sitzung prüft
/// [`Self::check_session`], dass Sitzung und Ordner noch zusammengehören.
#[derive(Clone)]
pub(crate) struct LocalMemory {
    request: MemoryRequest,
    profile: String,
    sessions_root: PathBuf,
    context: Arc<ResolvedHomeContext>,
    /// Die UIA ließ sich nicht bestimmen; `request.principal` ist dann nur ein
    /// Ersatz.
    unknown_uia: bool,
}

impl LocalMemory {
    /// Die UIA dieses Chats; `None`, wenn sie unbekannt ist. Nie ersatzweise
    /// das Profil.
    pub(crate) fn principal(&self) -> Option<&UiaPrincipal> {
        (!self.unknown_uia).then_some(&self.request.principal)
    }

    /// Löst das Projekt für einen Chat auf, der gleich arbeitet: registriert
    /// ein gewöhnliches Projekt und legt das Projekt-Home an.
    ///
    /// # Errors
    /// Projekt nicht erkennbar, nicht benutzbar oder nicht anlegbar, oder ein
    /// isoliertes Projekt mit unbekannter UIA. Ein Fehler heißt nie
    /// „gewöhnlich".
    ///
    /// # Concurrency
    /// Wartet bis zu zehn Sekunden auf die Sperre der Projekt-Registry.
    pub(crate) fn open(
        spec: &RuntimeSpec,
        config: &ResolvedConfig,
        agents: &ConfigAgents,
        sessions_root: &Path,
    ) -> Result<Self, String> {
        Self::with(spec, config, agents, sessions_root, open_home_context)
    }

    /// Wie [`Self::open`], schreibt aber nichts; für Listen und Prüfungen.
    ///
    /// # Errors
    /// Wie [`Self::open`].
    pub(crate) fn resolve(
        spec: &RuntimeSpec,
        config: &ResolvedConfig,
        agents: &ConfigAgents,
        sessions_root: &Path,
    ) -> Result<Self, String> {
        Self::with(spec, config, agents, sessions_root, resolve_home_context)
    }

    fn with(
        spec: &RuntimeSpec,
        config: &ResolvedConfig,
        agents: &ConfigAgents,
        sessions_root: &Path,
        resolve: fn(&MemoryRequest, &str) -> harw_runtime::RuntimeResult<ResolvedHomeContext>,
    ) -> Result<Self, String> {
        let home = std::path::absolute(&spec.home).map_err(|error| error.to_string())?;
        let profile = active_profile_name(&home);
        let principal = memory_principal(spec, config, agents, &profile)?;
        let unknown_uia = principal.is_none();
        let request = MemoryRequest {
            principal: match principal {
                Some(principal) => principal,
                None => UiaPrincipal::profile_root(profile.as_str())
                    .map_err(|error| error.to_string())?,
            },
            part_base: profile_dir(&home, &profile).map_err(|error| error.to_string())?,
            home,
            cwd: spec.cwd.clone(),
            project: discover_memory_project(&spec.cwd, &config.harness)
                .map_err(|error| error.to_string())?,
            session: SessionBinding::New,
        };
        // Nur ein Teil hängt an der Identität. Mit unbekannter UIA wird deshalb
        // nichts angelegt; ein gewöhnliches Projekt überlässt den Fehler der
        // Montage.
        let context = if unknown_uia {
            resolve_home_context(&request, &profile)
        } else {
            resolve(&request, &profile)
        };
        let context = context.map_err(|error| error.to_string())?;
        if unknown_uia && context.memory.state() == ProjectMemoryState::Isolated {
            let name = config.harness.active_uia_definition.as_deref();
            return Err(format!(
                "UIA '{}' did not resolve",
                name.unwrap_or_default()
            ));
        }
        Ok(Self {
            request,
            profile,
            sessions_root: sessions_root.to_path_buf(),
            context: Arc::new(context),
            unknown_uia,
        })
    }

    /// Der Kontext, aus dem alle Projektspeicher dieses Chats stammen.
    pub(crate) fn context(&self) -> &Arc<ResolvedHomeContext> {
        &self.context
    }

    /// Ob das Projekt ein eigenes, getrenntes Gedächtnis hat.
    pub(crate) fn is_isolated(&self) -> bool {
        self.context.memory.state() == ProjectMemoryState::Isolated
    }

    /// Der Teil, dessen Sitzungen zu diesem Projekt gehören; `None` außer beim
    /// isolierten Projekt.
    ///
    /// # Errors
    /// Der Teil des isolierten Projekts lässt sich nicht bestimmen.
    pub(crate) fn session_part(&self) -> Result<Option<PartId>, String> {
        if !self.is_isolated() {
            return Ok(None);
        }
        self.context
            .memory
            .part()
            .and_then(|part| PartId::parse(part.as_str()).ok())
            .map(Some)
            .ok_or_else(|| "Das isolierte Projekt lässt sich nicht bestimmen.".to_owned())
    }

    /// Prüft, dass `session` (oder eine neue Sitzung) in diesem Ordner
    /// weitergehen darf und das Projekt-Gedächtnis noch dasselbe ist. Schreibt
    /// nichts.
    ///
    /// # Errors
    /// Die Sitzung gehört zu einem anderen Projekt (der Text nennt dessen
    /// Ordner), ihre Zuordnung ist nicht prüfbar, oder das Gedächtnis hat sich
    /// seit dem Start geändert.
    pub(crate) fn check_session(&self, session: Option<&SessionId>) -> Result<(), String> {
        let request = MemoryRequest {
            session: session.map_or(SessionBinding::New, |session| {
                session_binding(&self.sessions_root, session)
            }),
            ..self.request.clone()
        };
        let now =
            resolve_home_context(&request, &self.profile).map_err(|error| error.to_string())?;
        let (now, then) = (&now.memory, &self.context.memory);
        if now.state() == then.state()
            && now.part() == then.part()
            && now.write_root() == then.write_root()
        {
            Ok(())
        } else {
            Err(MEMORY_CHANGED.to_owned())
        }
    }
}

/// Löst das Projekt-Gedächtnis von `cwd` im Namen des Profils auf, ohne die
/// Konfiguration zu laden und ohne etwas zu schreiben.
///
/// # Errors
/// Ordner nicht erkennbar oder nicht benutzbar; der Text nennt Ordner und Grund.
pub(crate) fn profile_memory_context(
    home: &Path,
    cwd: &Path,
) -> Result<ResolvedHomeContext, String> {
    let home = std::path::absolute(home).map_err(|error| error.to_string())?;
    let profile = active_profile_name(&home);
    let request = MemoryRequest {
        principal: UiaPrincipal::profile_root(profile.as_str())
            .map_err(|error| error.to_string())?,
        part_base: profile_dir(&home, &profile).map_err(|error| error.to_string())?,
        home,
        cwd: cwd.to_path_buf(),
        project: harw_home::discover_project(cwd, &[]).map_err(|error| error.to_string())?,
        session: SessionBinding::New,
    };
    resolve_home_context(&request, &profile).map_err(|error| error.to_string())
}

/// Lehnt `what` in einem isolierten Projekt ab: der Einstieg schreibt noch in
/// die Speicher des Profils. Schreibt nichts.
///
/// # Errors
/// Isoliertes Projekt, oder ein Ordner, der nicht benutzbar ist
/// ([`profile_memory_context`]).
pub(crate) fn refuse_isolated(home: &Path, cwd: &Path, what: &str) -> Result<(), String> {
    if profile_memory_context(home, cwd)?.memory.state() == ProjectMemoryState::Isolated {
        return Err(format!(
            "{what} ist in einem Projekt mit eigenem Gedächtnis noch nicht verfügbar"
        ));
    }
    Ok(())
}

/// Ein Home mit Projekten für die Gedächtnis-Tests dieses Crates.
#[cfg(test)]
pub(crate) mod memory_fixture {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, SessionInventory, activate_create, begin_create,
        prepare_create,
    };
    use harw_session_store::{RecordKind, TranscriptRecord};
    use harw_types::ThreadRef;

    pub(crate) const UIA: &str = "harwness.agent.memory-uia@1";

    /// `<tempdir>/user` mit Harwness-Home und Projektordnern darin; direkt im
    /// Tempdir endet die Projektsuche.
    pub(crate) struct World {
        _dir: tempfile::TempDir,
        user: PathBuf,
        pub(crate) home: PathBuf,
    }

    impl World {
        /// Ein gescaffoldetes Home mit der aktiven UIA [`UIA`].
        pub(crate) fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir().map_err(ctx("world"))?;
            let user = std::fs::canonicalize(dir.path())
                .map_err(ctx("canonical world"))?
                .join("user");
            let home = user.join(".harw");
            harw_home::ensure_home(&home).map_err(ctx("scaffold home"))?;
            let profile = home.join("profiles/default");
            let agent = profile.join("agents/memory-uia");
            std::fs::create_dir_all(&agent).map_err(ctx("uia dir"))?;
            std::fs::write(
                agent.join("definition.toml"),
                format!(
                    "schema = \"harwness.agent/v1\"\nid = \"{UIA}\"\nversion = \"1.0.0\"\n\
                     role = \"user-interface\"\nspecialization = \"terminal-ui\"\n"
                ),
            )
            .map_err(ctx("uia definition"))?;
            let config = profile.join("config.toml");
            let existing = std::fs::read_to_string(&config).map_err(ctx("profile config"))?;
            // Vorangestellt: die Vorlage endet in einer offenen Tabelle.
            std::fs::write(
                &config,
                format!("active_uia_definition = \"{UIA}\"\n\n{existing}"),
            )
            .map_err(ctx("activate uia"))?;
            Ok(Self {
                _dir: dir,
                user,
                home,
            })
        }

        pub(crate) fn folder(&self, name: &str) -> TestResult<PathBuf> {
            let folder = self.user.join(name);
            std::fs::create_dir_all(&folder).map_err(ctx("project folder"))?;
            Ok(folder)
        }

        pub(crate) fn profile_dir(&self) -> PathBuf {
            self.home.join("profiles/default")
        }

        pub(crate) fn sessions(&self) -> TestResult<PathBuf> {
            profile_sessions_root(&self.home).map_err(TestError::Unexpected)
        }

        /// Ein neuer Projektordner mit eigenem Gedächtnis.
        pub(crate) fn isolated(&self, name: &str) -> TestResult<PathBuf> {
            let folder = self.folder(name)?;
            let request = CreateIsolated {
                folder: folder.clone(),
                name: "Garden".to_owned(),
                request_id: harw_home::project_key(&folder),
                principal: UiaPrincipal::profile_root("default").map_err(ctx("principal"))?,
                read_general: false,
                include_unknown_origin: false,
                read_projects: false,
                released: false,
                part_base: self.profile_dir(),
            };
            let record = begin_create(
                &self.home,
                &request,
                &SessionInventory::complete(Vec::new()),
            )
            .map_err(ctx("begin create"))?;
            let Some(PendingOperation::Create { operation, .. }) = &record.pending else {
                return Err(TestError::Missing("open creation"));
            };
            prepare_create(&self.home, &record.id, operation).map_err(ctx("prepare create"))?;
            activate_create(&self.home, &record.id, operation).map_err(ctx("activate create"))?;
            Ok(folder)
        }

        pub(crate) fn damage_registry(&self) -> TestResult {
            let path = harw_home::project_registry_path(&self.home);
            std::fs::write(path, "not a registry").map_err(ctx("damage registry"))
        }

        /// Das Gedächtnis, das der Chat in `folder` hätte.
        pub(crate) fn memory(&self, folder: &Path) -> TestResult<LocalMemory> {
            let principal = local_principal(IngressSurface::Tui);
            let spec = runtime_spec(EntryKind::Tui, &self.home, folder, principal);
            let (config, agents, _trust) =
                harw_runtime::load_config_with_agents(&spec).map_err(ctx("load config"))?;
            LocalMemory::open(&spec, &config, &agents, &self.sessions()?)
                .map_err(TestError::Unexpected)
        }

        /// Eine Sitzung mit einer Nachricht, wie sie der Chat in `folder`
        /// angelegt hätte.
        pub(crate) fn session(&self, folder: &Path, id: &str) -> TestResult<SessionId> {
            let sessions = self.sessions()?;
            let id = SessionId::from_str(id);
            harw_runtime::bind_new_session(self.memory(folder)?.context(), &sessions, &id)
                .map_err(ctx("bind session"))?;
            TranscriptStore::new(&sessions)
                .append(&TranscriptRecord::new(
                    id.clone(),
                    ThreadRef::from_str("root"),
                    0,
                    jiff::Timestamp::now(),
                    RecordKind::Item,
                    serde_json::json!({
                        "type": "user_message",
                        "content": [{ "type": "text", "text": "Hallo" }],
                    }),
                ))
                .map_err(ctx("append record"))?;
            let key = harw_home::project_key(folder);
            harw_session_store::meta::set_project(
                &sessions,
                &id,
                Some(folder),
                Some(folder),
                Some(&key),
            )
            .map_err(ctx("tag session"))?;
            Ok(id)
        }
    }

    /// Alle Pfade unterhalb von `root`, sortiert; leer, wenn es ihn nicht gibt.
    pub(crate) fn tree(root: &Path) -> TestResult<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut open = vec![root.to_path_buf()];
        while let Some(directory) = open.pop() {
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(ctx("read directory")(error)),
            };
            for entry in entries {
                let path = entry.map_err(ctx("directory entry"))?.path();
                if path.is_dir() {
                    open.push(path.clone());
                }
                found.push(path);
            }
        }
        found.sort();
        Ok(found)
    }

    /// Der Verzeichnisname des Teils von `memory`; er darf in keinem Text stehen.
    pub(crate) fn part_name(memory: &LocalMemory) -> TestResult<String> {
        let part = memory.context().memory.part();
        Ok(part
            .ok_or(TestError::Missing("isolated part"))?
            .as_str()
            .to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::memory_fixture::{UIA, World, part_name, tree};
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_types::{IngressSurface, PermissionTier, PrincipalKind, SessionId, ThreadRef};
    use tempfile::TempDir;

    fn test_principal() -> Principal {
        Principal::trusted_ingress(
            PrincipalKind::Human,
            "test",
            IngressSurface::Tui,
            PermissionTier::Owner,
        )
    }

    /// Deterministischer, aber einlaufspezifischer Test-Mapper — spiegelt das
    /// Muster aus `harw-cli/src/gateway.rs` (`dream_thread_for_session`).
    fn test_thread_for_session(session_id: &SessionId) -> ThreadRef {
        ThreadRef::from_str(format!("runtime-entry-test:{}", session_id.as_str()))
    }

    #[test]
    fn test_runtime_spec_sets_entry_home_cwd_and_no_overrides() {
        let home = PathBuf::from("/does/not/need/to/exist/home");
        let cwd = PathBuf::from("/does/not/need/to/exist/cwd");
        let principal = test_principal();

        let spec = runtime_spec(EntryKind::LocalEcho, &home, &cwd, principal.clone());

        assert_eq!(spec.entry, EntryKind::LocalEcho);
        assert_eq!(spec.home, home);
        assert_eq!(spec.cwd, cwd);
        assert_eq!(spec.principal, principal);
        assert_eq!(spec.mode_override, None);
        assert_eq!(spec.active_agent, None);
        assert_eq!(spec.reasoning_effort, None);
        assert_eq!(spec.approval_override, None);
        assert_eq!(spec.model_override, None);
    }

    #[test]
    fn test_profile_sessions_root_creates_directory() -> TestResult {
        let home = TempDir::new().map_err(ctx("home tempdir"))?;

        let sessions_root = profile_sessions_root(home.path())
            .map_err(ctx("sessions root resolves and is created"))?;

        assert!(sessions_root.is_dir(), "{}", sessions_root.display());
        assert!(sessions_root.ends_with("sessions"));
        assert!(sessions_root.starts_with(home.path()));
        Ok(())
    }

    #[test]
    fn test_profile_sessions_root_honors_relative_store_dir() -> TestResult {
        let home = TempDir::new().map_err(ctx("home tempdir"))?;
        let profile = profile_dir(home.path(), &active_profile_name(home.path()))
            .map_err(ctx("profile dir"))?;
        std::fs::create_dir_all(&profile).map_err(ctx("create profile dir"))?;
        std::fs::write(
            profile.join("config.toml"),
            "[session]\nstore_dir = \"journal/custom\"\n",
        )
        .map_err(ctx("write profile config"))?;

        let sessions_root = profile_sessions_root(home.path())
            .map_err(ctx("sessions root resolves and is created"))?;

        assert_eq!(sessions_root, profile.join("journal").join("custom"));
        assert!(sessions_root.is_dir(), "{}", sessions_root.display());
        Ok(())
    }

    #[test]
    fn test_profile_sessions_root_honors_absolute_store_dir() -> TestResult {
        let home = TempDir::new().map_err(ctx("home tempdir"))?;
        let target = TempDir::new().map_err(ctx("target tempdir"))?;
        let absolute = target.path().join("abs-sessions");
        std::fs::write(
            home.path().join("config.toml"),
            format!("[session]\nstore_dir = '{}'\n", absolute.display()),
        )
        .map_err(ctx("write home config"))?;

        let sessions_root = profile_sessions_root(home.path())
            .map_err(ctx("sessions root resolves and is created"))?;

        assert_eq!(sessions_root, absolute);
        assert!(sessions_root.is_dir(), "{}", sessions_root.display());
        Ok(())
    }

    #[test]
    fn test_resolve_store_dir_empty_falls_back_to_sessions() {
        let profile = PathBuf::from("/does/not/exist/profile");

        assert_eq!(resolve_store_dir(&profile, "  "), profile.join("sessions"));
        assert_eq!(
            resolve_store_dir(&profile, "sessions"),
            profile.join("sessions")
        );
    }

    #[test]
    fn test_check_journal_format_accepts_only_jsonl() {
        assert!(check_journal_format("jsonl"));
        assert!(check_journal_format(" JSONL "));
        assert!(!check_journal_format("sqlite"));
        assert!(!check_journal_format(""));
    }

    #[test]
    fn test_build_assembly_local_echo_succeeds() -> TestResult {
        let home = TempDir::new().map_err(ctx("home tempdir"))?;
        let cwd = TempDir::new().map_err(ctx("cwd tempdir"))?;

        let spec = runtime_spec(
            EntryKind::LocalEcho,
            home.path(),
            cwd.path(),
            test_principal(),
        );
        let sessions_root = profile_sessions_root(home.path())
            .map_err(ctx("sessions root resolves and is created"))?;
        let state_store = transcript_state_store(&sessions_root, test_thread_for_session);
        let stores = RuntimeStores {
            state_store,
            job_store: None,
            approval_store: None,
        };

        let assembly = build_assembly(spec, ModelSource::Echo("x".to_owned()), stores, None);

        assert!(assembly.is_ok(), "{:?}", assembly.err());
        Ok(())
    }

    #[test]
    fn test_local_principal_cli_sets_human_operator_tier_and_kernel_uid() -> TestResult {
        let principal = local_principal(IngressSurface::Cli);

        assert_eq!(principal.kind(), PrincipalKind::Human);
        assert_eq!(principal.surface(), IngressSurface::Cli);
        assert_eq!(principal.tier(), PermissionTier::Operator);
        let id = principal.id();
        let raw_uid = id.strip_prefix("uid:").ok_or(TestError::Missing(
            "local_principal id must carry the kernel-witnessed uid under the 'uid:' prefix",
        ))?;
        assert!(
            raw_uid.parse::<u32>().is_ok(),
            "expected a numeric uid suffix, got '{id}'"
        );
        Ok(())
    }

    #[test]
    fn test_local_principal_tui_uses_the_same_uid_as_cli() {
        let cli = local_principal(IngressSurface::Cli);
        let tui = local_principal(IngressSurface::Tui);

        assert_eq!(cli.id(), tui.id());
        assert_eq!(tui.surface(), IngressSurface::Tui);
        assert_eq!(tui.tier(), PermissionTier::Operator);
    }

    #[test]
    fn test_configured_secret_resolver_without_sealed_provider_returns_none() -> TestResult {
        let config = ResolvedConfig::default();
        let home = TempDir::new().map_err(ctx("home tempdir"))?;

        let resolver = configured_secret_resolver(home.path(), &config)
            .map_err(ctx("no sealed provider must not require a KEK"))?;

        assert!(resolver.is_none());
        Ok(())
    }

    /// F-046-Regression: ein *anderer*, von diesem Lauf nicht als
    /// `default_provider` gewählter Provider mit `secrets:`-Referenz darf
    /// kein KEK verlangen — sonst würde ein unbenutzter, versiegelter
    /// Provider jeden lokalen Einstieg blockieren.
    #[test]
    fn test_configured_secret_resolver_ignores_an_unused_sealed_provider_without_a_kek()
    -> TestResult {
        let mut config = ResolvedConfig::default();
        config.providers.insert(
            "sealed".to_owned(),
            toml::from_str::<harw_config::ProviderToml>(
                "name = \"sealed\"\napi = \"openai-compatible\"\nbase_url = \"https://example.test\"\nauth = \"secrets:provider-token\"\n",
            )
            .map_err(ctx("valid test provider"))?,
        );
        config.providers.insert(
            "plain".to_owned(),
            toml::from_str::<harw_config::ProviderToml>(
                "name = \"plain\"\napi = \"openai-compatible\"\nbase_url = \"https://example.test\"\nauth = \"env:PLAIN_TOKEN\"\n",
            )
            .map_err(ctx("valid test provider"))?,
        );
        config.harness.default_provider = Some("plain".to_owned());
        let home = TempDir::new().map_err(ctx("home tempdir"))?;

        let resolver = configured_secret_resolver(home.path(), &config)
            .map_err(ctx("an unused sealed provider must not require a KEK"))?;

        assert!(resolver.is_none());
        Ok(())
    }

    #[test]
    fn test_doctor_assembly_succeeds_with_empty_home() -> TestResult {
        let home = TempDir::new().map_err(ctx("home tempdir"))?;
        let cwd = TempDir::new().map_err(ctx("cwd tempdir"))?;

        let assembly = doctor_assembly(home.path(), cwd.path())
            .map_err(ctx("doctor assembly must build against an empty temp home"))?;

        let snapshot = assembly.rights_snapshot();
        assert_eq!(snapshot.entry, EntryKind::Doctor);
        assert_eq!(snapshot.principal.surface(), IngressSurface::Cli);
        assert_eq!(snapshot.principal.tier(), PermissionTier::Operator);
        Ok(())
    }

    fn refused(result: Result<(), String>) -> TestResult<String> {
        result.err().ok_or(TestError::Missing("refusal"))
    }

    /// Dieselbe Regel wie die Montage: nur eine UIA an einer Nutzeroberfläche
    /// hat eine eigene Identität, und es zählt die ID ihrer Definition.
    #[test]
    fn memory_principal_follows_the_root_selection() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("shop")?;
        let spec = |entry| {
            let principal = local_principal(IngressSurface::Tui);
            runtime_spec(entry, &world.home, &folder, principal)
        };
        let (config, agents, _trust) =
            harw_runtime::load_config_with_agents(&spec(EntryKind::Tui)).map_err(ctx("config"))?;
        let of = |spec: &RuntimeSpec| {
            memory_principal(spec, &config, &agents, "default")
                .map_err(TestError::Unexpected)?
                .ok_or(TestError::Missing("known UIA"))
        };
        let profile = UiaPrincipal::profile_root("default").map_err(ctx("profile root"))?;
        let ir = agents
            .agent_irs
            .get(UIA)
            .ok_or(TestError::Missing("UIA IR"))?;
        let uia = UiaPrincipal::local_definition("default", ir.id.to_string())
            .map_err(ctx("local definition"))?;

        assert_eq!(of(&spec(EntryKind::Tui))?, uia);
        assert_eq!(of(&spec(EntryKind::OneShot))?, uia);
        for entry in [EntryKind::Analyze, EntryKind::Web, EntryKind::GatewayDream] {
            assert_eq!(of(&spec(entry))?, profile);
        }

        let mut with_agent = spec(EntryKind::Tui);
        with_agent.active_agent = Some("planner".to_owned());
        assert_eq!(of(&with_agent)?, profile);

        // Die eingebettete UIA gewinnt über die konfigurierte.
        let builtin = harw_registry_defaults::embedded_agents::builtin_agent_definitions(
            &std::collections::HashMap::new(),
        )
        .map_err(ctx("builtin roles"))?;
        let mut other = config.clone();
        other.harness.active_uia_definition = Some("explorer".to_owned());
        let explorer = builtin
            .get("explorer")
            .ok_or(TestError::Missing("explorer"))?;
        assert_eq!(
            memory_principal(&spec(EntryKind::Tui), &other, &agents, "default")
                .map_err(TestError::Unexpected)?,
            Some(
                UiaPrincipal::local_definition("default", explorer.id().to_string())
                    .map_err(ctx("builtin definition"))?
            )
        );
        let artifact = harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
            id: ir.id.to_string(),
            name: "memory-uia".to_owned(),
            ir: serde_json::to_value(ir).map_err(ctx("serialize IR"))?,
            files: Vec::new(),
            children: Vec::new(),
        })
        .build()
        .map_err(ctx("bundle"))?;
        let bundle =
            harw_agent_artifact::Bundle::from_artifact(&artifact).map_err(ctx("read bundle"))?;
        let mut embedded = spec(EntryKind::Tui);
        embedded.embedded = Some(Arc::new(
            EmbeddedAgent::from_bundle(bundle, &artifact).map_err(ctx("embedded agent"))?,
        ));
        assert_eq!(
            memory_principal(&embedded, &other, &agents, "default")
                .map_err(TestError::Unexpected)?,
            Some(uia)
        );
        Ok(())
    }

    /// Eine unbekannte UIA meldet beim gewöhnlichen Projekt die Montage; ein
    /// isoliertes wird abgelehnt, bevor ein Teil unter falscher Identität
    /// entsteht.
    #[test]
    fn an_unknown_uia_is_refused_only_in_an_isolated_project() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        let sessions = world.sessions()?;
        let start = |folder: &Path, write: bool| -> TestResult<Result<LocalMemory, String>> {
            let principal = local_principal(IngressSurface::Tui);
            let spec = runtime_spec(EntryKind::Tui, &world.home, folder, principal);
            let (mut config, agents, _trust) =
                harw_runtime::load_config_with_agents(&spec).map_err(ctx("config"))?;
            config.harness.active_uia_definition = Some("no-such-uia".to_owned());
            Ok(if write {
                LocalMemory::open(&spec, &config, &agents, &sessions)
            } else {
                LocalMemory::resolve(&spec, &config, &agents, &sessions)
            })
        };
        let before = tree(&world.profile_dir())?;
        for write in [false, true] {
            let memory = start(&shop, write)?.map_err(TestError::Unexpected)?;
            assert!(!memory.is_isolated());
            memory.check_session(None).map_err(TestError::Unexpected)?;
            assert_eq!(
                refused(start(&garden, write)?.map(|_| ()))?,
                "UIA 'no-such-uia' did not resolve"
            );
        }
        assert_eq!(tree(&world.profile_dir())?, before);
        Ok(())
    }

    #[test]
    fn check_session_names_the_right_folder_and_never_the_part() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        let own = world.session(&garden, "garden-1")?;
        let ordinary = world.session(&shop, "shop-1")?;
        let inside = world.memory(&garden)?;
        let outside = world.memory(&shop)?;
        assert!(inside.is_isolated() && !outside.is_isolated());
        assert!(
            outside
                .session_part()
                .map_err(TestError::Unexpected)?
                .is_none()
        );

        for (memory, session) in [(&inside, &own), (&outside, &ordinary)] {
            memory
                .check_session(Some(session))
                .map_err(TestError::Unexpected)?;
            memory.check_session(None).map_err(TestError::Unexpected)?;
        }
        let part = part_name(&inside)?;
        for (memory, session) in [(&inside, &ordinary), (&outside, &own)] {
            let error = refused(memory.check_session(Some(session)))?;
            assert!(error.contains(&garden.display().to_string()), "{error}");
            assert!(!error.contains(&part), "{error}");
        }
        Ok(())
    }

    #[test]
    fn check_session_refuses_a_project_that_was_isolated_after_the_start() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("garden")?;
        // Nur aufgelöst, nicht registriert: danach lässt sich der Ordner noch
        // isolieren.
        let principal = local_principal(IngressSurface::Tui);
        let spec = runtime_spec(EntryKind::Tui, &world.home, &folder, principal);
        let (config, agents, _trust) =
            harw_runtime::load_config_with_agents(&spec).map_err(ctx("config"))?;
        let memory = LocalMemory::resolve(&spec, &config, &agents, &world.sessions()?)
            .map_err(TestError::Unexpected)?;
        assert!(!harw_home::project_registry_path(&world.home).exists());
        assert!(tree(&folder)?.is_empty(), "resolve writes nothing");

        world.isolated("garden")?;
        assert_eq!(refused(memory.check_session(None))?, MEMORY_CHANGED);
        Ok(())
    }

    #[test]
    fn refuse_isolated_lets_ordinary_and_unmarked_folders_pass() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        let refuse = |folder: &Path| refuse_isolated(&world.home, folder, "harw test");
        assert_eq!(refuse(&shop), Ok(()));
        let error = refused(refuse(&garden))?;
        assert!(error.starts_with("harw test ist"), "{error}");

        // Mit beschädigter Registry arbeitet nur ein Ordner ohne Kennzeichen.
        world.damage_registry()?;
        assert_eq!(refuse(&shop), Ok(()));
        let error = refused(refuse(&garden))?;
        assert!(error.contains(&garden.display().to_string()), "{error}");
        Ok(())
    }
}

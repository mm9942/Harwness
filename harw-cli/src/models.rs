//! `harw models` — konfigurierte Provider/Modelle anzeigen, Modell-Discovery
//! gegen ihre `/models`-Endpunkte fahren und die internen Modellstellen
//! (Addendum C: Session-Titel, Kontext-Verdichtung, Speicher-Konsolidierung,
//! Traumreflexion, Explorer, Recherche) einzeln konfigurieren.
//!
//! # Verantwortung
//! Dieses Modul führt die Unterbefehle von [`crate::cli::ModelsAction`] aus.
//! Es liest die aufgelöste Konfiguration über `harw_home::config_layers` +
//! `harw_config::discover_config` (wie `harw doctor`/`crate::settings`) und
//! schreibt ausschließlich in die globale Ebene des aktiven Profils
//! (`~/.harw/profiles/<p>/config.toml`, `~/.harw/profiles/<p>/models/*.toml`).
//! Für `[internal_models]` fehlt `harw_config::ConfigWriter` ein
//! `remove_value`; diese Fälle (`internal reset`, `internal main`,
//! `internal openrouter-defaults`) editieren das Dokument direkt über
//! `toml_edit` und schreiben es mit einem lokal nachgebauten atomaren
//! Schreibpfad (siehe `write_atomic` unten) — analog zu
//! `crate::settings`/`crate::onboarding`, die denselben Pfad aus
//! Modul-Trennungsgründen jeweils lokal nachbauen, statt private Helfer
//! eines Schwestermoduls zu importieren.
//!
//! # Modelle ändern
//! Entfernen (`harw model remove`) und Scan laufen über
//! [`harw_ops::model_admin`]: erst planen, dann genau diesen Plan einmal
//! anwenden ([`run_change`]). Dort liegen die Regeln, was benutzt wird und
//! bleiben muss; dieses Modul löscht und schreibt dafür selbst keine
//! Modelldateien. `harw model default` setzt Anbieter und Modell zusammen
//! unter der Dateisperre der `config.toml`.
//!
//! # Modell-Discovery
//! [`crate::models::run_scan`] fragt `harw_provider_http::discovery::list_models`
//! je konfiguriertem Provider ab; der API-Schlüssel kommt aus
//! `harw_provider_http::discovery::resolve_provider_api_key`. Der Scan erhält
//! dieselbe Home- und sealed-secret-Auflösung wie die Runtime. Das Ergebnis
//! wird nie geloggt. Die ungefilterte Antwort geht an die Modellverwaltung;
//! `--free-only` filtert die Anzeige und begrenzt nur, was neu aufgenommen
//! wird.
//!
//! # Concurrency
//! Zustandslos; `harw models scan` baut für die Dauer des Befehls eine
//! Single-Thread-`tokio`-Laufzeit (wie `crate::connect`/`crate::auth`).

use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::fmt;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use toml_edit::value;

use harw_config::{ConfigWriter, ModelRef};
// Zeitpunkt-Typ der Lebenszyklus-API (re-exportiert vom Modellkatalog, damit
// `harw-cli` keine eigene `time`-Abhängigkeit braucht).
use harw_model_catalog::lifecycle::OffsetDateTime as Timestamp;
use harw_model_catalog::lifecycle::{
    ExplicitSelection, bundled_lifecycles, deprecation_warning, lifecycle_vendor, lookup,
};
use harw_operations::{OpContext, OpError, OpOutput, ServiceMap};
use harw_ops::model_admin::{
    self, Blocked, ChangePlan, ModelChange, OwnValues, ScanCoverage, SharedModelTestBackend,
    SharedModelUseSource,
};
use harw_provider_http::discovery::{self, DiscoveredModel};
use harw_types::{IngressSurface, SessionId, TurnId};

use crate::cli::{
    GlobalArgs, ImageModelAction, InternalAction, ModelsAction, OnOff, RoleModelAction,
};
use crate::output::{OutputFormat, Printer};

// Vorläufig hier statt in `lib.rs` deklariert.
#[path = "model_use_source.rs"]
pub(crate) mod model_use_source;

#[path = "model_admin_cmd.rs"]
mod model_admin_cmd;

/// Monotoner Zähler für kollisionsfreie Temp-Dateinamen innerhalb dieses
/// Prozesses (Uniqueness kommt letztlich von `create_new`).
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Alle Fehler, die `harw models` auslösen kann.
///
/// Handgeschrieben nach Projektkonvention (kein `anyhow`/`thiserror`):
/// `Display` ist die einzige menschenlesbare Quelle, `Debug` delegiert an
/// `Display`, `std::error::Error::source` verlinkt die gewrappte Ursache.
pub enum ModelsError {
    /// Root-Space-Auflösung schlug fehl.
    Home(harw_home::HomeError),
    /// Laden oder Validieren einer Config-Datei schlug fehl.
    Config(harw_config::ConfigError),
    /// Ein Dateisystemzugriff schlug fehl; `path` benennt das Ziel.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Eine TOML-Datei ist kein gültiges bzw. serialisierbares Dokument.
    Toml {
        path: PathBuf,
        reason: String,
    },
    /// Der angegebene Provider existiert nicht in der aufgelösten Konfiguration.
    ProviderNotFound {
        name: String,
    },
    /// Ein unbekannter Stellen-Schlüssel wurde an `harw models internal` übergeben.
    UnknownPoint {
        point: String,
        valid: String,
    },
    /// Der versiegelte Secret-Store konnte für eine Modellabfrage nicht geöffnet werden.
    SecretStore {
        reason: String,
    },
    InvalidModelTarget {
        target: String,
    },
    ModelNotLive {
        provider: String,
        model: String,
    },
    ProviderDisabled {
        provider: String,
    },
    /// Eine Modell-ID ohne Anbieter passt zu mehreren Anbietern.
    AmbiguousModel {
        id: String,
        pairs: Vec<String>,
    },
    /// Kein aktivierter Anbieter kennt die Modell-ID.
    UnknownModel {
        id: String,
    },
    ProfileOperation {
        reason: String,
    },
}

impl fmt::Display for ModelsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Home(source) => write!(f, "{source}"),
            Self::Config(source) => write!(f, "{source}"),
            Self::Io { path, source } => {
                write!(
                    f,
                    "dateizugriff auf {} fehlgeschlagen: {source}",
                    path.display()
                )
            }
            Self::Toml { path, reason } => {
                write!(f, "toml-dokument {} ist ungültig: {reason}", path.display())
            }
            Self::ProviderNotFound { name } => {
                write!(f, "Provider {name:?} ist nicht konfiguriert")
            }
            Self::UnknownPoint { point, valid } => write!(
                f,
                "unbekannte interne Modellstelle {point:?}; gültige Schlüssel: {valid}"
            ),
            Self::SecretStore { reason } => {
                write!(
                    f,
                    "Secret-Store für Modellabfrage nicht verfügbar: {reason}"
                )
            }
            Self::InvalidModelTarget { target } => {
                write!(f, "Modellziel muss `provider/modell` sein: {target:?}")
            }
            Self::ModelNotLive { provider, model } => write!(
                f,
                "Modell {provider}/{model} ist nicht live entdeckt; zuerst `harw models scan {provider}` ausführen"
            ),
            Self::ProviderDisabled { provider } => {
                write!(f, "Provider {provider:?} ist deaktiviert")
            }
            Self::AmbiguousModel { id, pairs } => write!(
                f,
                "Modell {id:?} ist nicht eindeutig; bitte eines davon angeben: {}",
                pairs.join(", ")
            ),
            Self::UnknownModel { id } => write!(
                f,
                "Modell {id:?} ist bei keinem aktivierten Provider bekannt; zuerst `harw model scan` ausführen"
            ),
            Self::ProfileOperation { reason } => f.write_str(reason),
        }
    }
}

impl fmt::Debug for ModelsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl StdError for ModelsError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Home(source) => Some(source),
            Self::Config(source) => Some(source),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<harw_home::HomeError> for ModelsError {
    fn from(source: harw_home::HomeError) -> Self {
        Self::Home(source)
    }
}

impl From<harw_config::ConfigError> for ModelsError {
    fn from(source: harw_config::ConfigError) -> Self {
        Self::Config(source)
    }
}

/// Führt die alte Modellverwaltung und die profilgebundene /models-Fläche aus.
///
/// # Errors
/// Home, Config, Modellvalidierung, Persistenz oder Ausgabe ist fehlgeschlagen.
pub fn run(global: &GlobalArgs, action: Option<ModelsAction>) -> Result<(), String> {
    let action = match action {
        Some(ModelsAction::Roles { action }) => return run_role_model(global, action),
        Some(ModelsAction::Image { action }) => return run_image_model(global, action),
        Some(ModelsAction::Catalog { refresh }) => {
            return crate::lifecycle::catalog(global.home.clone(), refresh);
        }
        Some(ModelsAction::Admin(action)) => return model_admin_cmd::run(global, action),
        None => return run_list_view(global, None, false),
        Some(ModelsAction::List { provider, all }) => {
            return run_list_view(global, provider.as_deref(), all);
        }
        Some(ModelsAction::Add {
            target: Some(target),
            name,
            context,
        }) => {
            let target = parse_target(&target).map_err(|error| error.to_string())?;
            let values = OwnValues {
                name,
                context_window: context,
                ..OwnValues::default()
            };
            let options = ChangeOptions {
                output: global.output(),
                ..ChangeOptions::default()
            };
            return model_admin_cmd::add(&cli_context(global)?, target, values, options);
        }
        Some(ModelsAction::Remove {
            target,
            yes,
            dry_run,
        }) => {
            let target = parse_target(&target).map_err(|error| error.to_string())?;
            let options = ChangeOptions {
                yes,
                dry_run,
                output: global.output(),
            };
            return remove_model(&cli_context(global)?, &target, options, &mut ask_terminal);
        }
        legacy => legacy,
    };
    let home = crate::home::resolve_home(global.home.clone())?;
    crate::home::ensure_home(&home).map_err(|error| error.to_string())?;
    execute(&home, action).map_err(|error| error.to_string())
}

/// Kontext der Modellverwaltung für einen Befehl aus dem Terminal.
fn cli_context(global: &GlobalArgs) -> Result<OpContext, String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    crate::home::ensure_home(&home)?;
    admin_context(&home, &current_dir()?)
}

fn run_list_view(global: &GlobalArgs, provider: Option<&str>, all: bool) -> Result<(), String> {
    model_admin_cmd::list(&cli_context(global)?, provider, all, global.output())
}

fn model_token(value: String) -> Result<String, String> {
    if value.is_empty()
        || value.len() > 512
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(
            "Modell-, Rollen- und Effort-Werte müssen einzelne gültige Argumente sein.".into(),
        );
    }
    Ok(value)
}

fn run_role_model(global: &GlobalArgs, action: Option<RoleModelAction>) -> Result<(), String> {
    let (args, writes) = match action.unwrap_or(RoleModelAction::Show) {
        RoleModelAction::Show => (vec!["profile".into()], false),
        RoleModelAction::Set {
            role,
            target,
            effort,
        } => {
            let mut args = vec!["set".into(), model_token(role)?, model_token(target)?];
            if let Some(effort) = effort {
                args.push(model_token(effort)?);
            }
            (args, true)
        }
        RoleModelAction::Reset { role } => (vec!["reset".into(), model_token(role)?], true),
    };
    run_profile_model_operation(global, args, writes)
}

fn run_image_model(global: &GlobalArgs, action: Option<ImageModelAction>) -> Result<(), String> {
    let (args, writes) = match action.unwrap_or(ImageModelAction::Show) {
        ImageModelAction::Show => (vec!["image".into(), "show".into()], false),
        // The explicit Set grammar cannot accidentally turn a model named
        // "show" or "reset" into a different operation.
        ImageModelAction::Set { target } => (
            vec![
                "set".into(),
                "image-understanding".into(),
                model_token(target)?,
            ],
            true,
        ),
        ImageModelAction::Reset => (vec!["image".into(), "reset".into()], true),
    };
    run_profile_model_operation(global, args, writes)
}

fn run_profile_model_operation(
    global: &GlobalArgs,
    args: Vec<String>,
    writes: bool,
) -> Result<(), String> {
    let cwd = crate::jobs_cmd::working_dir(global)?;
    let output = crate::op_bridge::run_operation(
        crate::op_bridge::OpTarget {
            home: global.home.clone(),
            cwd: &cwd,
        },
        "/models",
        args,
    )?;
    // A TUI can continue with a live-only change; an isolated CLI command
    // must not signal success to scripts unless persistence was confirmed.
    if writes
        && output
            .data
            .as_ref()
            .and_then(|data| data.get("persisted"))
            .and_then(serde_json::Value::as_bool)
            != Some(true)
    {
        let note = output
            .data
            .as_ref()
            .and_then(|data| data.get("note"))
            .and_then(serde_json::Value::as_str);
        return Err(note
            .unwrap_or("Modellwahl konnte nicht als gespeichert bestätigt werden.")
            .to_owned());
    }
    crate::output::Printer::new(global.output()).op_output(&output)
}

/// Testbarer Kern von [`run`]: nimmt einen bereits aufgelösten Root-Space.
fn execute(home: &Path, action: Option<ModelsAction>) -> Result<(), ModelsError> {
    match action {
        None | Some(ModelsAction::List { .. }) => run_list(home),
        Some(ModelsAction::Scan {
            provider,
            add,
            free_only,
            prune,
        }) => run_scan(home, provider, add, free_only, prune),
        Some(ModelsAction::Add {
            target: Some(target),
            ..
        }) => add_model(home, &target),
        Some(ModelsAction::Add { target: None, .. }) => run_model_picker(home),
        Some(ModelsAction::Remove { target, .. }) => run_remove(home, &target),
        Some(ModelsAction::Internal { action }) => run_internal(home, action),
        Some(ModelsAction::Default { id }) => {
            let target = set_default_model(home, &id)?;
            println!(
                "Standardmodell auf \"{}/{}\" gesetzt.",
                target.provider, target.id
            );
            Ok(())
        }
        // The local command bridge requires the original profile/cwd/output
        // context; never stand it up through the legacy discovery path.
        Some(ModelsAction::Roles { .. } | ModelsAction::Image { .. } | ModelsAction::Admin(_)) => {
            Err(ModelsError::ProfileOperation {
                reason: "Profil-Modellwahl muss über die lokale Befehlsbrücke laufen.".into(),
            })
        }
        // [`run`] fängt den Katalog vorher ab; dieser Zweig hält nur das
        // `match` vollständig.
        Some(ModelsAction::Catalog { refresh }) => {
            crate::lifecycle::catalog(Some(home.to_path_buf()), refresh).map_err(|reason| {
                ModelsError::Io {
                    path: home.join("cache"),
                    source: std::io::Error::other(reason),
                }
            })
        }
    }
}

// ---------------------------------------------------------------------
// Pfadauflösung / Config laden
// ---------------------------------------------------------------------

/// Lädt die aufgelöste Konfiguration und das aktive Profil-Verzeichnis.
pub(crate) fn load_config_and_profile(
    home: &Path,
) -> Result<(harw_config::ResolvedConfig, PathBuf), ModelsError> {
    let layers = harw_home::config_layers(home)?;
    let config = harw_config::discover_config(&layers)?;
    let profile_name = harw_home::active_profile_name(home);
    let profile = harw_home::profile_dir(home, &profile_name)?;
    Ok((config, profile))
}

/// `~/.harw/profiles/<aktives Profil>/config.toml` (globale Ebene).
fn global_config_path(home: &Path) -> Result<PathBuf, ModelsError> {
    let profile_name = harw_home::active_profile_name(home);
    let profile = harw_home::profile_dir(home, &profile_name)?;
    Ok(profile.join("config.toml"))
}

// ---------------------------------------------------------------------
// Modellverwaltung (`harw_ops::model_admin`): Kontext, Plan und Anwenden.
// ---------------------------------------------------------------------

/// Dienste und Sandbox für [`harw_ops::model_admin`] im Verzeichnis `cwd`.
///
/// # Errors
/// Das Projekt oder das Profil ist nicht benutzbar.
pub(crate) fn admin_context(home: &Path, cwd: &Path) -> Result<OpContext, String> {
    let context = crate::runtime_entry::profile_memory_context(home, cwd)?;
    let uses = personal_uses(&context);
    admin_context_with(context, uses, None)
}

/// Wie [`admin_context`], mit vorgegebenen Diensten.
///
/// # Errors
/// Die Sandbox lässt sich nicht an das Projekt binden.
pub(crate) fn admin_context_with(
    context: harw_home::ResolvedHomeContext,
    uses: Option<SharedModelUseSource>,
    test: Option<SharedModelTestBackend>,
) -> Result<OpContext, String> {
    let sandbox =
        harw_runtime::root_sandbox(harw_runtime::EntryKind::Analyze, &context.project.root)
            .map_err(|error| error.to_string())?;
    let mut services = ServiceMap::new();
    services.insert(crate::runtime_entry::local_principal(IngressSurface::Cli));
    services.insert(Arc::new(context));
    if let Some(uses) = uses {
        services.insert::<SharedModelUseSource>(uses);
    }
    if let Some(test) = test {
        services.insert::<SharedModelTestBackend>(test);
    }
    Ok(OpContext::new(
        SessionId::new(),
        TurnId::new(),
        sandbox,
        services,
    ))
}

/// Die Quelle der persönlichen UIAs. Ist ihr Speicher nicht lesbar, lehnt die
/// Modellverwaltung jedes Entfernen und jedes `--prune` ab.
pub(crate) fn personal_uses(
    context: &harw_home::ResolvedHomeContext,
) -> Option<SharedModelUseSource> {
    Some(model_use_source::shared(context))
}

/// Der Text eines Fehlers der Modellverwaltung ohne den Vorsatz seiner Art.
pub(crate) fn admin_message(error: OpError) -> String {
    match error {
        OpError::InvalidArguments(text)
        | OpError::Execution(text)
        | OpError::NotAvailable(text) => text,
    }
}

/// Liest `provider/modell`; nur der erste `/` trennt.
pub(crate) fn parse_target(target: &str) -> Result<ModelRef, ModelsError> {
    let (provider, model) = parse_model_target(target)?;
    Ok(ModelRef::new(provider, model))
}

/// Arbeitsverzeichnis des Prozesses; `-C` ist schon angewendet.
pub(crate) fn current_dir() -> Result<PathBuf, String> {
    std::env::current_dir().map_err(|error| format!("Arbeitsverzeichnis ist nicht lesbar: {error}"))
}

/// Wie eine Änderung ausgeführt und ausgegeben wird.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChangeOptions {
    /// Nicht nachfragen. Ein Hindernis übergeht das nie.
    pub(crate) yes: bool,
    /// Nur die Vorschau zeigen.
    pub(crate) dry_run: bool,
    pub(crate) output: OutputFormat,
}

/// Rückfrage an die Nutzerin; `Ok(true)` heißt ja.
pub(crate) type Ask<'a> = &'a mut dyn FnMut(&str) -> Result<bool, String>;

/// Plant `change` und wendet genau diesen Plan höchstens einmal an.
///
/// Mit `question` wird vor einer wirksamen Änderung die Vorschau gezeigt und
/// gefragt. Im JSON-Format steht auf der Standardausgabe genau ein Dokument.
///
/// # Errors
/// Hindernis, Ablehnung, fehlendes Terminal oder ein Fehler der
/// Modellverwaltung; nur im letzten Fall kann schon etwas gespeichert sein, und
/// der Text nennt es dann.
pub(crate) fn run_change(
    ctx: &OpContext,
    action: &str,
    change: &ModelChange,
    question: Option<&str>,
    options: ChangeOptions,
    ask: Ask<'_>,
) -> Result<(), String> {
    let plan = model_admin::plan(ctx, change).map_err(admin_message)?;
    let printer = Printer::new(options.output);
    if !plan.blocked_by.is_empty() {
        if options.output == OutputFormat::Json {
            printer.value("", change_json(&plan, action, false))?;
        }
        return Err(blocked_message(&plan));
    }
    if options.dry_run {
        return printer.value(&plan.to_text(), change_json(&plan, action, false));
    }
    let mut shown = false;
    if let Some(question) = question
        && !plan.is_unchanged()
        && !options.yes
    {
        match options.output {
            OutputFormat::Text => println!("{}", plan.to_text()),
            OutputFormat::Json => eprintln!("{}", plan.to_text()),
        }
        if !ask(question)? {
            return Err("Abgebrochen; nichts geändert.".to_owned());
        }
        shown = true;
    }
    let output = model_admin::apply(ctx, &plan).map_err(admin_message)?;
    let data = output.data.clone().unwrap_or_default();
    let applied = data["status"].as_str() == Some("applied");
    let mut document = change_json(&plan, action, applied);
    document["saved"] = data["saved"].clone();
    document["save_warnings"] = data["save_warnings"].clone();
    let text = if shown {
        // Die Vorschau steht schon da: nur das Ergebnis und neue Hinweise.
        let mut lines = vec![output.text.lines().next().unwrap_or_default().to_owned()];
        lines.extend(
            save_warnings(&output)
                .into_iter()
                .map(|warning| format!("Hinweis: {warning}")),
        );
        lines.join("\n")
    } else {
        output.text.clone()
    };
    printer.value(&text, document)
}

/// Die JSON-Fassung eines Plans samt Ergebnis.
fn change_json(plan: &ChangePlan, action: &str, applied: bool) -> serde_json::Value {
    let mut document = plan.to_json();
    document["ok"] = serde_json::Value::from(plan.blocked_by.is_empty());
    document["action"] = serde_json::Value::from(action);
    document["applied"] = serde_json::Value::from(applied);
    document
}

/// Alle Hindernisse eines Plans als Fehlertext.
pub(crate) fn blocked_message(plan: &ChangePlan) -> String {
    let mut lines = vec!["Nicht geändert:".to_owned()];
    lines.extend(plan.blocked_by.iter().map(Blocked::text));
    if plan
        .blocked_by
        .iter()
        .any(|blocked| matches!(blocked, Blocked::Used(_)))
    {
        lines.push("Zuerst dort ein anderes Modell wählen oder das Modell nur ausblenden.".into());
    }
    lines.join("\n")
}

/// Hinweise, die erst beim Speichern entstanden sind.
fn save_warnings(output: &OpOutput) -> Vec<String> {
    output
        .data
        .as_ref()
        .and_then(|data| data.get("save_warnings"))
        .and_then(serde_json::Value::as_array)
        .map(|warnings| {
            warnings
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Rückfrage im Terminal; ohne Terminal wird nie zugestimmt.
pub(crate) fn ask_terminal(question: &str) -> Result<bool, String> {
    if !std::io::stdin().is_terminal() {
        return Err(
            "Ohne Terminal wird nichts entfernt; bitte in einem Terminal ausführen und dort \
             bestätigen."
                .to_owned(),
        );
    }
    eprint!("{question} [j/N] ");
    std::io::stderr()
        .flush()
        .map_err(|error| error.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "j" | "ja" | "y" | "yes"
    ))
}

fn operation_error(reason: String) -> ModelsError {
    ModelsError::ProfileOperation { reason }
}

// ---------------------------------------------------------------------
// `harw models remove`
// ---------------------------------------------------------------------

fn run_remove(home: &Path, target: &str) -> Result<(), ModelsError> {
    let target = parse_target(target)?;
    let context = current_dir()
        .and_then(|cwd| admin_context(home, &cwd))
        .map_err(operation_error)?;
    remove_model(
        &context,
        &target,
        ChangeOptions::default(),
        &mut ask_terminal,
    )
    .map_err(operation_error)
}

/// Entfernt ein Modell nach Vorschau und Rückfrage.
///
/// # Errors
/// Wie [`run_change`].
pub(crate) fn remove_model(
    ctx: &OpContext,
    target: &ModelRef,
    options: ChangeOptions,
    ask: Ask<'_>,
) -> Result<(), String> {
    let change = ModelChange::Remove {
        target: target.clone(),
        replacement: None,
    };
    run_change(ctx, "remove", &change, Some("Entfernen?"), options, ask)
}

// ---------------------------------------------------------------------
// `harw models list` (und Vorgabe ohne Unterbefehl)
// ---------------------------------------------------------------------

fn run_list(home: &Path) -> Result<(), ModelsError> {
    let (config, _profile) = load_config_and_profile(home)?;
    let resolver = crate::secret_store::open_configured_secret_resolver(home, &config)
        .map_err(|reason| ModelsError::SecretStore { reason })?;
    let resolver = resolver
        .as_ref()
        .map(|resolver| resolver as &dyn harw_provider_http::SecretResolver);

    println!("== Provider ==");
    let mut provider_names: Vec<&String> = config.providers.keys().collect();
    provider_names.sort();
    if provider_names.is_empty() {
        println!("(keine Provider konfiguriert)");
    }
    for name in provider_names {
        let provider = &config.providers[name];
        let auth_ok = discovery::resolve_provider_api_key(name, provider, &config, Some(home), resolver)
                .is_some()
                || provider.auth_header.as_deref() == Some("none")
                // Runde 7, Teil L1: lokale Provider ohne `auth` brauchen keinen Schlüssel.
                || (provider.auth.is_none() && provider.is_local());
        println!(
            "{name}\tapi={}\thost={}\tauth={}\tenabled={}",
            provider.api,
            host_only(&provider.base_url),
            if auth_ok { "ok" } else { "fehlt" },
            provider.enabled
        );
    }

    println!("== Modelle ==");
    if config.models.is_empty() {
        println!("(keine Modelle konfiguriert)");
    }
    let mut by_provider: std::collections::BTreeMap<&str, Vec<&harw_config::ModelToml>> =
        std::collections::BTreeMap::new();
    for model in config.models.values() {
        by_provider
            .entry(model.provider.as_str())
            .or_default()
            .push(model);
    }
    for (provider_name, mut models) in by_provider {
        models.sort_by(|left, right| left.id.cmp(&right.id));
        println!("[{provider_name}]");
        for model in models {
            let is_default = config.harness.default_model.as_deref() == Some(model.id.as_str());
            println!(
                "  {}{}",
                model.id,
                if is_default { " [Standard]" } else { "" }
            );
        }
    }

    println!();
    print_internal_points(&config);
    Ok(())
}

/// Reduziert eine Basis-URL auf ihren Host-Anteil für die Übersichtsausgabe
/// (kein Pfad, keine Zugangsdaten).
fn host_only(base_url: &str) -> &str {
    let without_scheme = base_url.split("://").nth(1).unwrap_or(base_url);
    without_scheme.split('/').next().unwrap_or(without_scheme)
}

// ---------------------------------------------------------------------
// `harw models scan`
// ---------------------------------------------------------------------

fn run_scan(
    home: &Path,
    provider_filter: Option<String>,
    add: bool,
    free_only: bool,
    prune: bool,
) -> Result<(), ModelsError> {
    let (config, _profile) = load_config_and_profile(home)?;
    let resolver = crate::secret_store::open_configured_secret_resolver(home, &config)
        .map_err(|reason| ModelsError::SecretStore { reason })?;
    let resolver = resolver
        .as_ref()
        .map(|resolver| resolver as &dyn harw_provider_http::SecretResolver);

    let mut targets: Vec<(&String, &harw_config::ProviderToml)> = match &provider_filter {
        Some(name) => {
            let provider = config
                .providers
                .get(name)
                .ok_or_else(|| ModelsError::ProviderNotFound { name: name.clone() })?;
            vec![(name, provider)]
        }
        None => config
            .providers
            .iter()
            .filter(|(_, provider)| provider.enabled)
            .collect(),
    };
    targets.sort_by(|left, right| left.0.cmp(right.0));

    if targets.is_empty() {
        println!("Keine aktivierten Provider konfiguriert.");
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| ModelsError::Io {
            path: PathBuf::from("<tokio-runtime>"),
            source,
        })?;

    // Vor der ersten Netzabfrage: ohne benutzbares Projekt wird nicht gefragt.
    let context = current_dir()
        .and_then(|cwd| admin_context(home, &cwd))
        .map_err(operation_error)?;
    if add {
        println!("--add ist nicht mehr nötig: erfolgreiche Scans synchronisieren Modell-Dateien.");
    }
    let mut failed: Vec<String> = Vec::new();
    for (name, provider) in targets {
        let api_key =
            discovery::resolve_provider_api_key(name, provider, &config, Some(home), resolver);
        match runtime.block_on(discovery::list_models_with_home(
            name,
            provider,
            api_key.as_deref(),
            Some(home),
        )) {
            Ok(models) => {
                println!("{name}: verbunden ({} Modelle)", models.len());
                for model in models
                    .iter()
                    .filter(|model| !free_only || is_free_model(model))
                {
                    print_discovered_model(model);
                }
                if models.is_empty() {
                    // Ein Provider, der 0 Modelle meldet, ist fast immer ein
                    // Auth-/Endpunkt-Problem (siehe Modul-Doku) — niemals als
                    // "der Live-Stand ist jetzt leer" interpretieren und
                    // dementsprechend nichts löschen.
                    println!("  0 Modelle gemeldet — nichts entfernt; Anmeldung/Endpunkt prüfen.");
                }
                match apply_scan(
                    &context,
                    name,
                    models,
                    scan_coverage(provider),
                    free_only,
                    prune,
                ) {
                    Ok((plan, output)) => {
                        for line in scan_lines(&plan) {
                            println!("{line}");
                        }
                        for warning in save_warnings(&output) {
                            println!("  Hinweis: {warning}");
                        }
                    }
                    Err(reason) => {
                        println!("{name}: {reason}");
                        failed.push(name.clone());
                    }
                }
            }
            Err(error) => {
                println!("{name}: {error}");
                failed.push(name.clone());
            }
        }
    }
    if !failed.is_empty() {
        return Err(operation_error(format!(
            "Scan fehlgeschlagen für: {}",
            failed.join(", ")
        )));
    }
    Ok(())
}

/// Übergibt die ungefilterte Antwort eines Anbieters an die Modellverwaltung.
///
/// # Errors
/// Hindernis oder Fehler der Modellverwaltung.
fn apply_scan(
    ctx: &OpContext,
    provider: &str,
    reported: Vec<DiscoveredModel>,
    coverage: ScanCoverage,
    free_only: bool,
    prune: bool,
) -> Result<(ChangePlan, OpOutput), String> {
    let change = ModelChange::Scan {
        provider: provider.to_owned(),
        reported,
        coverage,
        free_only,
        prune,
    };
    let plan = model_admin::plan(ctx, &change).map_err(admin_message)?;
    if !plan.blocked_by.is_empty() {
        return Err(blocked_message(&plan));
    }
    let output = model_admin::apply(ctx, &plan).map_err(admin_message)?;
    Ok((plan, output))
}

/// Ob die Liste des Anbieters vollständig ist. Beim ChatGPT-Plan fehlen
/// versteckte Einträge, und Codex filtert nach Client-Version.
fn scan_coverage(provider: &harw_config::ProviderToml) -> ScanCoverage {
    if provider.api == harw_provider_http::CHATGPT_PLAN_API
        || provider
            .auth
            .as_ref()
            .is_some_and(harw_provider_http::is_codex_login_reference)
    {
        ScanCoverage::Filtered
    } else {
        ScanCoverage::Complete
    }
}

/// Was ein Scan geändert hat, ohne jeden einzelnen Dateischritt.
fn scan_lines(plan: &ChangePlan) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(report) = &plan.scan {
        lines.extend(report.added.iter().map(|id| format!("  hinzugefügt: {id}")));
        lines.extend(report.updated.iter().map(|update| {
            format!(
                "  geändert: {} {}: {} -> {}",
                update.id,
                update.field,
                update.before.as_deref().unwrap_or("unbekannt"),
                update.after
            )
        }));
        lines.extend(
            report
                .missing
                .iter()
                .filter(|id| {
                    !report.pruned.contains(*id)
                        && !report.kept_in_use.iter().any(|(kept, _)| kept == *id)
                })
                .map(|id| format!("  nicht mehr gemeldet: {id}")),
        );
        lines.extend(report.pruned.iter().map(|id| format!("  entfernt: {id}")));
        lines.extend(report.kept_in_use.iter().map(|(id, uses)| {
            if uses.is_empty() {
                format!("  behalten (Verwendungen nicht vollständig lesbar): {id}")
            } else {
                let names: BTreeSet<&str> = uses.iter().map(|usage| usage.usage.name()).collect();
                let names: Vec<&str> = names.into_iter().collect();
                format!("  behalten (in Verwendung: {}): {id}", names.join(", "))
            }
        }));
        lines.extend(
            report
                .removed_still_reported
                .iter()
                .map(|id| format!("  früher entfernt, wird weiter gemeldet: {id}")),
        );
        lines.extend(
            report
                .suggested
                .iter()
                .map(|id| format!("  Vorschlag aus dem Katalog, nicht übernommen: {id}")),
        );
        lines.extend(
            report
                .skipped
                .iter()
                .map(|(id, reason)| format!("  übersprungen ({reason}): {id}")),
        );
    }
    lines.extend(
        plan.warnings
            .iter()
            .map(|warning| format!("  Hinweis: {warning}")),
    );
    lines
}

fn parse_model_target(target: &str) -> Result<(&str, &str), ModelsError> {
    let Some((provider, model)) = target.split_once('/') else {
        return Err(ModelsError::InvalidModelTarget {
            target: target.to_owned(),
        });
    };
    if provider.is_empty() || model.is_empty() {
        return Err(ModelsError::InvalidModelTarget {
            target: target.to_owned(),
        });
    }
    Ok((provider, model))
}

fn provider_path(profile: &Path, provider: &str) -> PathBuf {
    profile.join("providers").join(format!("{provider}.toml"))
}

fn write_provider_model_list(
    path: &Path,
    ids: impl IntoIterator<Item = String>,
) -> Result<(), ModelsError> {
    let mut document = open_document(path)?;
    let mut models = toml_edit::Array::new();
    for id in ids.into_iter().collect::<BTreeSet<_>>() {
        models.push(id);
    }
    document["models"] = toml_edit::value(models);
    write_atomic(path, document.to_string().as_bytes())
}

fn add_model(home: &Path, target: &str) -> Result<(), ModelsError> {
    let (provider_name, model_id) = parse_model_target(target)?;
    let (config, profile) = load_config_and_profile(home)?;
    let provider =
        config
            .providers
            .get(provider_name)
            .ok_or_else(|| ModelsError::ProviderNotFound {
                name: provider_name.to_owned(),
            })?;
    if !provider.enabled {
        return Err(ModelsError::ProviderDisabled {
            provider: provider_name.to_owned(),
        });
    }
    if !config
        .models
        .values()
        .any(|model| model.provider == provider_name && model.id == model_id)
    {
        return Err(ModelsError::ModelNotLive {
            provider: provider_name.to_owned(),
            model: model_id.to_owned(),
        });
    }
    let mut selected = provider.models.iter().cloned().collect::<BTreeSet<_>>();
    selected.insert(model_id.to_owned());
    write_provider_model_list(&provider_path(&profile, provider_name), selected)?;
    println!("{provider_name}/{model_id} hinzugefügt.");
    Ok(())
}

fn run_model_picker(home: &Path) -> Result<(), ModelsError> {
    run_model_picker_with(home, harw_tui::run_model_picker_for)
}

/// Keep config loading, lifecycle filtering, and profile persistence on the same
/// path when exercising the terminal entry-point boundary in headless tests.
fn run_model_picker_with(
    home: &Path,
    pick: impl FnOnce(
        harw_config::UiLanguage,
        Vec<harw_tui::ModelPickerProvider>,
    ) -> Result<Option<harw_tui::ModelPickerOutcome>, harw_tui::TuiError>,
) -> Result<(), ModelsError> {
    let (config, profile) = load_config_and_profile(home)?;
    let now = lifecycle_now();
    let mut deprecated_warnings: Vec<String> = Vec::new();
    let mut retired_notes: Vec<String> = Vec::new();
    let mut providers = config
        .providers
        .iter()
        .filter(|(_, provider)| provider.enabled)
        .map(|(name, provider)| {
            let mut models = config
                .models
                .values()
                .filter(|model| model.provider == *name)
                .map(|model| model.id.clone())
                .collect::<Vec<_>>();
            if models.is_empty() {
                models = provider.models.clone();
            }
            // Abgeschaltete Angebote gar nicht erst anbieten (weder als Zeile noch
            // in der Anfangsauswahl); abgekündigte bleiben wählbar und werden
            // einmal vor dem Picker gemeldet.
            let (picker_provider, deprecated, retired) = lifecycle_filtered_picker_provider(
                name,
                &provider.base_url,
                models,
                &provider.models,
                now,
            );
            deprecated_warnings.extend(deprecated);
            retired_notes.extend(retired);
            picker_provider
        })
        .collect::<Vec<_>>();
    providers.sort_by(|left, right| left.id.cmp(&right.id));
    if providers.is_empty() {
        println!("Keine aktivierten Provider konfiguriert.");
        return Ok(());
    }
    // Die Provider-Map ist ungeordnet: stabile Ausgabe, jede Meldung einmal.
    deprecated_warnings.sort();
    deprecated_warnings.dedup();
    retired_notes.sort();
    retired_notes.dedup();
    for warning in &deprecated_warnings {
        println!("{warning}");
    }
    let picked = pick(config.harness.tui.language, providers);
    // Die Hinweise zu abgeschalteten Modellen stehen nach dem Picker, damit
    // sie nicht vom Alternativbildschirm der TUI verdeckt werden.
    for note in &retired_notes {
        println!("{note}");
    }
    if let Some(outcome) = picked.map_err(|error| ModelsError::Toml {
        path: profile.join("providers"),
        reason: error.to_string(),
    })? {
        let count = outcome.models.len();
        write_provider_model_list(&provider_path(&profile, &outcome.provider), outcome.models)?;
        println!("{}: {count} Modelle gewählt.", outcome.provider);
    }
    Ok(())
}

/// Aktueller Zeitpunkt (UTC) für die Lebenszyklus-Prüfung der Modellauswahl.
fn lifecycle_now() -> Timestamp {
    Timestamp::now_utc()
}

/// Teilt die Modelle eines Providers nach Lebenszyklus (zum Zeitpunkt `now`).
///
/// Rückgabe `(wählbar, Deprecation-Warnungen, Hinweise auf abgeschaltete
/// Modelle)`. Abgekündigte Modelle bleiben in der wählbaren Liste (Reihenfolge
/// unverändert) und erzeugen je eine Warnung `"{provider}/{modell}: {Text}"`;
/// abgeschaltete Modelle fehlen in der wählbaren Liste und erscheinen als
/// `"{provider}/{modell}: abgeschaltet — {Fehler}"`. Modelle ohne Eintrag in
/// der Lebenszyklus-Tabelle bleiben unverändert wählbar.
///
/// Nachgeschlagen wird beim Anbieter hinter `base_url`
/// ([`lifecycle_vendor`]); die Texte nennen den konfigurierten Namen.
fn partition_lifecycle(
    provider: &str,
    base_url: &str,
    models: Vec<String>,
    now: Timestamp,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut selectable = Vec::with_capacity(models.len());
    let mut deprecated_warnings = Vec::new();
    let mut retired_notes = Vec::new();
    let vendor = lifecycle_vendor(provider, base_url);
    let entries = bundled_lifecycles();
    for model in models {
        let Some(entry) = lookup(&entries, vendor, &model) else {
            selectable.push(model);
            continue;
        };
        match entry.lifecycle.check_explicit(provider, &model, now) {
            Ok(ExplicitSelection::Ok) => selectable.push(model),
            Ok(ExplicitSelection::Deprecated { replacements }) => {
                deprecated_warnings.push(deprecation_warning(provider, &model, &replacements));
                selectable.push(model);
            }
            Err(error) => retired_notes.push(format!("{provider}/{model}: abgeschaltet — {error}")),
        }
    }
    (selectable, deprecated_warnings, retired_notes)
}

/// Baut den Picker-Eintrag eines Providers mit angewandtem Lebenszyklus-Filter.
///
/// `models` sind die angebotenen Zeilen, `configured` die bereits konfigurierte
/// Auswahl (`provider.models`). Beide laufen durch [`partition_lifecycle`]:
/// abgeschaltete Angebote fehlen sowohl in den Zeilen als auch in der
/// Anfangsauswahl. Sonst bliebe ein ausgeblendeter, abgeschalteter Eintrag
/// beim Bestätigen (Enter) erhalten und ließe sich nicht abwählen. Rückgabe
/// `(Picker-Eintrag, Deprecation-Warnungen, Hinweise auf abgeschaltete
/// Modelle)`; beide Listen sind sortiert und ohne Duplikate, weil ein Modell
/// zugleich Zeile und Teil der Auswahl sein kann.
fn lifecycle_filtered_picker_provider(
    provider: &str,
    base_url: &str,
    models: Vec<String>,
    configured: &[String],
    now: Timestamp,
) -> (harw_tui::ModelPickerProvider, Vec<String>, Vec<String>) {
    let (models, mut deprecated, mut retired) =
        partition_lifecycle(provider, base_url, models, now);
    let (selected, selected_deprecated, selected_retired) =
        partition_lifecycle(provider, base_url, configured.to_vec(), now);
    deprecated.extend(selected_deprecated);
    retired.extend(selected_retired);
    deprecated.sort();
    deprecated.dedup();
    retired.sort();
    retired.dedup();
    let picker_provider = harw_tui::ModelPickerProvider {
        id: provider.to_owned(),
        models,
        selected: selected.into_iter().collect(),
    };
    (picker_provider, deprecated, retired)
}

/// `true`, wenn `model` als kostenlos gilt: `:free`-Suffix in der ID, oder
/// mindestens ein gemeldeter Preis von `0`.
fn is_free_model(model: &DiscoveredModel) -> bool {
    model.id.ends_with(":free")
        || model.input_price_per_mtok.is_some_and(|price| price <= 0.0)
        || model
            .output_price_per_mtok
            .is_some_and(|price| price <= 0.0)
}

fn print_discovered_model(model: &DiscoveredModel) {
    let context = model
        .context_length
        .map(|ctx| format!(" ctx={ctx}"))
        .unwrap_or_default();
    let output_limit = model
        .max_output_tokens
        .map(|limit| format!(" max_tokens={limit}"))
        .unwrap_or_default();
    let price = match (model.input_price_per_mtok, model.output_price_per_mtok) {
        (Some(input), Some(output)) => format!(" in=${input:.2}/Mtok out=${output:.2}/Mtok"),
        _ => String::new(),
    };
    let tools = match model.supports_tools {
        Some(true) => " tools=ja",
        Some(false) => " tools=nein",
        None => "",
    };
    println!("  {}{context}{output_limit}{price}{tools}", model.id);
}

// ---------------------------------------------------------------------
// `harw models internal …`
// ---------------------------------------------------------------------

fn run_internal(home: &Path, action: Option<InternalAction>) -> Result<(), ModelsError> {
    match action {
        None | Some(InternalAction::Show) => {
            let (config, _profile) = load_config_and_profile(home)?;
            print_internal_points(&config);
            Ok(())
        }
        Some(InternalAction::Set {
            point,
            model,
            provider,
        }) => {
            let point = parse_point(&point)?;
            set_internal_choice(home, point, &model, provider.as_deref())?;
            println!("{}: Modell auf {model:?} gesetzt.", point.key());
            Ok(())
        }
        Some(InternalAction::Main { point }) => {
            let point = parse_point(&point)?;
            set_internal_main(home, point)?;
            println!("{}: erzwingt das Hauptmodell.", point.key());
            Ok(())
        }
        Some(InternalAction::Reset { point }) => {
            let point = parse_point(&point)?;
            reset_internal_choice(home, point)?;
            println!("{}: explizite Wahl entfernt.", point.key());
            Ok(())
        }
        Some(InternalAction::OpenrouterDefaults { state }) => {
            let enabled = state == OnOff::On;
            set_openrouter_defaults(home, enabled)?;
            println!("use_openrouter_defaults = {enabled}");
            Ok(())
        }
    }
}

/// Parst einen Stellen-Schlüssel; der Fehler listet alle gültigen Schlüssel.
fn parse_point(raw: &str) -> Result<harw_config::InternalModelPoint, ModelsError> {
    harw_config::InternalModelPoint::parse(raw).ok_or_else(|| ModelsError::UnknownPoint {
        point: raw.to_owned(),
        valid: harw_config::InternalModelPoint::ALL
            .iter()
            .map(|point| point.key())
            .collect::<Vec<_>>()
            .join(", "),
    })
}

/// Druckt jede interne Modellstelle mit ihrer effektiven Auflösung
/// (`harw_config::resolve_internal_model`) und Quelle; verwendet von
/// `harw models list` und `harw models internal show`.
fn print_internal_points(config: &harw_config::ResolvedConfig) {
    println!("== Interne Modellstellen ==");
    for point in harw_config::InternalModelPoint::ALL {
        let resolved = harw_config::resolve_internal_model(config, point);
        let target = if resolved.is_main_model() {
            "Hauptmodell".to_owned()
        } else {
            format!(
                "{}/{}",
                resolved.provider.as_deref().unwrap_or("?"),
                resolved.model.as_deref().unwrap_or("?")
            )
        };
        let source = match resolved.source {
            harw_config::InternalModelSource::Explicit => "explizit",
            harw_config::InternalModelSource::OpenRouterDefault => "OpenRouter-Standard",
            harw_config::InternalModelSource::MainModel => "Hauptmodell",
        };
        println!(
            "{}\t{}\t{target}\tquelle={source}",
            point.key(),
            point.description()
        );
    }
    if !harw_config::openrouter_available(config) {
        println!(
            "Tipp: `harw settings provider add openrouter` bzw. Einrichtung erneut ausführen, \
um günstige NVIDIA-Nemotron-Modelle für interne Aufgaben zu nutzen."
        );
    }
}

/// Setzt `[internal_models.<point>] model = …` (und optional `provider`).
fn set_internal_choice(
    home: &Path,
    point: harw_config::InternalModelPoint,
    model: &str,
    provider: Option<&str>,
) -> Result<(), ModelsError> {
    mutate_internal_models_table(home, |table| {
        let sub = ensure_table(table, point.key())?;
        sub.insert("model", value(model));
        if let Some(provider) = provider {
            sub.insert("provider", value(provider));
        } else {
            sub.remove("provider");
        }
        Ok(())
    })
}

/// Erzwingt das Hauptmodell für `point`: legt eine leere
/// `[internal_models.<point>]`-Tabelle an (`model`/`provider` entfernt),
/// die `harw_config::resolve_internal_model` als `MainModel` liest.
fn set_internal_main(
    home: &Path,
    point: harw_config::InternalModelPoint,
) -> Result<(), ModelsError> {
    mutate_internal_models_table(home, |table| {
        let sub = ensure_table(table, point.key())?;
        sub.remove("model");
        sub.remove("provider");
        Ok(())
    })
}

/// Entfernt `[internal_models.<point>]` vollständig; die Auflösung fällt auf
/// den OpenRouter-Standard bzw. das Hauptmodell zurück.
fn reset_internal_choice(
    home: &Path,
    point: harw_config::InternalModelPoint,
) -> Result<(), ModelsError> {
    mutate_internal_models_table(home, |table| {
        table.remove(point.key());
        Ok(())
    })
}

/// Setzt `[internal_models] use_openrouter_defaults = true|false`.
fn set_openrouter_defaults(home: &Path, enabled: bool) -> Result<(), ModelsError> {
    mutate_internal_models_table(home, |table| {
        table.insert("use_openrouter_defaults", value(enabled));
        Ok(())
    })
}

/// Öffnet die globale Profil-`config.toml` als `toml_edit`-Dokument, stellt
/// sicher, dass `[internal_models]` eine Tabelle ist, übergibt sie an
/// `mutate` und schreibt das Ergebnis atomar zurück.
///
/// `harw_config::ConfigWriter` bietet kein `remove_value` für beliebige
/// Pfade (siehe Moduldoku); diese Funktion editiert das Dokument daher
/// direkt, exakt wie `ConfigWriter::set_value`/`ensure_table` intern
/// arbeiten (`harw-config/src/writer.rs`), nur ohne die dortige
/// `[permissions]`-spezifische Validierung — hier unnötig, da
/// `[internal_models]` kein Feld von `PermissionsSection` berührt.
fn mutate_internal_models_table(
    home: &Path,
    mutate: impl FnOnce(&mut toml_edit::Table) -> Result<(), ModelsError>,
) -> Result<(), ModelsError> {
    let path = global_config_path(home)?;
    let mut doc = open_document(&path)?;
    let root = doc.as_table_mut();
    let table = ensure_table(root, "internal_models")?;
    mutate(table)?;
    write_atomic(&path, doc.to_string().as_bytes())
}

/// Liest `path` als `toml_edit::DocumentMut`; eine fehlende Datei wird als
/// leeres Dokument behandelt (wie `ConfigWriter::open`).
fn open_document(path: &Path) -> Result<toml_edit::DocumentMut, ModelsError> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(ModelsError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    content
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| ModelsError::Toml {
            path: path.to_path_buf(),
            reason: harw_config::ConfigError::toml_reason(&content, error.span(), error.message()),
        })
}

/// Stellt sicher, dass `table[key]` eine Tabelle ist, und gibt eine
/// veränderliche Referenz darauf zurück. Minimal nachgebaut aus
/// `harw_config::writer::ensure_table` (privat in der Schwester-Crate).
///
/// # Errors
/// [`ModelsError::Config`] mit [`harw_config::ConfigError::WriterShapeMismatch`],
/// falls `table[key]` unmittelbar nach dem Normalisieren auf eine Tabelle
/// dennoch nicht als Tabelle gelesen werden kann (interner Zustandsfehler).
fn ensure_table<'a>(
    table: &'a mut toml_edit::Table,
    key: &str,
) -> Result<&'a mut toml_edit::Table, ModelsError> {
    if !matches!(table.get(key), Some(item) if item.is_table()) {
        table.insert(key, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    table
        .get_mut(key)
        .and_then(toml_edit::Item::as_table_mut)
        .ok_or_else(|| {
            ModelsError::from(harw_config::ConfigError::WriterShapeMismatch {
                key: key.to_owned(),
                expected: "table",
            })
        })
}

// ---------------------------------------------------------------------
// `harw models default …`
// ---------------------------------------------------------------------

/// Setzt `default_provider` und `default_model` zusammen in der globalen
/// Profil-Config. Gelesen und geprüft wird unter der Dateisperre; bei einem
/// Fehler wird nichts geschrieben.
fn set_default_model(home: &Path, input: &str) -> Result<ModelRef, ModelsError> {
    let path = global_config_path(home)?;
    let mut writer = ConfigWriter::open_locked(&path)?;
    let (config, _profile) = load_config_and_profile(home)?;
    let target = resolve_default_target(&config, input)?;
    writer.set_value("default_provider", value(target.provider.as_str()))?;
    writer.set_value("default_model", value(target.id.as_str()))?;
    writer.save()?;
    Ok(target)
}

/// Liest `anbieter/modell`, eine Modell-ID oder einen Alias.
///
/// Eine ID kann selbst `/` enthalten. Ohne passenden Anbieter davor gilt die
/// ganze Eingabe als ID, gesucht nur bei aktivierten Anbietern.
fn resolve_default_target(
    config: &harw_config::ResolvedConfig,
    input: &str,
) -> Result<ModelRef, ModelsError> {
    let knows = |provider: &str, id: &str| {
        config
            .models_of(provider)
            .iter()
            .any(|model| model.id == id)
            || config
                .providers
                .get(provider)
                .is_some_and(|entry| entry.models.iter().any(|model| model == id))
    };
    if let Some((provider, id)) = input.split_once('/')
        && let Some(entry) = config.providers.get(provider)
        && knows(provider, id)
    {
        if !entry.enabled {
            return Err(ModelsError::ProviderDisabled {
                provider: provider.to_owned(),
            });
        }
        return Ok(ModelRef::new(provider, id));
    }
    let enabled: Vec<&String> = config
        .providers
        .iter()
        .filter(|(_, provider)| provider.enabled)
        .map(|(name, _)| name)
        .collect();
    let mut matches: Vec<ModelRef> = enabled
        .iter()
        .filter(|name| knows(name, input))
        .map(|name| ModelRef::new(name.as_str(), input))
        .collect();
    if matches.is_empty() {
        for name in &enabled {
            for model in config.models_of(name) {
                if model.aliases.iter().any(|alias| alias == input) {
                    matches.push(ModelRef::new(name.as_str(), model.id.as_str()));
                }
            }
        }
    }
    matches.sort();
    matches.dedup();
    match matches.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(ModelsError::UnknownModel {
            id: input.to_owned(),
        }),
        several => Err(ModelsError::AmbiguousModel {
            id: input.to_owned(),
            pairs: several
                .iter()
                .map(|target| format!("{}/{}", target.provider, target.id))
                .collect(),
        }),
    }
}

// ---------------------------------------------------------------------
// Atomares Schreiben (siehe Modul-Doku).
// ---------------------------------------------------------------------

/// Schreibt `content` atomar nach `path`: ein `0600`-Temp-Nachbar wird
/// angelegt, geschrieben, synchronisiert und über `path` umbenannt. Minimal
/// nachgebaut aus `crate::settings::write_atomic`/`crate::onboarding::write_file`
/// (siehe Modul-Doku).
fn write_atomic(path: &Path, content: &[u8]) -> Result<(), ModelsError> {
    let parent = path.parent().ok_or_else(|| ModelsError::Io {
        path: path.to_path_buf(),
        source: std::io::Error::other("Zielpfad hat kein Elternverzeichnis"),
    })?;
    std::fs::create_dir_all(parent).map_err(|source| ModelsError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let temp_path = parent.join(format!(
        ".models-{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let write_result = options
        .open(&temp_path)
        .and_then(|mut file| file.write_all(content).and_then(|()| file.sync_all()));
    if let Err(source) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(ModelsError::Io {
            path: temp_path,
            source,
        });
    }
    std::fs::rename(&temp_path, path).map_err(|source| {
        let _ = std::fs::remove_file(&temp_path);
        ModelsError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

/// Ein Home mit Anbietern und Modellen für die Tests der Modellverwaltung.
#[cfg(test)]
pub(crate) mod admin_fixture {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use harw_config::ExternalUse;
    use harw_operations::OpContext;
    use harw_ops::model_admin::{ModelUseSource, SharedModelTestBackend, SharedModelUseSource};

    use crate::test_support::{TestResult, ctx};

    struct NoUses;

    impl ModelUseSource for NoUses {
        fn with_stable_uses(
            &self,
            _: &harw_home::ResolvedHomeContext,
            action: &mut dyn FnMut(),
        ) -> Result<(), String> {
            action();
            Ok(())
        }

        fn uses(&self) -> Result<Vec<ExternalUse>, String> {
            Ok(Vec::new())
        }
    }

    /// Anbieter `a` (Liste `main`, `old`; `main` ist die Vorgabe) und `b`
    /// (leere Liste, ebenfalls ein Modell `old`).
    pub(crate) struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        pub(crate) fn new() -> TestResult<Self> {
            let fixture = Self {
                dir: tempfile::tempdir().map_err(ctx("tempdir"))?,
            };
            fixture.write(
                "config.toml",
                "default_provider = \"a\"\ndefault_model = \"main\"\n",
            )?;
            fixture.provider("a", "https://a.example.test/v1", &["main", "old"], "")?;
            fixture.provider("b", "https://b.example.test/v1", &[], "")?;
            fixture.model("a-main", "a", "main", "context_window = 1000\n")?;
            fixture.model("a-old", "a", "old", "")?;
            fixture.model("ganz-anders", "b", "old", "")?;
            std::fs::create_dir_all(fixture.dir.path().join("project")).map_err(ctx("Projekt"))?;
            Ok(fixture)
        }

        pub(crate) fn home(&self) -> PathBuf {
            self.dir.path().join("home")
        }

        /// Pfad im Profil `default`.
        pub(crate) fn path(&self, relative: &str) -> PathBuf {
            self.home().join("profiles/default").join(relative)
        }

        pub(crate) fn write(&self, relative: &str, text: &str) -> TestResult {
            let path = self.path(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(ctx("Verzeichnis"))?;
            }
            std::fs::write(path, text).map_err(ctx("Datei schreiben"))
        }

        pub(crate) fn read(&self, relative: &str) -> TestResult<String> {
            std::fs::read_to_string(self.path(relative)).map_err(ctx("Datei lesen"))
        }

        pub(crate) fn provider(
            &self,
            name: &str,
            base_url: &str,
            models: &[&str],
            extra: &str,
        ) -> TestResult {
            self.write(
                &format!("providers/{name}.toml"),
                &format!(
                    "name = {name:?}\napi = \"openai-chat\"\nbase_url = {base_url:?}\n\
                     auth = \"env:HARW_TEST_UNUSED\"\nmodels = {models:?}\n{extra}"
                ),
            )
        }

        pub(crate) fn model(
            &self,
            file: &str,
            provider: &str,
            id: &str,
            extra: &str,
        ) -> TestResult {
            self.write(
                &format!("models/{file}.toml"),
                &format!("id = {id:?}\nprovider = {provider:?}\n{extra}"),
            )
        }

        pub(crate) fn context_with(
            &self,
            uses: Option<SharedModelUseSource>,
            test: Option<SharedModelTestBackend>,
        ) -> TestResult<OpContext> {
            let resolved = crate::runtime_entry::profile_memory_context(
                &self.home(),
                &self.dir.path().join("project"),
            )
            .map_err(ctx("Home-Kontext"))?;
            super::admin_context_with(resolved, uses, test).map_err(ctx("Kontext"))
        }

        /// Kontext mit einer leeren Quelle der persönlichen UIAs.
        pub(crate) fn context(&self) -> TestResult<OpContext> {
            self.context_with(Some(Arc::new(NoUses)), None)
        }

        /// Alle Dateien mit Inhalt, ohne Sperrdateien.
        pub(crate) fn snapshot(&self) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
            let mut files = BTreeMap::new();
            let mut open = vec![self.dir.path().to_path_buf()];
            while let Some(directory) = open.pop() {
                for entry in std::fs::read_dir(&directory).map_err(ctx("Verzeichnis lesen"))? {
                    let path = entry.map_err(ctx("Eintrag"))?.path();
                    if path.is_dir() {
                        open.push(path);
                    } else if path.extension().and_then(|ext| ext.to_str()) != Some("lock") {
                        let bytes = std::fs::read(&path).map_err(ctx("Datei lesen"))?;
                        files.insert(path, bytes);
                    }
                }
            }
            Ok(files)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::admin_fixture::Fixture;
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx, some_or};

    #[test]
    fn standalone_picker_receives_resolved_profile_language_and_defaults_to_english() -> TestResult
    {
        for (setting, expected) in [
            (None, harw_config::UiLanguage::English),
            (Some("ja"), harw_config::UiLanguage::Japanese),
        ] {
            let (_guard, home) = temp_home()?;
            let profile = global_config_path(&home).map_err(ctx("profile config path"))?;
            if let Some(language) = setting {
                fs::write(&profile, format!("[tui]\nlanguage = \"{language}\"\n"))
                    .map_err(ctx("write chosen language"))?;
            }
            let provider = provider_path(
                profile
                    .parent()
                    .ok_or(TestError::Missing("profile directory"))?,
                "local",
            );
            fs::create_dir_all(
                provider
                    .parent()
                    .ok_or(TestError::Missing("provider directory"))?,
            )
            .map_err(ctx("create provider directory"))?;
            fs::write(&provider, "name = \"local\"\napi = \"openai-chat\"\nbase_url = \"http://localhost:1234/v1\"\nmodels = [\"payload-model\"]\n")
                .map_err(ctx("write provider"))?;
            let mut called = false;
            run_model_picker_with(&home, |language, providers| {
                called = true;
                assert_eq!(language, expected);
                assert_eq!(providers.len(), 1);
                assert_eq!(providers[0].id, "local");
                assert_eq!(providers[0].models, ["payload-model"]);
                assert!(providers[0].selected.contains("payload-model"));
                Ok(None)
            })
            .map_err(ctx("run standalone picker boundary"))?;
            assert!(called, "configured provider must reach the picker");
        }
        Ok(())
    }

    /// Fester Prüfzeitpunkt der Lebenszyklus-Tests: 2026-10-15 00:00 UTC.
    fn lifecycle_test_now() -> TestResult<Timestamp> {
        Timestamp::from_unix_timestamp(1_792_022_400).map_err(ctx("fester Lebenszyklus-Zeitpunkt"))
    }

    /// Ein laut `bundled_lifecycles()` abgeschaltetes Angebot
    /// (`mistral/mistral-ocr-4-0`, Retirement 2026-09-30) fehlt in der
    /// wählbaren Liste und erscheint als Hinweis mit Ersatzmodell; ein Modell
    /// ohne Tabelleneintrag bleibt unverändert wählbar.
    #[test]
    fn partition_lifecycle_excludes_retired_models() -> TestResult {
        let entries = harw_model_catalog::lifecycle::bundled_lifecycles();
        let retired = some_or(
            harw_model_catalog::lifecycle::lookup(&entries, "mistral", "mistral-ocr-4-0"),
            "mistral/mistral-ocr-4-0 in der Lebenszyklus-Tabelle",
        )?;
        let now = lifecycle_test_now()?;
        let (selectable, deprecated, retired_notes) = partition_lifecycle(
            retired.provider,
            "https://api.mistral.ai/v1",
            vec![retired.model.to_owned(), "unbekanntes-modell".to_owned()],
            now,
        );
        assert_eq!(selectable, vec!["unbekanntes-modell".to_owned()]);
        assert!(
            deprecated.is_empty(),
            "keine Deprecation erwartet: {deprecated:?}"
        );
        assert_eq!(retired_notes.len(), 1, "Hinweise: {retired_notes:?}");
        let note = some_or(
            retired_notes.first(),
            "Hinweis auf das abgeschaltete Modell",
        )?;
        assert!(
            note.starts_with("mistral/mistral-ocr-4-0: abgeschaltet — "),
            "Hinweis: {note}"
        );
        assert!(
            note.contains("mistral-ocr-4-1"),
            "Ersatz fehlt im Hinweis: {note}"
        );
        Ok(())
    }

    /// Ein abgekündigtes, noch nicht abgeschaltetes Angebot
    /// (`anthropic/claude-sonnet-4-5-20250929`: deprecated seit 2026-09-30,
    /// retired ab 2026-11-30) bleibt wählbar und erzeugt genau eine Warnung.
    #[test]
    fn partition_lifecycle_keeps_deprecated_models_selectable() -> TestResult {
        let now = lifecycle_test_now()?;
        let (selectable, deprecated, retired_notes) = partition_lifecycle(
            "anthropic",
            "https://api.anthropic.com/v1",
            vec!["claude-sonnet-4-5-20250929".to_owned()],
            now,
        );
        assert_eq!(selectable, vec!["claude-sonnet-4-5-20250929".to_owned()]);
        assert_eq!(deprecated.len(), 1, "Warnungen: {deprecated:?}");
        assert!(
            retired_notes.is_empty(),
            "kein Retirement erwartet: {retired_notes:?}"
        );
        Ok(())
    }

    /// Review-Befund: Eine bereits konfigurierte, inzwischen abgeschaltete
    /// Auswahl (`mistral/mistral-ocr-4-0`) darf nicht unsichtbar in der
    /// Anfangsauswahl des Pickers bleiben. Bestätigen (Enter ohne Umschalten)
    /// gibt genau `selected` zurück; dort darf keine abgeschaltete ID stehen.
    /// Gilt auch, wenn die Zeile selbst gar nicht angeboten wird (Modelle
    /// stammen aus `config.models`, die Auswahl aus `provider.models`).
    #[test]
    fn retired_models_are_dropped_from_the_initial_selection() -> TestResult {
        let entries = harw_model_catalog::lifecycle::bundled_lifecycles();
        let retired = some_or(
            harw_model_catalog::lifecycle::lookup(&entries, "mistral", "mistral-ocr-4-0"),
            "mistral/mistral-ocr-4-0 in der Lebenszyklus-Tabelle",
        )?;
        let now = lifecycle_test_now()?;
        let live = "unbekanntes-modell".to_owned();
        let configured = vec![live.clone(), retired.model.to_owned()];

        // Zeile und Auswahl enthalten das abgeschaltete Angebot.
        let (picker, deprecated, retired_notes) = lifecycle_filtered_picker_provider(
            retired.provider,
            "https://api.mistral.ai/v1",
            configured.clone(),
            &configured,
            now,
        );
        assert_eq!(picker.id, retired.provider);
        assert_eq!(picker.models, vec![live.clone()]);
        assert_eq!(picker.selected, BTreeSet::from([live.clone()]));
        let confirmed = picker.selected.iter().cloned().collect::<Vec<_>>();
        assert_eq!(confirmed, vec![live.clone()]);
        assert!(
            !confirmed.iter().any(|id| id == retired.model),
            "abgeschaltete ID in der bestätigten Auswahl: {confirmed:?}"
        );
        assert!(
            deprecated.is_empty(),
            "keine Deprecation erwartet: {deprecated:?}"
        );
        // Zeile und Auswahl melden dasselbe Modell: der Hinweis kommt genau einmal.
        assert_eq!(retired_notes.len(), 1, "Hinweise: {retired_notes:?}");
        let note = some_or(
            retired_notes.first(),
            "Hinweis auf das abgeschaltete Modell",
        )?;
        assert!(
            note.starts_with("mistral/mistral-ocr-4-0: abgeschaltet — "),
            "Hinweis: {note}"
        );

        // Das abgeschaltete Angebot steht nur in der Auswahl, nicht in den Zeilen.
        let (picker, _, retired_notes) = lifecycle_filtered_picker_provider(
            retired.provider,
            "https://api.mistral.ai/v1",
            vec![live.clone()],
            &configured,
            now,
        );
        assert_eq!(picker.models, vec![live.clone()]);
        assert_eq!(picker.selected, BTreeSet::from([live]));
        assert_eq!(retired_notes.len(), 1, "Hinweise: {retired_notes:?}");
        Ok(())
    }

    /// Ein abgekündigtes (noch nicht abgeschaltetes) Angebot bleibt in der
    /// Anfangsauswahl erhalten und wird einmal gewarnt.
    #[test]
    fn deprecated_models_stay_in_the_initial_selection() -> TestResult {
        let now = lifecycle_test_now()?;
        let configured = vec!["claude-sonnet-4-5-20250929".to_owned()];
        let (picker, deprecated, retired_notes) = lifecycle_filtered_picker_provider(
            "anthropic",
            "https://api.anthropic.com/v1",
            configured.clone(),
            &configured,
            now,
        );
        assert_eq!(picker.models, configured);
        assert_eq!(
            picker.selected,
            configured.iter().cloned().collect::<BTreeSet<_>>()
        );
        assert_eq!(deprecated.len(), 1, "Warnungen: {deprecated:?}");
        assert!(
            retired_notes.is_empty(),
            "kein Retirement erwartet: {retired_notes:?}"
        );
        Ok(())
    }

    fn refused(result: Result<(), String>) -> TestResult<String> {
        match result {
            Err(message) => Ok(message),
            Ok(()) => Err(TestError::Unexpected("Ablehnung erwartet".into())),
        }
    }

    const YES: ChangeOptions = ChangeOptions {
        yes: true,
        dry_run: false,
        output: OutputFormat::Text,
    };

    #[test]
    fn remove_deletes_only_the_named_providers_file() -> TestResult {
        let fixture = Fixture::new()?;
        let other = fixture.read("models/ganz-anders.toml")?;
        let context = fixture.context()?;
        let mut asked = 0;
        remove_model(
            &context,
            &ModelRef::new("a", "old"),
            ChangeOptions::default(),
            &mut |_| {
                asked += 1;
                Ok(true)
            },
        )
        .map_err(ctx("entfernen"))?;
        assert_eq!(asked, 1);
        assert!(!fixture.path("models/a-old.toml").exists());
        assert_eq!(fixture.read("models/ganz-anders.toml")?, other);
        Ok(())
    }

    #[test]
    fn a_used_model_stays_even_with_yes() -> TestResult {
        let fixture = Fixture::new()?;
        let context = fixture.context()?;
        let before = fixture.snapshot()?;
        let mut asked = false;
        let message = refused(remove_model(
            &context,
            &ModelRef::new("a", "main"),
            YES,
            &mut |_| {
                asked = true;
                Ok(true)
            },
        ))?;
        assert!(message.starts_with("Nicht geändert:"), "{message}");
        assert!(message.contains("Wird benutzt"), "{message}");
        assert!(!asked);
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    #[test]
    fn removal_without_a_use_source_is_refused() -> TestResult {
        let fixture = Fixture::new()?;
        let context = fixture.context_with(None, None)?;
        let before = fixture.snapshot()?;
        refused(remove_model(
            &context,
            &ModelRef::new("a", "old"),
            YES,
            &mut |_| Ok(true),
        ))?;
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    #[test]
    fn removal_without_consent_changes_nothing_and_yes_does_not_ask() -> TestResult {
        let fixture = Fixture::new()?;
        let context = fixture.context()?;
        let target = ModelRef::new("a", "old");
        let before = fixture.snapshot()?;
        for answer in [Ok(false), Err("kein Terminal".to_owned())] {
            refused(remove_model(
                &context,
                &target,
                ChangeOptions::default(),
                &mut |_| answer.clone(),
            ))?;
            assert_eq!(fixture.snapshot()?, before);
        }
        let preview = ChangeOptions {
            dry_run: true,
            ..ChangeOptions::default()
        };
        remove_model(&context, &target, preview, &mut |_| {
            Err("darf nicht fragen".to_owned())
        })
        .map_err(ctx("Vorschau"))?;
        assert_eq!(fixture.snapshot()?, before);

        remove_model(&context, &target, YES, &mut |_| {
            Err("darf nicht fragen".to_owned())
        })
        .map_err(ctx("entfernen"))?;
        assert!(!fixture.path("models/a-old.toml").exists());
        Ok(())
    }

    #[test]
    fn the_last_allow_list_entry_stays() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.provider("c", "https://c.example.test/v1", &["only"], "")?;
        fixture.model("c-only", "c", "only", "")?;
        let context = fixture.context()?;
        let before = fixture.snapshot()?;
        refused(remove_model(
            &context,
            &ModelRef::new("c", "only"),
            YES,
            &mut |_| Ok(true),
        ))?;
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    fn reported(id: &str, price: Option<f64>) -> DiscoveredModel {
        DiscoveredModel {
            id: id.to_owned(),
            context_length: None,
            max_output_tokens: None,
            input_price_per_mtok: price,
            output_price_per_mtok: price,
            supports_tools: None,
        }
    }

    #[test]
    fn a_scan_with_zero_models_changes_nothing_and_only_suggests() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.provider("openai", "https://api.openai.com/v1", &["kept"], "")?;
        fixture.model("openai-kept", "openai", "kept", "")?;
        let context = fixture.context()?;
        let before = fixture.snapshot()?;
        let (plan, _output) = apply_scan(
            &context,
            "openai",
            Vec::new(),
            ScanCoverage::Complete,
            false,
            true,
        )
        .map_err(ctx("Scan"))?;
        assert_eq!(fixture.snapshot()?, before);
        let report = some_or(plan.scan.as_ref(), "Scanbericht")?;
        assert!(!report.suggested.is_empty());
        Ok(())
    }

    #[test]
    fn free_only_with_prune_keeps_reported_paid_models() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.provider(
            "a",
            "https://a.example.test/v1",
            &["main", "old", "paid"],
            "",
        )?;
        fixture.model("a-paid", "a", "paid", "")?;
        let context = fixture.context()?;
        apply_scan(
            &context,
            "a",
            vec![
                reported("main", None),
                reported("paid", Some(1.0)),
                reported("gratis", Some(0.0)),
            ],
            ScanCoverage::Complete,
            true,
            true,
        )
        .map_err(ctx("Scan"))?;
        let provider: harw_config::ProviderToml =
            toml::from_str(&fixture.read("providers/a.toml")?).map_err(ctx("Anbieter"))?;
        assert!(provider.models.contains(&"paid".to_owned()));
        assert!(provider.models.contains(&"main".to_owned()));
        assert!(!provider.models.contains(&"old".to_owned()));
        assert!(fixture.path("models/a-paid.toml").exists());
        assert!(!fixture.path("models/a-old.toml").exists());
        assert!(fixture.path("models/ganz-anders.toml").exists());
        Ok(())
    }

    #[test]
    fn default_sets_provider_and_model_together() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.model("b-vendor", "b", "vendor/model", "")?;
        fixture.provider(
            "off",
            "https://off.example.test/v1",
            &["main"],
            "enabled = false\n",
        )?;
        let home = fixture.home();
        let saved = |fixture: &Fixture| -> TestResult<(Option<String>, Option<String>)> {
            let writer = ConfigWriter::open(&fixture.path("config.toml")).map_err(ctx("Config"))?;
            Ok((
                writer.get_value("default_provider"),
                writer.get_value("default_model"),
            ))
        };
        let pair = |provider: &str, id: &str| (Some(provider.to_owned()), Some(id.to_owned()));

        let before = fixture.read("config.toml")?;
        let Err(error) = set_default_model(&home, "old") else {
            return Err(TestError::Unexpected("mehrdeutige ID".into()));
        };
        assert!(matches!(error, ModelsError::AmbiguousModel { .. }));
        let message = error.to_string();
        assert!(message.contains("a/old, b/old"), "{message}");
        assert!(matches!(
            set_default_model(&home, "nirgends"),
            Err(ModelsError::UnknownModel { .. })
        ));
        assert!(matches!(
            set_default_model(&home, "off/main"),
            Err(ModelsError::ProviderDisabled { .. })
        ));
        assert_eq!(fixture.read("config.toml")?, before);

        set_default_model(&home, "b/old").map_err(ctx("Paar"))?;
        assert_eq!(saved(&fixture)?, pair("b", "old"));
        // Der deaktivierte Anbieter mit demselben Modell zählt nicht.
        set_default_model(&home, "main").map_err(ctx("eindeutige ID"))?;
        assert_eq!(saved(&fixture)?, pair("a", "main"));
        set_default_model(&home, "vendor/model").map_err(ctx("ID mit Schrägstrich"))?;
        assert_eq!(saved(&fixture)?, pair("b", "vendor/model"));
        Ok(())
    }

    #[test]
    fn lifecycle_follows_the_service_address_and_names_the_provider() -> TestResult {
        let now = lifecycle_test_now()?;
        let model = vec!["claude-sonnet-4-5-20250929".to_owned()];
        let (selectable, deprecated, _) = partition_lifecycle(
            "claude-api",
            "https://api.anthropic.com/v1",
            model.clone(),
            now,
        );
        assert_eq!(selectable, model);
        let warning = some_or(deprecated.first(), "Warnung")?;
        assert!(warning.contains("claude-api/"), "{warning}");

        let (_, deprecated, retired_notes) =
            partition_lifecycle("claude-api", "https://proxy.example/v1", model, now);
        assert!(deprecated.is_empty() && retired_notes.is_empty());
        Ok(())
    }

    fn temp_home() -> TestResult<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let home = dir.path().join("harw-home");
        harw_home::ensure_home(&home).map_err(ctx("ensure_home"))?;
        Ok((dir, home))
    }

    #[test]
    fn test_host_only_strips_scheme_and_path() {
        assert_eq!(host_only("https://api.acme.test/v1"), "api.acme.test");
        assert_eq!(host_only("http://localhost:11434"), "localhost:11434");
    }

    #[test]
    fn add_selects_the_model_for_its_provider() -> TestResult {
        let (_guard, home) = temp_home()?;
        let profile = home.join("profiles/default");
        let providers = profile.join("providers");
        let models = profile.join("models");
        std::fs::create_dir_all(&providers).map_err(ctx("providers dir"))?;
        std::fs::create_dir_all(&models).map_err(ctx("models dir"))?;
        std::fs::write(
            providers.join("acme.toml"),
            "name = \"acme\"\napi = \"openai-chat\"\nbase_url = \"https://api.example.test/v1\"\nauth = \"env:ACME_TOKEN\"\nenabled = true\nmodels = []\n",
        )
        .map_err(ctx("provider"))?;
        std::fs::write(
            models.join("model.toml"),
            "id = \"model/with-slash\"\nprovider = \"acme\"\n",
        )
        .map_err(ctx("model cache"))?;

        add_model(&home, "acme/model/with-slash").map_err(ctx("add live model"))?;
        let provider: harw_config::ProviderToml = toml::from_str(
            &std::fs::read_to_string(providers.join("acme.toml")).map_err(ctx("read provider"))?,
        )
        .map_err(ctx("parse provider"))?;
        assert_eq!(provider.models, ["model/with-slash"]);
        Ok(())
    }

    #[test]
    fn test_is_free_model_matches_free_suffix_and_zero_price() {
        let free_suffix = DiscoveredModel {
            id: "nvidia/nemotron-3.5-lightning:free".to_owned(),
            context_length: None,
            max_output_tokens: None,
            input_price_per_mtok: None,
            output_price_per_mtok: None,
            supports_tools: None,
        };
        assert!(is_free_model(&free_suffix));

        let zero_price = DiscoveredModel {
            id: "acme/free-tier".to_owned(),
            context_length: None,
            max_output_tokens: None,
            input_price_per_mtok: Some(0.0),
            output_price_per_mtok: Some(0.0),
            supports_tools: None,
        };
        assert!(is_free_model(&zero_price));

        let paid = DiscoveredModel {
            id: "acme/paid".to_owned(),
            context_length: None,
            max_output_tokens: None,
            input_price_per_mtok: Some(1.5),
            output_price_per_mtok: Some(3.0),
            supports_tools: None,
        };
        assert!(!is_free_model(&paid));
    }

    #[test]
    fn test_parse_point_rejects_unknown_key_and_lists_valid_ones() -> TestResult {
        let result = parse_point("does-not-exist");
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "unknown point must be rejected".into(),
            ));
        };
        let message = error.to_string();
        assert!(message.contains("session_title"));
        assert!(message.contains("does-not-exist"));
        Ok(())
    }

    #[test]
    fn test_set_default_model_round_trips_through_global_config() -> TestResult {
        let (_guard, home) = temp_home()?;
        let providers = home.join("profiles/default/providers");
        std::fs::create_dir_all(&providers).map_err(ctx("providers dir"))?;
        std::fs::write(
            providers.join("acme.toml"),
            "name = \"acme\"\napi = \"openai-chat\"\nbase_url = \"https://api.example.test/v1\"\nauth = \"env:ACME_TOKEN\"\nenabled = true\nmodels = [\"gpt-5.4\"]\n",
        )
        .map_err(ctx("write provider"))?;
        set_default_model(&home, "gpt-5.4").map_err(ctx("set default model"))?;

        let path = global_config_path(&home).map_err(ctx("global config path"))?;
        let writer = ConfigWriter::open(&path).map_err(ctx("reopen"))?;
        assert_eq!(
            writer.get_value("default_model"),
            Some("gpt-5.4".to_owned())
        );
        assert_eq!(
            writer.get_value("default_provider"),
            Some("acme".to_owned())
        );
        Ok(())
    }

    #[test]
    fn test_internal_set_main_reset_round_trip() -> TestResult {
        let (_guard, home) = temp_home()?;
        let point = harw_config::InternalModelPoint::Explorer;

        set_internal_choice(
            &home,
            point,
            "nvidia/nemotron-3-super-120b-a12b",
            Some("openrouter"),
        )
        .map_err(ctx("set internal choice"))?;
        let path = global_config_path(&home).map_err(ctx("global config path"))?;
        let writer = ConfigWriter::open(&path).map_err(ctx("reopen after set"))?;
        assert_eq!(
            writer.get_value("internal_models.explorer.model"),
            Some("nvidia/nemotron-3-super-120b-a12b".to_owned())
        );
        assert_eq!(
            writer.get_value("internal_models.explorer.provider"),
            Some("openrouter".to_owned())
        );

        set_internal_main(&home, point).map_err(ctx("force main model"))?;
        let writer = ConfigWriter::open(&path).map_err(ctx("reopen after main"))?;
        assert_eq!(writer.get_value("internal_models.explorer.model"), None);
        assert_eq!(writer.get_value("internal_models.explorer.provider"), None);

        reset_internal_choice(&home, point).map_err(ctx("reset choice"))?;
        let content = std::fs::read_to_string(&path).map_err(ctx("read config after reset"))?;
        assert!(!content.contains("[internal_models.explorer]"));
        Ok(())
    }

    #[test]
    fn test_openrouter_defaults_toggle_round_trips() -> TestResult {
        let (_guard, home) = temp_home()?;
        set_openrouter_defaults(&home, false).map_err(ctx("disable openrouter defaults"))?;
        let path = global_config_path(&home).map_err(ctx("global config path"))?;
        let writer = ConfigWriter::open(&path).map_err(ctx("reopen"))?;
        assert_eq!(
            writer.get_value("internal_models.use_openrouter_defaults"),
            Some("false".to_owned())
        );
        Ok(())
    }

    #[test]
    fn test_run_scan_reports_unknown_provider() -> TestResult {
        let (_guard, home) = temp_home()?;
        let result = execute(
            &home,
            Some(ModelsAction::Scan {
                provider: Some("ghost".to_owned()),
                add: false,
                free_only: false,
                prune: false,
            }),
        );
        let Err(error) = result else {
            return Err(TestError::Unexpected("unknown provider must error".into()));
        };
        assert!(matches!(error, ModelsError::ProviderNotFound { .. }));
        Ok(())
    }

    #[test]
    fn test_run_list_without_providers_succeeds() -> TestResult {
        let (_guard, home) = temp_home()?;
        execute(&home, None).map_err(ctx("list without providers must still succeed"))?;
        Ok(())
    }
}

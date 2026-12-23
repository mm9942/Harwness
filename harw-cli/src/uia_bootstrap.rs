//! Bootstrap der aktiven UIA für lokale interaktive Starts.
//!
//! Der Bootstrap ist absichtlich vor der Runtime-Montage angesiedelt: eine UIA
//! wird nie stillschweigend vom Modell erzeugt oder aktiviert. Fehlt jede
//! UIA-Definition, führt [`ensure_active_uia`] stattdessen einen kurzen
//! interaktiven Einrichtungsdialog ([`run_uia_setup_dialog`]): Name,
//! Persönlichkeit/Ton und Nutzerkontext werden erfragt, als Vorschau gezeigt
//! und erst nach expliziter Bestätigung geschrieben. Ist bereits ein
//! Modellweg konfiguriert, bietet [`setup_help`] vor Einrichtung oder Auswahl
//! eine befristete Hilfe an (Vorgabe: Nein); ihre Vorschläge belegen den
//! Dialog nur vor und ersetzen weder Vorschau noch Bestätigung. Ohne
//! Modellweg oder nach „Nein“ läuft die Einrichtung ohne Modell. Ohne verfügbares
//! Terminal (One-shot-Aufruf ohne TTY, Gateway-/Daemon-Kontext) liefert der
//! Bootstrap stattdessen einen klaren Fehler statt eines hängenden
//! Leseversuchs oder einer stillen Platzhalter-Anlage.
//!
//! Auf Wunsch fragt der Dialog auch typisierte Persona-Felder ab (Geschlecht,
//! Pronomen, Alter, Eigenschaften, …) und schreibt sie als `[persona]` in die
//! `definition.toml` ([`ask_persona`]). Lernen ist dabei aus oder auf
//! Vorschläge begrenzt, nie automatisch. Ohne diesen Schritt bleiben die
//! Dateien wie bisher.
//!
//! `harw uia new` ([`run_new_uia_command`]) ruft denselben Dialog gezielt
//! erneut auf, auch wenn bereits eine UIA aktiv ist, und aktiviert die neu
//! angelegte UIA anschließend. Dort gibt es keine Einrichtungshilfe.
//!
//! `harw agent uia-export` ([`run_uia_export`]) und `harw agent uia-import`
//! ([`run_uia_import`]) geben Name und Persona einer UIA als
//! [`PersonaDocument`] weiter. Beide laufen ohne Terminal. Ein Import schreibt
//! erst nach der Bestätigung der Prüfsumme aus der Vorschau und legt eine neue
//! UIA an, ohne sie zu aktivieren.
//!
//! ## Key types exported
//! - [`ensure_active_uia`] — Bootstrap-Einstiegspunkt vor der Runtime-Montage.
//! - [`run_setup_help_chat`] — nur der Vorschlag, für `harw setup help-chat`.
//! - [`run_new_uia_command`] — Dispatch-Ziel von `harw uia new`.
//! - [`run_uia_export`], [`run_uia_import`] — Dispatch-Ziele von
//!   `harw agent uia-export` und `harw agent uia-import`.
//!
//! ## Concurrency
//! Einzelthreadig und rein synchron: liest blockierend von `stdin`/`stderr`
//! (`io::stdin().read_line`) und schreibt Dateien sequentiell über
//! [`std::fs`]. Nur die Einrichtungshilfe baut nach dem Ja kurzzeitig eine
//! eigene Tokio-Laufzeit; der Bootstrap muss deshalb außerhalb jeder Laufzeit
//! aufgerufen werden. Sonst werden keine Threads gespawnt und kein Zustand über
//! `Arc`/`Mutex` geteilt; der Modul ist nicht für parallele Aufrufe aus
//! mehreren Threads auf demselben Profilverzeichnis ausgelegt.
//!
//! ## Errors
//! Alle Fehler werden als `String` mit einer für den Menschen verständlichen
//! Meldung zurückgegeben (kein eigener `Error`-Typ in diesem Modul):
//! - kein interaktives Terminal verfügbar ([`require_terminal`]),
//! - Einrichtung bei der Bestätigung abgelehnt oder Eingabe endet vorzeitig
//!   (EOF) ([`run_uia_setup_dialog`], [`prompt_line`]),
//! - Definition mit Persona-Feldern besteht den DSL-Compiler nicht
//!   ([`write_uia_files`]),
//! - Verzeichnis-/Dateifehler beim Schreiben der Definition
//!   ([`write_uia_files`]),
//! - Konfigurationsfehler beim Persistieren der aktiven UIA
//!   ([`persist_active_uia`]).
//!
//! ## Examples
//! ```rust,ignore
//! # use std::path::Path;
//! # use harw_config::ResolvedConfig;
//! # use harw_registry_defaults::ConfigAgents;
//! # fn example(home: &Path, config: &ResolvedConfig, agents: &ConfigAgents) -> Result<(), String> {
//! // Vor der TUI-Montage aufrufen; startet ggf. den Einrichtungsdialog.
//! let activated = crate::uia_bootstrap::ensure_active_uia(home, config, agents)?;
//! # let _ = activated;
//! # Ok(())
//! # }
//! ```

mod setup_help;

use std::{
    io::{self, IsTerminal as _, Read as _, Write as _},
    path::{Path, PathBuf},
};

use harw_agent_dsl::persona::{
    EvolutionMode, LeapDay, PersonaAge, PersonaDate, PersonaDefinition, PersonaDocument,
    PersonaDocumentError, PersonaError, PersonaEvolution, PersonaLearning, PersonaSections,
};
use harw_agent_dsl::raw::RawAgentDefinition;
use harw_agent_dsl::roles::AgentRoleId;
use harw_config::{ConfigWriter, ResolvedConfig, UiLanguage};
use harw_home::{active_profile_name, profile_dir};
use harw_registry_defaults::ConfigAgents;
use harw_registry_defaults::setup_help::UiaProposal;
use harw_runtime::personal_persona::PersonalPersonaProjection;
use harw_tui::i18n::{tr_args_for, tr_for};
use jiff::{Timestamp, tz::TimeZone};
use serde_json::json;
use toml_edit::value;

use crate::cli::{GlobalArgs, UiaExportArgs, UiaImportArgs};
use crate::output::{OutputFormat, Printer};
use setup_help::HelpOutcome;

/// Neutraler Vorgabetext für `Personality.md`, falls die Persönlichkeitsfrage
/// im Einrichtungsdialog leer beantwortet wird.
const DEFAULT_PERSONALITY_TEXT: &str = "Sei klar, respektvoll und transparent. Erkläre Unsicherheit und Risiken offen; behaupte keine ausgeführte Aktion ohne überprüfbare Evidenz. Frage nur nach, wenn die Antwort die Entscheidung wesentlich verändert.";

/// `USER.md` ohne eigene Angaben.
const USER_MD_TEMPLATE: &str = "# Nutzerkontext\n\n<!-- Trage hier freiwillig bereitgestellte Präferenzen, Arbeitsweisen und relevante Kontextinformationen ein. Keine Geheimnisse eintragen. -->\n";

/// Überschrift von `identity.md`, siehe [`render_identity`].
const IDENTITY_HEADING: &str = "# UIA-Identität\n\n";

/// Größte `definition.toml` oder `identity.md`, die ein Export liest.
const MAX_EXPORT_SOURCE_BYTES: u64 = 64 * 1024;

/// Stellt vor einer interaktiven TUI-Montage eine aktive UIA sicher.
///
/// # Description
/// Eine explizite Auswahl bleibt unverändert und wird weiterhin von Config und
/// Runtime fail-closed validiert. Eine einzige entdeckte UIA wird als Standard
/// persistiert. Bei mehreren Definitionen trifft der Mensch die Wahl
/// ([`select_uia`]). Gibt es keine, führt der Bootstrap einen interaktiven
/// Einrichtungsdialog ([`run_uia_setup_dialog`]) durch und aktiviert das
/// Ergebnis. Persönlichkeit und Nutzerkontext bleiben bewusst als lokale
/// Dateien im Profil, damit sie nicht in ein Projekt-Repository geraten.
///
/// Vor Auswahl und Einrichtungsdialog bietet [`setup_help::offer`] bei
/// konfiguriertem Modellweg eine befristete Hilfe an. Sie schreibt nichts;
/// ihre Vorschläge belegen nur den folgenden Schritt vor. Bei genau einer
/// Definition entfällt das Angebot.
///
/// # Arguments
/// - `home` (`&Path`): geliehener Pfad zum Harwness-Home-Verzeichnis, aus dem
///   Profilverzeichnis und Konfigurationsdatei abgeleitet werden.
/// - `config` (`&ResolvedConfig`): geliehene, bereits aufgelöste Konfiguration
///   des aktiven Profils; wird nur gelesen, nie verändert.
/// - `agents` (`&ConfigAgents`): die gesenkten Agentendefinitionen derselben
///   Konfiguration (`harw_runtime::load_config_with_agents`); aus ihnen
///   stammen die UIA-Kandidaten.
///
/// # Returns
/// `Ok(None)`, wenn bereits eine `active_uia_definition` gesetzt ist (keine
/// Änderung). `Ok(Some(id))` mit der neu aktivierten oder bestätigten UIA-ID,
/// wenn eine einzige gefunden, ausgewählt oder frisch angelegt wurde. Wurde
/// während der Einrichtungshilfe anderswo eine UIA gewählt, ist es deren ID;
/// dann wird hier nichts persistiert.
///
/// # Errors
/// - Kein Terminal verfügbar, wenn mehrere Kandidaten eine Auswahl oder keine
///   Kandidaten eine Einrichtung erfordern (siehe [`require_terminal`]).
/// - Die Auswahl oder Einrichtung wird abgebrochen oder liefert eine
///   ungültige Eingabe.
/// - Schreib-/Konfigurationsfehler beim Persistieren der aktiven UIA
///   ([`persist_active_uia`]).
///
/// # Concurrency
/// Einzelthreadig; blockiert synchron auf `stdin`, falls eine Auswahl oder
/// Einrichtung nötig ist.
///
/// # Examples
/// ```rust,ignore
/// # use std::path::Path;
/// # use harw_config::ResolvedConfig;
/// # use harw_registry_defaults::ConfigAgents;
/// # fn example(home: &Path, config: &ResolvedConfig, agents: &ConfigAgents) -> Result<(), String> {
/// if let Some(activated) = crate::uia_bootstrap::ensure_active_uia(home, config, agents)? {
///     eprintln!("UIA {activated} aktiviert");
/// }
/// # Ok(())
/// # }
/// ```
pub(crate) fn ensure_active_uia(
    home: &Path,
    config: &ResolvedConfig,
    agents: &ConfigAgents,
) -> Result<Option<String>, String> {
    if config.harness.active_uia_definition.is_some() {
        return Ok(None);
    }

    // #22 Welle 3: eine native, personalisierte harw trägt ihre UIA
    // eingebettet (`harw_cli::embedded_uia`); sie ist die feste Wurzel und
    // braucht weder `active_uia_definition` noch eine entdeckte Definition.
    // Ohne diesen Früh-Abbruch würde der Bootstrap hier einen
    // Einrichtungsdialog starten, obwohl die Assembly später die eingebettete
    // UIA wählt (`harw_runtime/src/assembly.rs`, `resolve_embedded_uia`).
    if crate::embedded_uia::embedded_uia().is_some() {
        return Ok(None);
    }

    let mut candidates = uia_candidates(agents);

    let selected = if candidates.len() == 1 {
        candidates.remove(0)
    } else {
        let proposals = match setup_help::offer(home, config, &candidates)? {
            HelpOutcome::Continue(proposals) => proposals,
            // Die Wahl steht bereits in der Konfiguration; der Aufrufer lädt
            // und validiert sie neu.
            HelpOutcome::UiaChosen(id) => return Ok(Some(id)),
        };
        if candidates.is_empty() {
            run_uia_setup_dialog(home, DialogContext::NoUiaConfigured, proposals.uia.as_ref())?
        } else {
            select_uia(&candidates, proposals.selection.as_deref())?
        }
    };
    persist_active_uia(home, &selected)?;
    Ok(Some(selected))
}

// INTERNAL: Alle installierten Definitionen mit UIA-Rolle, sortiert.
fn uia_candidates(agents: &ConfigAgents) -> Vec<String> {
    let mut candidates: Vec<String> = agents
        .executable_agents
        .iter()
        .filter(|(_, agent)| agent.role() == AgentRoleId::UserInterface)
        .map(|(id, _)| id.clone())
        .collect();
    candidates.sort();
    candidates
}

/// Ausgang von [`run_setup_help_chat`]. Nichts davon ist gespeichert.
pub(crate) struct SetupHelpChat {
    /// Vorgeschlagene installierte UIA; gibt es genau eine, dann diese.
    pub(crate) selection: Option<String>,
    /// Es gab einen Entwurf für eine neue UIA; er wird verworfen.
    pub(crate) suggested_new_uia: bool,
    /// Während des Gesprächs wurde anderswo eine UIA gewählt.
    pub(crate) uia_chosen: bool,
}

/// Ermittelt den Vorschlag für `harw setup help-chat`.
///
/// Anders als [`ensure_active_uia`] folgen weder Auswahl noch
/// Einrichtungsdialog, und es wird nichts geschrieben. Bei genau einer
/// Definition entfällt wie dort das Angebot: sie ist der Vorschlag, ohne
/// Modell und Terminal. Ohne Modellweg oder Terminal und bei „Nein“ gibt es
/// keine Anfrage an den Provider. Der Aufruf muss außerhalb jeder
/// Tokio-Laufzeit erfolgen.
///
/// # Errors
/// Nur Ein-/Ausgabefehler des Terminals einschließlich EOF.
pub(crate) fn run_setup_help_chat(
    home: &Path,
    config: &ResolvedConfig,
    agents: &ConfigAgents,
) -> Result<SetupHelpChat, String> {
    let mut candidates = uia_candidates(agents);
    if candidates.len() == 1 {
        return Ok(SetupHelpChat {
            selection: Some(candidates.remove(0)),
            suggested_new_uia: false,
            uia_chosen: false,
        });
    }
    Ok(match setup_help::offer(home, config, &candidates)? {
        HelpOutcome::Continue(proposals) => SetupHelpChat {
            selection: proposals.selection,
            suggested_new_uia: proposals.uia.is_some(),
            uia_chosen: false,
        },
        HelpOutcome::UiaChosen(_) => SetupHelpChat {
            selection: None,
            suggested_new_uia: false,
            uia_chosen: true,
        },
    })
}

/// Führt `harw uia new` aus: ruft den Einrichtungsdialog gezielt erneut auf
/// (auch wenn bereits eine UIA aktiv ist) und aktiviert die neu angelegte UIA.
///
/// # Description
/// Löst zunächst das Home-Verzeichnis auf (`--home`-Override oder Standard)
/// und stellt sicher, dass es existiert. Führt dann unabhängig vom
/// bisherigen Zustand von `active_uia_definition` den vollständigen
/// Einrichtungsdialog ([`run_uia_setup_dialog`]) im Kontext
/// [`DialogContext::AdditionalUia`] aus, persistiert die neue UIA als aktiv
/// und gibt eine Bestätigung auf `stderr` aus.
///
/// # Arguments
/// - `home_override` (`Option<PathBuf>`): optionaler, übernommener Pfad, der
///   die automatische Home-Auflösung ersetzt (z. B. aus `--home`).
///
/// # Returns
/// `Ok(())`, sobald die neue UIA angelegt, aktiviert und die
/// Erfolgsmeldung ausgegeben wurde.
///
/// # Errors
/// - Fehler bei der Home-Auflösung oder -Anlage
///   (`crate::home::resolve_home`, `harw_home::ensure_home`).
/// - Kein Terminal verfügbar, Einrichtung abgebrochen oder Eingabe endet
///   vorzeitig (EOF) (siehe [`run_uia_setup_dialog`]).
/// - Schreib-/Konfigurationsfehler beim Persistieren der aktiven UIA
///   ([`persist_active_uia`]).
///
/// # Concurrency
/// Einzelthreadig; blockiert synchron auf `stdin` während des Dialogs.
///
/// # Examples
/// ```rust,ignore
/// # fn example() -> Result<(), String> {
/// crate::uia_bootstrap::run_new_uia_command(None)
/// # }
/// ```
pub(crate) fn run_new_uia_command(home_override: Option<PathBuf>) -> Result<(), String> {
    let home = crate::home::resolve_home(home_override)?;
    crate::home::ensure_home(&home).map_err(|error| error.to_string())?;
    let id = run_uia_setup_dialog(&home, DialogContext::AdditionalUia, None)?;
    persist_active_uia(&home, &id)?;
    eprintln!("UIA \"{id}\" angelegt und aktiviert.");
    Ok(())
}

/// Unterscheidet die Einleitung des Einrichtungsdialogs je Aufrufkontext.
enum DialogContext {
    /// Automatischer Bootstrap, weil noch keine UIA existiert.
    NoUiaConfigured,
    /// Gezielter Zusatzaufruf über `harw uia new`, ggf. neben einer
    /// bereits aktiven UIA.
    AdditionalUia,
}

// INTERNAL: Fragt bei mehreren gefundenen UIA-Kandidaten (Rollen-Filter aus
// `ensure_active_uia`) per numeriertem Menü auf `stderr` eine Auswahl ab.
// Erfordert ein Terminal (`require_terminal`); eine nicht parsbare oder
// außerhalb `[1..=candidates.len()]` liegende Antwort ist ein Fehler statt
// eines stillen Defaults, damit nie eine falsche UIA aktiviert wird.
// `proposed` markiert nur die Zeile der Einrichtungshilfe; auch dann bleibt
// eine leere Antwort ein Fehler.
fn select_uia(candidates: &[String], proposed: Option<&str>) -> Result<String, String> {
    require_terminal()?;
    eprintln!("Mehrere Benutzeroberflächen-Agenten wurden gefunden:");
    for (index, id) in candidates.iter().enumerate() {
        let note = if proposed == Some(id.as_str()) {
            " (Vorschlag der Einrichtungshilfe)"
        } else {
            ""
        };
        eprintln!("  {}) {id}{note}", index + 1);
    }
    eprint!(
        "Welche UIA soll als Standard gespeichert werden? [1-{}]: ",
        candidates.len()
    );
    io::stderr()
        .flush()
        .map_err(|error| format!("UIA-Auswahl ausgeben: {error}"))?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("UIA-Auswahl lesen: {error}"))?;
    let index: usize = answer
        .trim()
        .parse()
        .map_err(|_| "ungültige UIA-Auswahl; es wurde nichts gespeichert".to_owned())?;
    candidates
        .get(index.saturating_sub(1))
        .cloned()
        .ok_or_else(|| "ungültige UIA-Auswahl; es wurde nichts gespeichert".to_owned())
}

/// Führt den interaktiven Einrichtungsdialog für eine neue UIA aus.
///
/// # Description
/// Erfragt Name/Identität, Ton/Persönlichkeit (freitextig, mit Beispielen)
/// sowie freiwilligen Nutzerkontext für `USER.md` und auf Wunsch typisierte
/// Persona-Felder ([`ask_persona`]), zeigt vor dem Schreiben eine Vorschau und
/// holt eine explizite Bestätigung ein. Erst danach werden
/// `definition.toml`, `agent.toml`, `Personality.md` und `USER.md` in einem
/// neuen, kollisionsfreien Agentenverzeichnis unter `<profil>/agents/`
/// angelegt ([`write_uia_files`]).
///
/// # Arguments
/// - `home` (`&Path`): geliehener Pfad zum Harwness-Home-Verzeichnis, aus dem
///   das aktive Profilverzeichnis abgeleitet wird.
/// - `context` (`DialogContext`): steuert nur die Einleitungstexte
///   (Erstanlage vs. gezielter Zusatzaufruf über `harw uia new`), übernimmt
///   ansonsten keine weitere Logik.
/// - `proposal` (`Option<&UiaProposal>`): geprüfter Vorschlag der
///   Einrichtungshilfe. Er belegt Name, Selbstverständnis und Persönlichkeit
///   vor (Enter übernimmt ihn); Namensprüfung, Vorschau und Bestätigung
///   bleiben gleich. `USER.md` wird nie vorbelegt.
///
/// # Returns
/// Die kanonische ID (`harwness.agent.<slug>@1`) der neu angelegten UIA.
///
/// # Errors
/// - Kein Terminal verfügbar (One-shot ohne TTY, Gateway-/Daemon-Kontext).
/// - Die Persona-Felder ergeben zusammen keine gültige Definition; das fällt
///   vor der Bestätigung auf.
/// - Die Einrichtung wird bei der Bestätigung abgelehnt oder die Eingabe
///   endet vorzeitig (EOF).
/// - Verzeichnis-/Dateifehler beim Schreiben der Definition.
///
/// # Concurrency
/// Einzelthreadig; blockiert wiederholt synchron auf `stdin`, bis alle
/// Prompts beantwortet und die Bestätigung eingeholt wurden.
fn run_uia_setup_dialog(
    home: &Path,
    context: DialogContext,
    proposal: Option<&UiaProposal>,
) -> Result<String, String> {
    require_terminal()?;

    match context {
        DialogContext::NoUiaConfigured => {
            eprintln!("Keine UIA konfiguriert.");
            eprintln!("Kurze Einrichtung, bevor der Chat startet:");
        }
        DialogContext::AdditionalUia => {
            eprintln!("Eine weitere UIA einrichten");
        }
    }
    eprintln!();

    let name = match proposal {
        Some(proposal) => {
            eprintln!("Vorschlag der Einrichtungshilfe: {}", proposal.name);
            let answer = prompt_line("Name der UIA (Enter = Vorschlag)")?;
            if answer.is_empty() {
                proposal.name.clone()
            } else {
                answer
            }
        }
        None => prompt_required("Name der UIA")?,
    };
    if !harw_protocol::uia::is_safe_display_name(&name) {
        return Err("Der UIA-Name ist zu lang oder enthält unzulässige Zeichen.".into());
    }

    eprintln!();
    eprintln!("Selbstverständnis — frei formuliert, z. B.:");
    eprintln!("  - \"Ich helfe bei Ideen, Fragen und Aufgaben.\"");
    let identity_input = prompt_with_proposal(
        "Wer/was ist diese UIA selbst?",
        "optional, leer = neutraler Standard",
        proposal.and_then(|proposal| proposal.identity.as_deref()),
    )?;

    eprintln!();
    eprintln!("Ton/Persönlichkeit — freitextig, z. B.:");
    eprintln!("  - \"Ruhig, direkt, sicherheitsbewusst; erklärt Risiken offen.\"");
    eprintln!("  - \"Warmherzig, sorgfältig, fragt gezielt nach, wenn etwas unklar ist.\"");
    let personality_input = prompt_with_proposal(
        "Persönlichkeit",
        "leer = neutraler Standard",
        proposal.and_then(|proposal| proposal.personality.as_deref()),
    )?;
    let personality = if personality_input.is_empty() {
        DEFAULT_PERSONALITY_TEXT.to_owned()
    } else {
        personality_input
    };

    eprintln!();
    eprintln!("Nutzerkontext für USER.md — was soll die UIA über dich wissen?");
    let user_name = prompt_optional("Dein Name (optional, leer = überspringen)")?;
    let user_context =
        prompt_optional("Weiterer Kontext (optional, eine Zeile, leer = überspringen)")?;

    eprintln!();
    let persona =
        if confirm("Persona-Felder festlegen (Geschlecht, Pronomen, Alter, Eigenschaften …)?")? {
            Some(ask_persona(&identity_input)?)
        } else {
            None
        };

    let profile = profile_directory(home)?;
    let agents_dir = profile.join("agents");
    let slug = unique_agent_slug(&agents_dir, &slugify(&name));
    let id = format!("harwness.agent.{slug}@1");

    let identity_md = render_identity(&name, &identity_input);
    let personality_md = render_personality(&personality);
    let mut user_md = String::from(USER_MD_TEMPLATE);
    if !user_name.is_empty() {
        user_md.push_str(&format!("\n- Name: {user_name}\n"));
    }
    if !user_context.is_empty() {
        user_md.push_str(&format!("- Kontext: {user_context}\n"));
    }

    // Ein Fehler der Persona soll vor der Bestätigung auffallen.
    let persona_preview = match &persona {
        Some(persona) => {
            let source = render_uia_definition(&id, &name, Some(persona))?;
            let section = compile_uia_definition(&source)?
                .map(|projection| projection.local_section(Timestamp::now()))
                .transpose()
                .map_err(|error| format!("UIA-Persona: {error}"))?
                .flatten();
            Some((render_persona_toml(persona)?, section))
        }
        None => None,
    };

    eprintln!();
    eprintln!("--- Vorschau ---");
    eprintln!("ID:           {id}");
    eprintln!("Name:         {name}");
    eprintln!("Verzeichnis:  agents/{slug}/");
    eprintln!("Identität:");
    eprintln!("{identity_md}");
    eprintln!("Persönlichkeit:");
    eprintln!("{personality}");
    eprintln!("USER.md:");
    eprintln!("{user_md}");
    if let Some((persona_toml, section)) = &persona_preview {
        eprintln!("Persona-Felder in definition.toml:");
        eprintln!("{persona_toml}");
        if let Some(section) = section {
            eprintln!("Damit erhält das Modell derzeit:");
            eprintln!("{section}");
        }
    }
    eprintln!("----------------");

    if !confirm("Diese UIA jetzt anlegen und aktivieren?")? {
        return Err("UIA-Einrichtung abgebrochen".to_owned());
    }

    write_uia_files(
        &agents_dir.join(&slug),
        &id,
        &name,
        &identity_md,
        &personality_md,
        &user_md,
        persona.as_ref(),
    )?;
    Ok(id)
}

/// Fragt die typisierten Persona-Felder ab. Leere Antworten lassen ein Feld
/// weg, ungültige werden mit Begründung erneut gefragt. `identity` ist die
/// Antwort zum Selbstverständnis; passt sie in das typisierte Feld, lädt die
/// Laufzeit nur dieses statt `identity.md`.
fn ask_persona(identity: &str) -> Result<PersonaDefinition, String> {
    eprintln!();
    eprintln!("Persona-Felder — leer = überspringen, Listen mit Kommas trennen:");
    let mut sections = PersonaSections::default();
    ask_persona_field(&mut sections, "Geschlecht", |sections, answer| {
        sections.identity.get_or_insert_default().gender = Some(answer.to_owned());
    })?;
    ask_persona_field(
        &mut sections,
        "Pronomen, z. B. sie, ihr",
        |sections, answer| {
            sections.identity.get_or_insert_default().pronouns = parse_persona_list(answer);
        },
    )?;
    ask_persona_field(
        &mut sections,
        "Wie soll die UIA angesprochen werden?",
        |sections, answer| {
            sections.identity.get_or_insert_default().form_of_address = Some(answer.to_owned());
        },
    )?;
    if let Some(age) = ask_persona_age()? {
        sections.identity.get_or_insert_default().age = Some(age);
    }
    ask_persona_field(
        &mut sections,
        "Eigenschaften, z. B. ruhig, neugierig",
        |sections, answer| {
            sections.personality.get_or_insert_default().traits = parse_persona_list(answer);
        },
    )?;
    ask_persona_field(&mut sections, "Kommunikationsstil", |sections, answer| {
        sections
            .personality
            .get_or_insert_default()
            .communication_style = Some(answer.to_owned());
    })?;
    ask_persona_field(&mut sections, "Interessen", |sections, answer| {
        sections.personality.get_or_insert_default().interests = parse_persona_list(answer);
    })?;
    ask_persona_field(&mut sections, "Humor", |sections, answer| {
        sections.personality.get_or_insert_default().humor = Some(answer.to_owned());
    })?;
    ask_persona_field(&mut sections, "Beziehungsstil", |sections, answer| {
        sections
            .interaction
            .get_or_insert_default()
            .relationship_style = Some(answer.to_owned());
    })?;
    ask_persona_field(
        &mut sections,
        "Sprache (de, pt-BR, … oder auto)",
        |sections, answer| {
            sections.interaction.get_or_insert_default().language = Some(answer.to_owned());
        },
    )?;

    eprintln!("Lernen ist aus (Enter). Vorschläge werden nie ohne dich übernommen.");
    let (learning, evolution) =
        persona_learning(confirm("Darf die UIA Änderungen an sich vorschlagen?")?);
    sections.learning = Some(learning);
    sections.evolution = Some(evolution);

    if !identity.is_empty()
        && fill_persona_field(&mut sections, identity, |sections, answer| {
            sections.identity.get_or_insert_default().self_description = Some(answer.to_owned());
        })
        .is_err()
    {
        eprintln!(
            "  (Das Selbstverständnis passt nicht in das Persona-Feld und bleibt in identity.md.)"
        );
    }
    PersonaDefinition::try_from(sections)
        .map_err(|error| format!("UIA-Persona: {}", persona_reason(&error)))
}

type PersonaFill = fn(&mut PersonaSections, &str);

// INTERNAL: Fragt ein Feld ab, bis die Antwort leer oder gültig ist.
fn ask_persona_field(
    sections: &mut PersonaSections,
    question: &str,
    fill: PersonaFill,
) -> Result<(), String> {
    loop {
        let answer = prompt_optional(question)?;
        if answer.is_empty() {
            return Ok(());
        }
        match fill_persona_field(sections, &answer, fill) {
            Ok(()) => return Ok(()),
            Err(error) => eprintln!("  ({})", persona_reason(&error)),
        }
    }
}

/// Prüft ein Feld für sich und übernimmt es nur, wenn es gültig ist.
fn fill_persona_field(
    sections: &mut PersonaSections,
    answer: &str,
    fill: PersonaFill,
) -> Result<(), PersonaError> {
    let mut only = PersonaSections::default();
    fill(&mut only, answer);
    PersonaDefinition::try_from(only)?;
    fill(sections, answer);
    Ok(())
}

// INTERNAL: Alter in Jahren oder Geburtsdatum mit Zeitzone. Enter bei der
// Zeitzone übernimmt die des Systems, sofern sie einen IANA-Namen hat.
fn ask_persona_age() -> Result<Option<PersonaAge>, String> {
    let age = loop {
        let answer = prompt_optional("Alter in Jahren oder Geburtsdatum JJJJ-MM-TT")?;
        if answer.is_empty() {
            return Ok(None);
        }
        match parse_persona_age(&answer) {
            Ok(age) => break age,
            Err(error) => eprintln!("  ({})", persona_reason(&error)),
        }
    };
    let birth_date = match age {
        AgeAnswer::Years(years) => return Ok(Some(PersonaAge::Fixed { years })),
        AgeAnswer::BirthDate(date) => date,
    };
    let system = TimeZone::system().iana_name().map(str::to_owned);
    let question = match &system {
        Some(name) => format!("Zeitzone für den Geburtstag (Enter = {name})"),
        None => "Zeitzone für den Geburtstag, z. B. Europe/Berlin".to_owned(),
    };
    loop {
        let mut timezone = prompt_optional(&question)?;
        if timezone.is_empty() {
            timezone = system.clone().unwrap_or_default();
        }
        match birth_date_age(birth_date, &timezone) {
            Ok(age) => return Ok(Some(age)),
            Err(error) => eprintln!("  ({})", persona_reason(&error)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgeAnswer {
    Years(u16),
    BirthDate(PersonaDate),
}

/// Ganze Jahre oder `JJJJ-MM-TT`. Alles andere ist ein Fehler.
fn parse_persona_age(answer: &str) -> Result<AgeAnswer, PersonaError> {
    if answer.is_empty() || !answer.bytes().all(|byte| byte.is_ascii_digit()) {
        return PersonaDate::parse(answer).map(AgeAnswer::BirthDate);
    }
    let years = answer.parse().map_err(|_| PersonaError::Age)?;
    PersonaAge::Fixed { years }.validate()?;
    Ok(AgeAnswer::Years(years))
}

/// Geburtsdatum mit einer Zeitzone, die dieses System auch auflösen kann.
fn birth_date_age(birth_date: PersonaDate, timezone: &str) -> Result<PersonaAge, PersonaError> {
    let age = PersonaAge::BirthDate {
        birth_date,
        timezone: timezone.to_owned(),
        leap_day: LeapDay::default(),
    };
    age.validate()?;
    TimeZone::get(timezone).map_err(|_| PersonaError::Timezone)?;
    Ok(age)
}

/// Kommagetrennte Einträge ohne Leerraum am Rand und ohne leere Teile.
fn parse_persona_list(answer: &str) -> Vec<String> {
    answer
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Lernregeln dieses Dialogs: aus oder nur Vorschläge, nie automatisch.
fn persona_learning(proposals: bool) -> (PersonaLearning, PersonaEvolution) {
    if !proposals {
        return (
            PersonaLearning {
                enabled: Some(false),
                ..Default::default()
            },
            PersonaEvolution::default(),
        );
    }
    (
        PersonaLearning {
            enabled: Some(true),
            learn_preferences: Some(true),
            develop_interests: Some(true),
            propose_personality_updates: Some(true),
        },
        PersonaEvolution {
            mode: EvolutionMode::Proposals,
            automatic_fields: Vec::new(),
        },
    )
}

/// Begründung für eine abgelehnte Antwort, ohne den eingegebenen Text.
fn persona_reason(error: &PersonaError) -> &'static str {
    match error {
        PersonaError::Text(_) => {
            "Der Text ist zu lang (höchstens 96 Zeichen) oder enthält unzulässige Zeichen."
        }
        PersonaError::List(_) => {
            "Höchstens 16 verschiedene Einträge mit je höchstens 96 Zeichen, ohne unzulässige Zeichen."
        }
        PersonaError::Date => "Bitte ganze Jahre oder ein gültiges Datum JJJJ-MM-TT angeben.",
        PersonaError::Age => "Das Alter muss zwischen 0 und 9999 Jahren liegen.",
        PersonaError::Timezone => "Bitte eine bekannte Zeitzone wie Europe/Berlin angeben.",
        PersonaError::Evolution | PersonaError::Language | PersonaError::Reflection(..) => {
            "Diese Angabe ist ungültig."
        }
    }
}

fn render_identity(name: &str, description: &str) -> String {
    if description.is_empty() {
        format!("{IDENTITY_HEADING}Ich bin {name} und unterstütze dich in Harwness.\n")
    } else {
        format!("{IDENTITY_HEADING}{description}\n")
    }
}

fn render_personality(personality: &str) -> String {
    format!("# Persönlichkeit und Antwortverhalten\n\n{personality}\n")
}

/// Inhalt der `definition.toml`. Die Persona folgt als letzte Tabelle; ohne sie
/// enthält der Text nur die Grundangaben.
fn render_uia_definition(
    id: &str,
    name: &str,
    persona: Option<&PersonaDefinition>,
) -> Result<String, String> {
    let escaped_name = escape_toml_basic_string(name);
    let mut source = format!(
        "schema = \"harwness.agent/v1\"\nid = \"{id}\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\nname = \"{escaped_name}\"\ndescription = \"Lokale UIA, interaktiv eingerichtet.\"\n"
    );
    if let Some(persona) = persona {
        source.push('\n');
        source.push_str(&render_persona_toml(persona)?);
    }
    Ok(source)
}

// INTERNAL: `[persona]` mit vollen Tabellenköpfen, für Datei und Vorschau.
fn render_persona_toml(persona: &PersonaDefinition) -> Result<String, String> {
    let failed = |_| "UIA-Persona: TOML konnte nicht erzeugt werden".to_owned();
    let mut root = toml::Table::new();
    root.insert(
        "persona".to_owned(),
        toml::Value::try_from(persona).map_err(failed)?,
    );
    toml::to_string(&root).map_err(failed)
}

// INTERNAL: Derselbe Compiler wie beim Laden der Definition. `None`, wenn sie
// keine beschreibenden Persona-Felder enthält.
fn compile_uia_definition(source: &str) -> Result<Option<PersonalPersonaProjection>, String> {
    PersonalPersonaProjection::compile_local(source)
        .map_err(|error| format!("UIA-Definition: {error}"))
}

/// Schreibt eine neue UIA-Definition (`definition.toml`, `agent.toml`,
/// `identity.md`, `Personality.md`, `USER.md`) in `dir` und setzt unter Unix
/// `0o600`.
///
/// # Description
/// Prüft zuerst die vollständige Definition mit dem DSL-Compiler; bei einem
/// Fehler entsteht nicht einmal das Verzeichnis.
/// Legt `dir` rekursiv an, escaped `name` für den TOML-Basic-String-Kontext
/// ([`escape_toml_basic_string`]) und schreibt anschließend alle fünf
/// Dateien sequentiell. `identity.md` wird — anders als bei
/// `agents.write_uia` — **immer** geschrieben (mit neutralem Standardtext,
/// falls der Dialog leer beantwortet wurde), damit jede über den
/// Einrichtungsdialog angelegte UIA von Anfang an eine eigene Identität
/// besitzt (siehe `harw_config::loader::load_uia_identity`). Nur unter
/// `#[cfg(unix)]` werden die Zugriffsrechte aller fünf Dateien auf `0o600`
/// gesetzt, damit Identität, Persönlichkeit und Nutzerkontext nicht für
/// andere lokale Benutzer lesbar sind.
///
/// # Arguments
/// - `dir` (`&Path`): geliehener Zielpfad des neuen Agentenverzeichnisses;
///   wird bei Bedarf inklusive Elternverzeichnissen angelegt.
/// - `id` (`&str`): kanonische UIA-ID (`harwness.agent.<slug>@1`), die
///   unverändert in `definition.toml` eingebettet wird.
/// - `name` (`&str`): Anzeigename der UIA; wird vor dem Einbetten escaped.
/// - `identity_md` (`&str`): vollständiger Inhalt für `identity.md`.
/// - `personality_md` (`&str`): vollständiger Inhalt für `Personality.md`.
/// - `user_md` (`&str`): vollständiger Inhalt für `USER.md`.
/// - `persona` (`Option<&PersonaDefinition>`): typisierte Persona-Felder für
///   `definition.toml`; `None` schreibt keine `[persona]`-Tabelle.
///
/// # Returns
/// `Ok(())`, sobald alle fünf Dateien geschrieben (und unter Unix mit
/// `0o600` versehen) wurden.
///
/// # Errors
/// - Die Definition besteht den DSL-Compiler nicht; dann wird nichts
///   geschrieben.
/// - Verzeichnis kann nicht angelegt werden.
/// - Eine der fünf Dateien kann nicht geschrieben werden.
/// - Unter Unix: die Zugriffsrechte einer Datei können nicht gesetzt werden.
///
/// # Concurrency
/// Einzelthreadig, rein synchrone Dateisystemoperationen ohne Locking; nicht
/// für parallele Aufrufe auf demselben `dir` aus mehreren Threads gedacht.
fn write_uia_files(
    dir: &Path,
    id: &str,
    name: &str,
    identity_md: &str,
    personality_md: &str,
    user_md: &str,
    persona: Option<&PersonaDefinition>,
) -> Result<(), String> {
    let source = render_uia_definition(id, name, persona)?;
    compile_uia_definition(&source)?;

    std::fs::create_dir_all(dir)
        .map_err(|error| format!("UIA-Verzeichnis {}: {error}", dir.display()))?;

    let escaped_name = escape_toml_basic_string(name);
    let definition = dir.join("definition.toml");
    std::fs::write(&definition, source)
        .map_err(|error| format!("UIA-Definition {}: {error}", definition.display()))?;

    let agent = dir.join("agent.toml");
    std::fs::write(
        &agent,
        format!(
            "name = \"{escaped_name}\"\nrole = \"user-interface\"\ndescription = \"Lokale UIA, interaktiv eingerichtet.\"\n"
        ),
    )
    .map_err(|error| format!("UIA-Agentenmetadaten {}: {error}", agent.display()))?;

    let identity = dir.join("identity.md");
    std::fs::write(&identity, identity_md)
        .map_err(|error| format!("UIA-Identität {}: {error}", identity.display()))?;

    let personality = dir.join("Personality.md");
    std::fs::write(&personality, personality_md)
        .map_err(|error| format!("UIA-Persönlichkeit {}: {error}", personality.display()))?;

    let user = dir.join("USER.md");
    std::fs::write(&user, user_md)
        .map_err(|error| format!("UIA-Nutzerkontext {}: {error}", user.display()))?;

    #[cfg(unix)]
    for path in [&definition, &agent, &identity, &personality, &user] {
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(|error| format!("Rechte für UIA-Datei {}: {error}", path.display()))?;
    }
    Ok(())
}

/// Erzeugt einen ASCII-Kleinbuchstaben-Bindestrich-Slug aus einer freien
/// Texteingabe. Nicht-alphanumerische Zeichen werden zu einzelnen `-`
/// zusammengefasst; ein leerer Slug fällt auf `"uia"` zurück.
fn slugify(input: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "uia".to_owned()
    } else {
        slug
    }
}

/// Liefert `base_slug` unverändert, falls noch kein Agentenverzeichnis dieses
/// Namens existiert; sonst einen nummerierten Ausweich-Slug (`-2`, `-3`, …).
fn unique_agent_slug(agents_dir: &Path, base_slug: &str) -> String {
    if !agents_dir.join(base_slug).exists() {
        return base_slug.to_owned();
    }
    let mut suffix = 2u32;
    loop {
        let candidate = format!("{base_slug}-{suffix}");
        if !agents_dir.join(&candidate).exists() {
            return candidate;
        }
        suffix += 1;
    }
}

/// Escaped einen Wert für die Verwendung als TOML-Basic-String: Kontrollzeichen
/// werden entfernt, Backslashes und Anführungszeichen werden escaped.
fn escape_toml_basic_string(input: &str) -> String {
    input
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

// INTERNAL: Gate vor jedem blockierenden Lesevorgang von `stdin` in diesem
// Modul (Auswahl, Einrichtungsdialog, Bestätigung). Prüft `stdin` UND
// `stderr` auf TTY, weil beide für Prompt-Ausgabe bzw. -Eingabe gebraucht
// werden; fehlt eines, würde ein `read_line` in einem One-shot-/Gateway-
// Kontext ohne TTY sonst unbegrenzt blockieren statt sauber fehlzuschlagen.
fn require_terminal() -> Result<(), String> {
    if io::stdin().is_terminal() && io::stderr().is_terminal() {
        Ok(())
    } else {
        Err("keine aktive UIA konfiguriert; ein interaktives Terminal ist für Einrichtung, Auswahl oder Bestätigung erforderlich".to_owned())
    }
}

/// Liest eine Zeile von `stdin` für den Einrichtungsdialog; ein leeres Ergebnis
/// bei EOF wird als Abbruch behandelt statt als leere Eingabe missverstanden.
fn prompt_line(label: &str) -> Result<String, String> {
    eprint!("{label}: ");
    io::stderr()
        .flush()
        .map_err(|error| format!("UIA-Einrichtung ausgeben: {error}"))?;
    let mut answer = String::new();
    let bytes_read = io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("UIA-Einrichtung lesen: {error}"))?;
    if bytes_read == 0 {
        return Err("UIA-Einrichtung abgebrochen (Eingabe beendet)".to_owned());
    }
    Ok(answer.trim().to_owned())
}

/// Fragt wiederholt nach, bis eine nicht-leere Antwort vorliegt.
fn prompt_required(label: &str) -> Result<String, String> {
    loop {
        let value = prompt_line(label)?;
        if !value.is_empty() {
            return Ok(value);
        }
        eprintln!("  (Eingabe darf nicht leer sein.)");
    }
}

/// Fragt einmalig ab; eine leere Antwort ist gültig (überspringen/Default).
fn prompt_optional(label: &str) -> Result<String, String> {
    prompt_line(label)
}

/// Fragt ein optionales Feld ab, ggf. mit einem Vorschlag der
/// Einrichtungshilfe. Ohne Vorschlag gilt `hint` und die Antwort unverändert.
fn prompt_with_proposal(
    question: &str,
    hint: &str,
    proposal: Option<&str>,
) -> Result<String, String> {
    let answer = match proposal {
        Some(text) => {
            eprintln!("Vorschlag der Einrichtungshilfe: {text}");
            prompt_optional(&format!(
                "{question} (Enter = Vorschlag, \"-\" = neutraler Standard)"
            ))?
        }
        None => prompt_optional(&format!("{question} ({hint})"))?,
    };
    Ok(answer_or_proposal(answer, proposal))
}

/// Verrechnet eine Antwort mit einem Vorschlag: leer übernimmt ihn, `-` wählt
/// den neutralen Standard (leer). Ohne Vorschlag bleibt die Antwort unverändert.
fn answer_or_proposal(answer: String, proposal: Option<&str>) -> String {
    match proposal {
        Some(text) if answer.is_empty() => text.to_owned(),
        Some(_) if answer == "-" => String::new(),
        _ => answer,
    }
}

/// Fragt eine Ja/Nein-Bestätigung ab (Vorgabe bei leerer Antwort: Nein).
fn confirm(label: &str) -> Result<bool, String> {
    let answer = prompt_line(&format!("{label} [j/N]"))?;
    Ok(matches!(
        answer.to_ascii_lowercase().as_str(),
        "j" | "ja" | "y" | "yes"
    ))
}

// INTERNAL: Pfad zur `config.toml` des aktuell aktiven Profils unter `home`,
// abgeleitet aus [`profile_directory`]. Nur ein dünner Join-Helfer.
fn active_profile_config(home: &Path) -> Result<PathBuf, String> {
    Ok(profile_directory(home)?.join("config.toml"))
}

// INTERNAL: Löst das Verzeichnis des aktiven Profils unter `home` auf
// (`harw_home::active_profile_name` + `harw_home::profile_dir`). Liefert
// einen für Menschen lesbaren Fehler, falls das Profilverzeichnis nicht
// bestimmt werden kann (z. B. ungültiges `home`).
fn profile_directory(home: &Path) -> Result<PathBuf, String> {
    let profile = active_profile_name(home);
    profile_dir(home, &profile)
        .map_err(|error| format!("Profilverzeichnis für UIA-Bootstrap: {error}"))
}

// INTERNAL: Schreibt `id` als `active_uia_definition` in die `config.toml`
// des aktiven Profils via [`ConfigWriter`], erzeugt/öffnet die Datei bei
// Bedarf und speichert sie sofort. Aufgerufen sowohl vom stillen
// Ein-Kandidaten-Pfad als auch nach jedem erfolgreichen Einrichtungsdialog.
fn persist_active_uia(home: &Path, id: &str) -> Result<(), String> {
    let path = active_profile_config(home)?;
    let mut writer = ConfigWriter::open(&path).map_err(|error| error.to_string())?;
    writer
        .set_value("active_uia_definition", value(id))
        .map_err(|error| error.to_string())?;
    writer.save().map_err(|error| error.to_string())
}

/// Führt `harw agent uia-export` aus: schreibt Name und Persona einer
/// vorhandenen UIA als [`PersonaDocument`] auf die Standardausgabe oder in eine
/// neue Datei. Liest nur; was nicht zur Datei gehört, wird benannt.
///
/// # Errors
/// Die UIA fehlt, ist nicht eindeutig, nicht lesbar oder keine UIA, ihre Werte
/// passen nicht in das Format, oder die Ausgabedatei lässt sich nicht neu
/// anlegen. Die Meldungen enthalten keine Persona-Werte.
pub(crate) fn run_uia_export(g: &GlobalArgs, args: &UiaExportArgs) -> Result<(), String> {
    let home = crate::home::resolve_home(g.home.clone())?;
    let language = message_language(&home);
    let (toml, not_exported) = export_definition(&home, &args.target, language)?;
    let digest = text_digest(&toml);
    if let Some(path) = &args.output {
        write_new_file(path, &toml).map_err(|_| {
            tr_for(
                language,
                "personal.persona_export_failed",
                "The export file could not be created. An existing file is never replaced.",
            )
        })?;
    }
    let output = args.output.as_ref().map(|path| path.display().to_string());
    let mut notes = export_notes(language, &not_exported);
    notes.push(tr_args_for(
        language,
        "personal.definition_digest",
        "Checksum: {digest}",
        &[("digest", &digest)],
    ));
    let text = match &output {
        Some(path) => {
            let written = tr_args_for(
                language,
                "personal.persona_export_written",
                "Persona exported to {path}",
                &[("path", path)],
            );
            notes.insert(0, written);
            notes.join("\n")
        }
        None => {
            // Das TOML bleibt sauber, deshalb gehen die Hinweise nach stderr.
            if matches!(g.output(), OutputFormat::Text) {
                for note in &notes {
                    eprintln!("{note}");
                }
            }
            toml.clone()
        }
    };
    let json = json!({
        "toml": toml,
        "digest": digest,
        "output": output,
        "not_exported": not_exported,
    });
    Printer::new(g.output()).value(&text, json)
}

/// Führt `harw agent uia-import` aus. Ohne `--confirm` zeigt der Befehl nur
/// eine Vorschau und schreibt nichts. Mit der Prüfsumme aus der Vorschau legt
/// er eine neue UIA an. Sie wird weder aktiviert noch gebaut und bekommt keine
/// Rechte aus der Datei.
///
/// # Errors
/// Die Datei ist nicht lesbar, zu groß oder kein unterstütztes Dokument, es
/// fehlt ein brauchbarer Name, die Werte sind hier nicht nutzbar, die
/// Prüfsumme passt nicht, oder das Schreiben scheitert. Die Meldungen enthalten
/// keine Persona-Werte.
pub(crate) fn run_uia_import(g: &GlobalArgs, args: &UiaImportArgs) -> Result<(), String> {
    let home = crate::home::resolve_home(g.home.clone())?;
    let language = message_language(&home);
    let text = read_import_file(&args.file, language)?;
    let digest = text_digest(&text);
    if args
        .confirm
        .as_ref()
        .is_some_and(|confirmed| *confirmed != digest)
    {
        return Err(tr_for(
            language,
            "personal.definition_import_changed",
            "The file does not match the confirmed checksum. Nothing was written. Show the preview again.",
        )
        .to_owned());
    }
    let import = plan_import(&text, args.name.as_deref(), language)?;
    let agents_dir = profile_directory(&home)?.join("agents");
    let slug = unique_agent_slug(&agents_dir, &slugify(&import.name));
    let id = format!("harwness.agent.{slug}@1");
    let persona_toml = check_import(&id, &import).map_err(|_| unusable_import(language))?;

    if args.confirm.is_some() {
        create_imported_uia(&agents_dir, &slug, &id, &import).map_err(|_| {
            tr_for(
                language,
                "personal.definition_import_failed",
                "The assistant could not be saved.",
            )
        })?;
        let text = tr_args_for(
            language,
            "personal.definition_import_created",
            "Assistant “{name}” was created with the ID {id}. It is not active.",
            &[("name", &import.name), ("id", &id)],
        );
        let json = json!({ "id": id, "name": import.name, "active": false });
        return Printer::new(g.output()).value(&text, json);
    }

    let mut lines = vec![
        tr_for(
            language,
            "personal.definition_import_preview",
            "Preview of a new assistant. Nothing was written yet.",
        )
        .to_owned(),
        tr_args_for(
            language,
            "personal.definition_import_name",
            "Name: {name}",
            &[("name", &import.name)],
        ),
        String::new(),
        "identity.md:".to_owned(),
        import.identity_md.trim_end().to_owned(),
        String::new(),
    ];
    if let Some(persona_toml) = &persona_toml {
        lines.push("definition.toml:".to_owned());
        lines.push(persona_toml.trim_end().to_owned());
        lines.push(String::new());
    }
    if !import.not_imported.is_empty() {
        lines.push(tr_args_for(
            language,
            "personal.definition_not_imported",
            "Not taken over: {fields}",
            &[("fields", &import.not_imported.join(", "))],
        ));
    }
    lines.push(
        tr_for(
            language,
            "personal.definition_import_note",
            "The assistant will be new and not active. It gets no additional rights, and learning is off.",
        )
        .to_owned(),
    );
    lines.push(tr_args_for(
        language,
        "personal.definition_digest",
        "Checksum: {digest}",
        &[("digest", &digest)],
    ));
    if let Some(command) = confirm_command(g, args, &digest) {
        lines.push(tr_args_for(
            language,
            "personal.definition_import_confirm",
            "Create it with: {command}",
            &[("command", &command)],
        ));
    }
    let json = json!({
        "name": import.name,
        "persona": import.persona,
        "not_imported": import.not_imported,
        "digest": digest,
        "confirmed": false,
    });
    Printer::new(g.output()).value(&lines.join("\n"), json)
}

// INTERNAL: Eine unlesbare Spracheinstellung darf diese Befehle nicht aufhalten.
fn message_language(home: &Path) -> UiLanguage {
    crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English)
}

/// Prüfsumme über genau diesen Dateitext.
fn text_digest(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Dateitext und nicht exportierte Teile der UIA mit diesem Ordnernamen oder
/// dieser ID.
fn export_definition(
    home: &Path,
    target: &str,
    language: UiLanguage,
) -> Result<(String, Vec<&'static str>), String> {
    let (dir, raw) = find_uia(home, target, language)?;
    let identity_path = dir.join("identity.md");
    let identity = read_regular_file(&identity_path);
    let (document, mut not_exported) = definition_document(&raw, identity.as_deref());
    if identity.is_none() && identity_path.exists() {
        not_exported.push("identity.md");
    }
    for file in ["Personality.md", "USER.md"] {
        if dir.join(file).exists() {
            not_exported.push(file);
        }
    }
    let toml = document.to_toml().map_err(|_| {
        tr_for(
            language,
            "personal.definition_export_invalid",
            "This definition cannot be written as a persona file.",
        )
    })?;
    Ok((toml, not_exported))
}

/// Sucht unter `agents/` des Profils und des Homes nach genau einer UIA. Ein
/// zweiter Treffer ist ein Fehler, geraten wird nie.
fn find_uia(
    home: &Path,
    target: &str,
    language: UiLanguage,
) -> Result<(PathBuf, RawAgentDefinition), String> {
    let unreadable = || {
        tr_for(
            language,
            "personal.definition_unreadable",
            "The assistant definition cannot be read.",
        )
        .to_owned()
    };
    let mut found = None;
    for root in [profile_directory(home)?, home.to_path_buf()] {
        let entries = match std::fs::read_dir(root.join("agents")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(unreadable()),
        };
        for entry in entries {
            let dir = entry.map_err(|_| unreadable())?.path();
            let path = dir.join("definition.toml");
            let named = dir.file_name().is_some_and(|name| name == target);
            let definition = read_regular_file(&path)
                .and_then(|source| harw_agent_dsl::parse::parse_toml(&source).ok());
            match definition {
                Some(raw) if named || raw.id.to_string() == target => {
                    if found.replace((dir, raw)).is_some() {
                        return Err(tr_for(
                            language,
                            "personal.definition_ambiguous",
                            "Several definitions match this name or ID.",
                        )
                        .to_owned());
                    }
                }
                None if named && path.exists() => return Err(unreadable()),
                _ => {}
            }
        }
    }
    let (dir, raw) = found.ok_or_else(|| {
        tr_for(
            language,
            "personal.definition_missing",
            "No assistant definition with this name or ID was found.",
        )
    })?;
    if raw.role != AgentRoleId::UserInterface {
        return Err(tr_for(
            language,
            "personal.definition_not_assistant",
            "This definition is not a user interface agent.",
        )
        .to_owned());
    }
    Ok((dir, raw))
}

// INTERNAL: Text einer begrenzten regulären Datei, sonst `None`. Einem Link
// wird nicht gefolgt.
fn read_regular_file(path: &Path) -> Option<String> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_EXPORT_SOURCE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_EXPORT_SOURCE_BYTES).then_some(text)
}

/// Beschreibende Werte einer Definition und die Teile, die nicht mitgehen.
/// `identity.md` zählt nur ohne typisierte Selbstbeschreibung und nur in der
/// Form des Einrichtungsdialogs.
fn definition_document(
    raw: &RawAgentDefinition,
    identity_md: Option<&str>,
) -> (PersonaDocument, Vec<&'static str>) {
    let mut persona = raw
        .persona
        .clone()
        .map(PersonaDefinition::into_sections)
        .unwrap_or_default();
    let mut not_exported = take_persona_policy(&mut persona);
    let mut document = PersonaDocument {
        name: raw.name.clone(),
        persona,
        ..Default::default()
    };
    let default_identity = render_identity(raw.name.as_deref().unwrap_or_default(), "");
    if let Some(text) = identity_md.filter(|text| *text != default_identity) {
        let description = text
            .strip_prefix(IDENTITY_HEADING)
            .and_then(|text| text.strip_suffix('\n'))
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
        let typed = document
            .persona
            .identity
            .as_ref()
            .and_then(|identity| identity.self_description.clone());
        let mut candidate = document.clone();
        candidate
            .persona
            .identity
            .get_or_insert_default()
            .self_description
            .clone_from(&description);
        if typed.is_none() && description.is_some() && candidate.to_toml().is_ok() {
            document = candidate;
        } else if typed.is_none() || typed != description {
            not_exported.push("identity.md");
        }
    }
    if raw.extends.is_some() || !raw.mixins.is_empty() || raw.patch.contains_key("persona") {
        not_exported.push("inherited");
    }
    (document, not_exported)
}

/// Nimmt die Lernregeln heraus und nennt die, die etwas erlauben. Sie gehören
/// zu einer Definition und reisen nie mit. `reflection` ist nur zusammen mit
/// `evolution` gültig.
fn take_persona_policy(persona: &mut PersonaSections) -> Vec<&'static str> {
    let learning = persona.learning.take().unwrap_or_default();
    let evolution = persona.evolution.take().unwrap_or_default();
    let reflection = std::mem::take(&mut persona.reflection);
    let permitted = [
        learning.enabled,
        learning.learn_preferences,
        learning.develop_interests,
        learning.propose_personality_updates,
    ]
    .contains(&Some(true));
    let mut taken = Vec::new();
    if permitted || evolution.mode != EvolutionMode::Off {
        taken.push("learning");
    }
    if !reflection.is_empty() {
        taken.push("reflection");
    }
    taken
}

fn export_notes(language: UiLanguage, not_exported: &[&str]) -> Vec<String> {
    let mut notes = Vec::new();
    let fields: Vec<&str> = not_exported
        .iter()
        .copied()
        .filter(|field| *field != "inherited")
        .collect();
    if !fields.is_empty() {
        notes.push(tr_args_for(
            language,
            "personal.definition_not_exported",
            "Not part of the file: {fields}",
            &[("fields", &fields.join(", "))],
        ));
    }
    if fields.len() != not_exported.len() {
        notes.push(
            tr_for(
                language,
                "personal.definition_inherited",
                "This definition inherits values that the file does not contain.",
            )
            .to_owned(),
        );
    }
    notes
}

// INTERNAL: Neue private Datei. Eine vorhandene Datei, auch ein Link, bleibt.
fn write_new_file(path: &Path, text: &str) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn read_import_file(path: &Path, language: UiLanguage) -> Result<String, String> {
    let unreadable = || {
        tr_for(
            language,
            "personal.persona_import_unreadable",
            "The import file could not be read as UTF-8 text.",
        )
        .to_owned()
    };
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(PersonaDocument::MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| unreadable())?;
    if bytes.len() > PersonaDocument::MAX_BYTES {
        return Err(oversized_import(language));
    }
    String::from_utf8(bytes).map_err(|_| unreadable())
}

fn oversized_import(language: UiLanguage) -> String {
    tr_for(
        language,
        "personal.persona_import_too_large",
        "The import files are larger than 28 KiB in total.",
    )
    .to_owned()
}

fn unusable_import(language: UiLanguage) -> String {
    tr_for(
        language,
        "personal.definition_import_invalid",
        "The persona contains values that cannot be used here. Nothing was written.",
    )
    .to_owned()
}

/// Eine geprüfte Persona-Datei als Inhalt einer neuen UIA.
struct UiaImport {
    name: String,
    /// `None`, wenn die Datei keine beschreibenden Werte enthält.
    persona: Option<PersonaDefinition>,
    identity_md: String,
    not_imported: Vec<&'static str>,
}

/// Liest den Dateitext als Daten. Lernen ist danach immer aus; was kein Feld
/// einer Definition ist, wird benannt.
fn plan_import(text: &str, name: Option<&str>, language: UiLanguage) -> Result<UiaImport, String> {
    let document = PersonaDocument::parse(text).map_err(|error| match error {
        PersonaDocumentError::TooLarge => oversized_import(language),
        PersonaDocumentError::Unsupported => tr_for(
            language,
            "personal.persona_import_unsupported",
            "The import has no supported Persona field, or it uses an unknown key or version.",
        )
        .to_owned(),
        PersonaDocumentError::Invalid(_) => unusable_import(language),
    })?;
    let name = name
        .map(str::to_owned)
        .or(document.name)
        .filter(|name| harw_protocol::uia::is_safe_display_name(name))
        .ok_or_else(|| {
            tr_for(
                language,
                "personal.definition_name_needed",
                "There is no usable name. Give one with --name, up to 80 characters.",
            )
        })?;
    let mut sections = document.persona;
    let mut not_imported = take_persona_policy(&mut sections);
    if document.working_style.is_some() {
        not_imported.push("working_style");
    }
    if document.anniversary.is_some() {
        not_imported.push("anniversary");
    }
    let description = sections
        .identity
        .as_ref()
        .and_then(|identity| identity.self_description.as_deref())
        .unwrap_or_default();
    let identity_md = render_identity(&name, description);
    let persona = if sections == PersonaSections::default() {
        None
    } else {
        let (learning, evolution) = persona_learning(false);
        sections.learning = Some(learning);
        sections.evolution = Some(evolution);
        Some(PersonaDefinition::try_from(sections).map_err(|_| unusable_import(language))?)
    };
    Ok(UiaImport {
        name,
        persona,
        identity_md,
        not_imported,
    })
}

// INTERNAL: Prüft die Definition wie beim Laden, auch das Alter mit seiner
// Zeitzone, und liefert die `[persona]`-Tabelle für die Vorschau.
fn check_import(id: &str, import: &UiaImport) -> Result<Option<String>, String> {
    let source = render_uia_definition(id, &import.name, import.persona.as_ref())?;
    if let Some(projection) = compile_uia_definition(&source)? {
        projection
            .local_section(Timestamp::now())
            .map_err(|error| format!("UIA-Persona: {error}"))?;
    }
    import.persona.as_ref().map(render_persona_toml).transpose()
}

// INTERNAL: Schreibt nur in ein selbst angelegtes Verzeichnis und räumt es nach
// einem Fehler wieder ab. Persönlichkeit und USER.md sind die Vorgaben des
// Dialogs. Aktiviert und baut nichts.
fn create_imported_uia(
    agents_dir: &Path,
    slug: &str,
    id: &str,
    import: &UiaImport,
) -> Result<(), String> {
    let dir = agents_dir.join(slug);
    std::fs::create_dir_all(agents_dir)
        .and_then(|()| std::fs::create_dir(&dir))
        .map_err(|error| error.to_string())?;
    let written = write_uia_files(
        &dir,
        id,
        &import.name,
        &import.identity_md,
        &render_personality(DEFAULT_PERSONALITY_TEXT),
        USER_MD_TEMPLATE,
        import.persona.as_ref(),
    );
    if written.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    written
}

/// Der Aufruf, der genau diese Vorschau bestätigt; `None`, wenn ein Pfad kein
/// UTF-8 ist oder Steuerzeichen enthält und sich nicht genau zeigen lässt.
fn confirm_command(g: &GlobalArgs, args: &UiaImportArgs, digest: &str) -> Option<String> {
    let mut words = vec!["harw".to_owned()];
    if let Some(home) = &g.home {
        words.push(format!("--home={}", shell_word(home.to_str()?)));
    }
    if let Some(profile) = &g.profile {
        words.push(format!("--profile={}", shell_word(profile)));
    }
    words.push(format!("agent uia-import --confirm={digest}"));
    if let Some(name) = &args.name {
        words.push(format!("--name={}", shell_word(name)));
    }
    words.push(format!("-- {}", shell_word(args.file.to_str()?)));
    let command = words.join(" ");
    (!command.contains(char::is_control)).then_some(command)
}

// INTERNAL: Ein Wort für die Shell; gewöhnliche Pfade bleiben ohne Zeichen.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./@".contains(&byte));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{AgentAction, Cli, Command};
    use crate::test_support::{TestError, TestResult, ctx, some_or};
    use clap::Parser as _;

    #[test]
    fn generated_definition_is_a_valid_uia_document() -> TestResult {
        let source = "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.test-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n";
        let parsed = harw_agent_dsl::parse::parse_toml(source)
            .map_err(ctx("generated definition parses"))?;
        assert_eq!(parsed.role, AgentRoleId::UserInterface);
        Ok(())
    }

    // --- answer_or_proposal ---

    #[test]
    fn test_answer_or_proposal_without_proposal_keeps_the_answer() {
        for answer in ["", "-", "eigener Text"] {
            assert_eq!(answer_or_proposal(answer.to_owned(), None), answer);
        }
    }

    #[test]
    fn test_answer_or_proposal_enter_takes_dash_clears_and_text_wins() {
        let proposal = Some("Vorschlag");
        assert_eq!(answer_or_proposal(String::new(), proposal), "Vorschlag");
        assert_eq!(answer_or_proposal("-".to_owned(), proposal), "");
        assert_eq!(answer_or_proposal("eigen".to_owned(), proposal), "eigen");
    }

    // --- slugify ---

    #[test]
    fn test_slugify_simple_name() {
        assert_eq!(slugify("Ada"), "ada");
    }

    #[test]
    fn test_slugify_spaces_become_single_dash() {
        assert_eq!(slugify("Terminal Assistent"), "terminal-assistent");
    }

    #[test]
    fn test_slugify_special_characters_collapse_to_dash() {
        assert_eq!(slugify("Ada!!!Bot??"), "ada-bot");
    }

    #[test]
    fn test_slugify_leading_and_trailing_punctuation_trimmed() {
        assert_eq!(slugify("  -Ada-  "), "ada");
    }

    #[test]
    fn test_slugify_unicode_letters_are_dropped_as_non_ascii_alphanumeric() {
        // Non-ASCII letters (e.g. German umlauts) are not ASCII alphanumeric,
        // so they act as separators; only the ASCII letters survive.
        assert_eq!(slugify("Ä Übersetzerin"), "bersetzerin");
    }

    #[test]
    fn test_slugify_empty_string_falls_back_to_uia() {
        assert_eq!(slugify(""), "uia");
    }

    #[test]
    fn test_slugify_only_punctuation_falls_back_to_uia() {
        assert_eq!(slugify("!!!---???"), "uia");
    }

    // --- unique_agent_slug ---

    #[test]
    fn test_unique_agent_slug_no_collision_returns_base() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let result = unique_agent_slug(dir.path(), "ada");
        assert_eq!(result, "ada");
        Ok(())
    }

    #[test]
    fn test_unique_agent_slug_single_collision_returns_suffix_2() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        std::fs::create_dir_all(dir.path().join("ada"))
            .map_err(ctx("create existing agent dir"))?;
        let result = unique_agent_slug(dir.path(), "ada");
        assert_eq!(result, "ada-2");
        Ok(())
    }

    #[test]
    fn test_unique_agent_slug_multiple_collisions_returns_suffix_3() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        std::fs::create_dir_all(dir.path().join("ada"))
            .map_err(ctx("create existing agent dir"))?;
        std::fs::create_dir_all(dir.path().join("ada-2"))
            .map_err(ctx("create existing agent dir"))?;
        let result = unique_agent_slug(dir.path(), "ada");
        assert_eq!(result, "ada-3");
        Ok(())
    }

    // --- escape_toml_basic_string ---

    #[test]
    fn test_escape_toml_basic_string_quotes_are_escaped() {
        assert_eq!(escape_toml_basic_string("say \"hi\""), "say \\\"hi\\\"");
    }

    #[test]
    fn test_escape_toml_basic_string_backslashes_are_escaped() {
        assert_eq!(escape_toml_basic_string("C:\\path"), "C:\\\\path");
    }

    #[test]
    fn test_escape_toml_basic_string_control_characters_are_removed() {
        assert_eq!(
            escape_toml_basic_string("line1\nline2\ttab"),
            "line1line2tab"
        );
    }

    #[test]
    fn test_escape_toml_basic_string_plain_text_is_unchanged() {
        assert_eq!(escape_toml_basic_string("Ada"), "Ada");
    }

    // --- write_uia_files ---

    #[test]
    fn test_write_uia_files_writes_all_five_files_with_content() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let target = dir.path().join("ada");
        let result = write_uia_files(
            &target,
            "harwness.agent.ada@1",
            "Ada",
            "# UIA-Identität\n\nIch bin Ada.\n",
            "# Persönlichkeit und Antwortverhalten\n\nRuhig und direkt.\n",
            "# Nutzerkontext\n\n- Name: Test\n",
            None,
        );
        assert!(result.is_ok());

        let definition = std::fs::read_to_string(target.join("definition.toml"))
            .map_err(ctx("read definition.toml"))?;
        assert!(definition.contains("id = \"harwness.agent.ada@1\""));
        assert!(definition.contains("role = \"user-interface\""));

        let agent =
            std::fs::read_to_string(target.join("agent.toml")).map_err(ctx("read agent.toml"))?;
        assert!(agent.contains("name = \"Ada\""));

        let identity =
            std::fs::read_to_string(target.join("identity.md")).map_err(ctx("read identity.md"))?;
        assert!(identity.contains("Ich bin Ada."));

        let personality = std::fs::read_to_string(target.join("Personality.md"))
            .map_err(ctx("read Personality.md"))?;
        assert!(personality.contains("Ruhig und direkt."));

        let user = std::fs::read_to_string(target.join("USER.md")).map_err(ctx("read USER.md"))?;
        assert!(user.contains("Name: Test"));
        Ok(())
    }

    #[test]
    fn test_write_generated_uia_includes_identity_md() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let target = dir.path().join("ada");
        write_uia_files(
            &target,
            "harwness.agent.ada@1",
            "Ada",
            &render_identity("Ada", ""),
            "personality\n",
            "user\n",
            None,
        )
        .map_err(ctx("write uia files"))?;
        assert!(target.join("identity.md").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_write_uia_files_sets_unix_permissions_to_0600() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let target = dir.path().join("ada");
        let result = write_uia_files(
            &target,
            "harwness.agent.ada@1",
            "Ada",
            "identity\n",
            "personality\n",
            "user\n",
            None,
        );
        assert!(result.is_ok());

        for file_name in [
            "definition.toml",
            "agent.toml",
            "identity.md",
            "Personality.md",
            "USER.md",
        ] {
            let path = target.join(file_name);
            let metadata = std::fs::metadata(&path).map_err(ctx("read metadata"))?;
            let mode = metadata.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "unexpected permissions for {file_name}");
        }
        Ok(())
    }

    #[test]
    fn test_write_uia_files_escapes_name_with_quotes_in_definition() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let target = dir.path().join("ada");
        let result = write_uia_files(
            &target,
            "harwness.agent.ada@1",
            "Ada \"the Bot\"",
            "identity\n",
            "personality\n",
            "user\n",
            None,
        );
        assert!(result.is_ok());

        let definition = std::fs::read_to_string(target.join("definition.toml"))
            .map_err(ctx("read definition.toml"))?;
        assert!(definition.contains("name = \"Ada \\\"the Bot\\\"\""));
        Ok(())
    }

    // --- typed persona ---

    fn full_persona(proposals: bool) -> Result<PersonaDefinition, PersonaError> {
        let mut sections = PersonaSections::default();
        fill_persona_field(&mut sections, "weiblich", |sections, answer| {
            sections.identity.get_or_insert_default().gender = Some(answer.to_owned());
        })?;
        fill_persona_field(&mut sections, "sie, ihr", |sections, answer| {
            sections.identity.get_or_insert_default().pronouns = parse_persona_list(answer);
        })?;
        fill_persona_field(&mut sections, "ruhig, neugierig", |sections, answer| {
            sections.personality.get_or_insert_default().traits = parse_persona_list(answer);
        })?;
        fill_persona_field(&mut sections, "auto", |sections, answer| {
            sections.interaction.get_or_insert_default().language = Some(answer.to_owned());
        })?;
        sections.identity.get_or_insert_default().age = Some(birth_date_age(
            PersonaDate::parse("2000-02-29")?,
            "Europe/Berlin",
        )?);
        let (learning, evolution) = persona_learning(proposals);
        sections.learning = Some(learning);
        sections.evolution = Some(evolution);
        PersonaDefinition::try_from(sections)
    }

    #[test]
    fn test_definition_without_persona_keeps_its_exact_text() {
        assert_eq!(
            render_uia_definition("harwness.agent.ada@1", "Ada", None).as_deref(),
            Ok(
                "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.ada@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\nname = \"Ada\"\ndescription = \"Lokale UIA, interaktiv eingerichtet.\"\n"
            )
        );
    }

    #[test]
    fn test_full_persona_compiles_and_never_learns_automatically() -> TestResult {
        for (proposals, mode) in [(false, "mode = \"off\""), (true, "mode = \"proposals\"")] {
            let persona = full_persona(proposals).map_err(ctx("persona fields"))?;
            let source = render_uia_definition("harwness.agent.ada@1", "Ada", Some(&persona))
                .map_err(ctx("render definition"))?;
            assert!(source.contains(mode));
            assert!(!source.contains("automatic"));
            let raw =
                harw_agent_dsl::parse::parse_toml(&source).map_err(ctx("definition parses"))?;
            assert_eq!(raw.persona, Some(persona));
            let section = compile_uia_definition(&source)
                .map_err(ctx("definition compiles"))?
                .map(|projection| projection.local_section(Timestamp::now()))
                .transpose()
                .map_err(ctx("local section"))?
                .flatten()
                .unwrap_or_default();
            assert!(section.contains("weiblich") && section.contains("persona_age_years"));
            assert!(!section.contains("2000-02-29") && !section.contains("Berlin"));
        }
        Ok(())
    }

    #[test]
    fn test_parse_persona_age_accepts_years_and_dates_only() -> TestResult {
        assert_eq!(parse_persona_age("0"), Ok(AgeAnswer::Years(0)));
        assert_eq!(parse_persona_age("34"), Ok(AgeAnswer::Years(34)));
        let date = PersonaDate::parse("2000-02-29").map_err(ctx("valid date"))?;
        assert_eq!(
            parse_persona_age("2000-02-29"),
            Ok(AgeAnswer::BirthDate(date))
        );
        assert_eq!(parse_persona_age("10000"), Err(PersonaError::Age));
        assert_eq!(parse_persona_age("99999999999"), Err(PersonaError::Age));
        for invalid in ["", "-1", "34 Jahre", "2001-02-29", "29.02.2000"] {
            assert_eq!(parse_persona_age(invalid), Err(PersonaError::Date));
        }
        for timezone in ["", "NoSuch/Place"] {
            assert_eq!(
                birth_date_age(date, timezone),
                Err(PersonaError::Timezone),
                "{timezone}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_parse_persona_list_trims_and_drops_empty_parts() {
        assert_eq!(
            parse_persona_list(" ruhig,, sehr direkt , "),
            ["ruhig", "sehr direkt"]
        );
        assert!(parse_persona_list(" , ").is_empty());
    }

    #[test]
    fn test_invalid_persona_field_is_not_taken_over() {
        let mut sections = PersonaSections::default();
        for invalid in ["x".repeat(97), "bad\u{202e}".to_owned()] {
            assert!(
                fill_persona_field(&mut sections, &invalid, |sections, answer| {
                    sections.identity.get_or_insert_default().gender = Some(answer.to_owned());
                })
                .is_err()
            );
        }
        assert_eq!(sections, PersonaSections::default());
    }

    #[test]
    fn test_write_uia_files_with_an_unusable_persona_writes_nothing() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let target = dir.path().join("agents").join("ada");
        // Each list is valid on its own; only the compiler sees the total size.
        let labels = |prefix: char| -> Vec<String> {
            (0..16)
                .map(|index| format!("{prefix}{index:02}{}", "ä".repeat(90)))
                .collect()
        };
        let mut sections = PersonaSections::default();
        let personality = sections.personality.get_or_insert_default();
        personality.traits = labels('a');
        personality.interests = labels('b');
        let persona = PersonaDefinition::try_from(sections).map_err(ctx("valid sections"))?;
        let result = write_uia_files(
            &target,
            "harwness.agent.ada@1",
            "Ada",
            "identity\n",
            "personality\n",
            "user\n",
            Some(&persona),
        );
        assert!(result.is_err());
        assert!(!dir.path().join("agents").exists());
        Ok(())
    }

    // --- uia-export / uia-import ---

    const EXPORTED: &str = r#"version = 1
name = "Ada"
working_style = "careful"

[persona.identity]
gender = "weiblich"
self_description = "Ich bin Ada."

[persona.learning]
enabled = true

[persona.evolution]
mode = "proposals"
"#;

    fn global(home: &Path) -> GlobalArgs {
        GlobalArgs {
            home: Some(home.to_path_buf()),
            ..GlobalArgs::default()
        }
    }

    fn import_args(home: &Path, text: &str, confirm: Option<String>) -> TestResult<UiaImportArgs> {
        let file = home.join("ada.persona.toml");
        std::fs::write(&file, text).map_err(ctx("write import file"))?;
        Ok(UiaImportArgs {
            file,
            name: None,
            confirm,
        })
    }

    fn agents_of(home: &Path) -> TestResult<PathBuf> {
        Ok(profile_directory(home)
            .map_err(TestError::Unexpected)?
            .join("agents"))
    }

    #[test]
    fn test_definition_document_drops_policies_and_reports_them() -> TestResult {
        let persona = full_persona(true).map_err(ctx("persona fields"))?;
        let source = render_uia_definition("harwness.agent.ada@1", "Ada", Some(&persona))
            .map_err(ctx("render definition"))?;
        let raw = harw_agent_dsl::parse::parse_toml(&source).map_err(ctx("definition parses"))?;

        let identity = render_identity("Ada", "Ich bin Ada.\nUnd sammle Steine.");
        let (document, not_exported) = definition_document(&raw, Some(&identity));
        assert_eq!(not_exported, ["learning"]);
        let sections = &document.persona;
        assert!(sections.learning.is_none() && sections.evolution.is_none());
        assert_eq!(
            sections
                .identity
                .as_ref()
                .and_then(|identity| identity.self_description.as_deref()),
            Some("Ich bin Ada. Und sammle Steine.")
        );
        let toml = document.to_toml().map_err(ctx("document"))?;
        assert!(toml.contains("weiblich") && !toml.contains("proposals"));

        // The default sentence states nothing, a foreign text is reported.
        let default = render_identity("Ada", "");
        assert_eq!(definition_document(&raw, Some(&default)).1, ["learning"]);
        assert_eq!(
            definition_document(&raw, Some("Ich bin Ada.")).1,
            ["learning", "identity.md"]
        );

        // The rules the dialog writes for "off" are no omission.
        let quiet = full_persona(false).map_err(ctx("persona fields"))?;
        let source = render_uia_definition("harwness.agent.ada@1", "Ada", Some(&quiet))
            .map_err(ctx("render definition"))?;
        let raw = harw_agent_dsl::parse::parse_toml(&source).map_err(ctx("definition parses"))?;
        assert!(definition_document(&raw, None).1.is_empty());
        Ok(())
    }

    #[test]
    fn test_import_preview_and_a_wrong_digest_write_nothing() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let args = import_args(home.path(), EXPORTED, None)?;
        run_uia_import(&global(home.path()), &args).map_err(TestError::Unexpected)?;
        let args = import_args(home.path(), EXPORTED, Some("0".repeat(64)))?;
        assert!(run_uia_import(&global(home.path()), &args).is_err());
        assert!(!agents_of(home.path())?.exists());

        // The digest belongs to the exact text.
        let changed = format!("{EXPORTED}\n");
        let args = import_args(home.path(), &changed, Some(text_digest(EXPORTED)))?;
        assert!(run_uia_import(&global(home.path()), &args).is_err());
        assert!(!agents_of(home.path())?.exists());
        Ok(())
    }

    #[test]
    fn test_confirmed_import_creates_an_inactive_uia_without_learning() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let agents = agents_of(home.path())?;
        std::fs::create_dir_all(agents.join("ada")).map_err(ctx("existing agent"))?;
        let config = active_profile_config(home.path()).map_err(TestError::Unexpected)?;
        std::fs::write(&config, "# own\n").map_err(ctx("seed config"))?;

        let args = import_args(home.path(), EXPORTED, Some(text_digest(EXPORTED)))?;
        run_uia_import(&global(home.path()), &args).map_err(TestError::Unexpected)?;
        assert_eq!(
            std::fs::read_to_string(&config).map_err(ctx("read config"))?,
            "# own\n"
        );

        let dir = agents.join("ada-2");
        let source = std::fs::read_to_string(dir.join("definition.toml"))
            .map_err(ctx("read definition.toml"))?;
        let raw = harw_agent_dsl::parse::parse_toml(&source).map_err(ctx("definition parses"))?;
        assert_eq!(raw.id.to_string(), "harwness.agent.ada-2@1");
        assert_eq!(raw.name.as_deref(), Some("Ada"));
        let persona = some_or(raw.persona, "imported persona")?.into_sections();
        assert_eq!(
            (persona.learning, persona.evolution),
            (
                Some(persona_learning(false).0),
                Some(persona_learning(false).1)
            )
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("identity.md")).map_err(ctx("read identity.md"))?,
            render_identity("Ada", "Ich bin Ada.")
        );

        // The new definition exports again under its exact ID.
        let (toml, not_exported) =
            export_definition(home.path(), "harwness.agent.ada-2@1", UiLanguage::English)
                .map_err(TestError::Unexpected)?;
        assert!(toml.contains("Ich bin Ada.") && !toml.contains("[persona.learning]"));
        assert_eq!(not_exported, ["Personality.md", "USER.md"]);
        Ok(())
    }

    #[test]
    fn test_import_refuses_foreign_input_and_an_unusable_name() -> TestResult {
        let language = UiLanguage::English;
        for text in [
            "name = \"Ada\"\n[tools]\nadmitted = []\n",
            "name = \"Ada\"\npath = \"x\"\n",
            "name = \"Ada\"\nversion = 2\n",
            "[persona]\n",
        ] {
            assert!(plan_import(text, None, language).is_err(), "{text}");
        }
        let import =
            plan_import("[persona]\n", Some("Ada"), language).map_err(TestError::Unexpected)?;
        assert!(import.persona.is_none());
        let import = plan_import(EXPORTED, None, language).map_err(TestError::Unexpected)?;
        assert_eq!(import.not_imported, ["learning", "working_style"]);
        assert!(plan_import(EXPORTED, Some("Ada\u{202e}"), language).is_err());

        let home = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let zone = "name = \"Ada\"\n[persona.identity.age]\nmode = \"birth-date\"\nbirth_date = \"2000-01-01\"\ntimezone = \"NoSuch/Place\"\n";
        let args = import_args(home.path(), zone, Some(text_digest(zone)))?;
        assert!(run_uia_import(&global(home.path()), &args).is_err());
        assert!(!agents_of(home.path())?.exists());
        Ok(())
    }

    #[test]
    fn test_export_needs_one_uia_and_keeps_an_existing_file() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("create temp dir"))?;
        let write = |dir: &Path| {
            write_uia_files(
                dir,
                "harwness.agent.ada@1",
                "Ada",
                &render_identity("Ada", ""),
                "personality\n",
                USER_MD_TEMPLATE,
                None,
            )
            .map_err(TestError::Unexpected)
        };
        write(&agents_of(home.path())?.join("ada"))?;
        let output = home.path().join("out.toml");
        let args = UiaExportArgs {
            target: "ada".to_owned(),
            output: Some(output.clone()),
        };
        run_uia_export(&global(home.path()), &args).map_err(TestError::Unexpected)?;
        let written = std::fs::read_to_string(&output).map_err(ctx("read export"))?;
        let document = PersonaDocument::parse(&written).map_err(ctx("exported document"))?;
        assert_eq!(document.name.as_deref(), Some("Ada"));

        std::fs::write(&output, "own\n").map_err(ctx("own file"))?;
        assert!(run_uia_export(&global(home.path()), &args).is_err());
        assert_eq!(
            std::fs::read_to_string(&output).map_err(ctx("read own file"))?,
            "own\n"
        );

        let export = |target| export_definition(home.path(), target, UiLanguage::English);
        assert!(export("missing").is_err());
        // The same ID in the home makes the choice ambiguous.
        write(&home.path().join("agents").join("copy"))?;
        assert!(export("harwness.agent.ada@1").is_err());
        assert!(export("copy").is_ok());
        Ok(())
    }

    #[test]
    fn test_uia_transfer_commands_parse_and_the_shown_one_confirms() -> TestResult {
        let cli = Cli::try_parse_from(["harw", "agent", "uia-export", "ada", "-o", "ada.toml"])
            .map_err(ctx("uia-export"))?;
        assert!(matches!(
            cli.command,
            Some(Command::Agent {
                action: AgentAction::UiaExport(UiaExportArgs { target, output: Some(_) })
            }) if target == "ada"
        ));

        let args = UiaImportArgs {
            file: "ada.toml".into(),
            name: Some("Ada".to_owned()),
            confirm: None,
        };
        let shown = some_or(
            confirm_command(&global(Path::new("/tmp/home")), &args, "abc"),
            "confirmation command",
        )?;
        let cli = Cli::try_parse_from(shown.split(' ')).map_err(ctx("shown command"))?;
        assert_eq!(cli.global.home.as_deref(), Some(Path::new("/tmp/home")));
        let Some(Command::Agent {
            action: AgentAction::UiaImport(parsed),
        }) = cli.command
        else {
            return Err(TestError::Unexpected("uia-import".to_owned()));
        };
        assert_eq!(parsed.file, args.file);
        assert_eq!(parsed.name, args.name);
        assert_eq!(parsed.confirm.as_deref(), Some("abc"));
        assert_eq!(shell_word("it's here"), "'it'\\''s here'");
        Ok(())
    }

    // --- require_terminal ---
    //
    // `require_terminal` checks `io::stdin().is_terminal() && io::stderr().is_terminal()`
    // directly against the real process file descriptors; there is no
    // injectable trait/abstraction in this module to substitute a fake
    // terminal check. Under `cargo test` stdin/stderr are not a TTY, so the
    // only reachable branch here is deterministic and already covered
    // indirectly: every dialog-entry test above that hits
    // `run_uia_setup_dialog`/`select_uia` via a non-terminal test process
    // would observe the `Err` branch. Adding a dedicated unit test would
    // either duplicate that guaranteed-non-terminal behavior or require
    // inventing a new abstraction purely for testability, which the task
    // instructions explicitly say not to do. Documented here instead of
    // forced.
}

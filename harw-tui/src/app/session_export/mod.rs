//! Session export command, rendering, and delivery.

use super::{ChatApp, ExportOutputFormat, Role, export_capture};
use crate::choice_dialog::ChoiceDialog;
use crate::clipboard::{self, ClipboardTarget};
use crate::events::HarwEventSender;
use crate::export::{self, ExportError, ExportMeta, ExportOptions};
use crate::i18n::{tr, tr_args};
use harw_operations::SessionController;
use std::io::{self, Write as _};
use std::time::SystemTime;

// ── `/export` (Contract „Nachträgliche Entscheidungen", Slice E1) ───────────

/// Eine erkannte `/export`-Anfrage.
pub(super) struct ExportRequest {
    /// Kanonisches Ausgabeformat aus dem Operation-Marker.
    pub(super) format: ExportOutputFormat,
    /// `--tools`: Werkzeugaufrufe im Export einschließen.
    pub(super) include_tool_calls: bool,
    /// Sichere Reasoning-Summaries einschließen.
    pub(super) include_reasoning_summary: bool,
    /// `--datei <pfad>`: `Some(pfad)` überspringt die Auswahl und schreibt
    /// direkt dorthin; `None` öffnet [`Overlay::ExportChoice`](super::Overlay::ExportChoice).
    pub(super) path: Option<String>,
    /// `--max-chars <n>`: harte Obergrenze der Gesamtlänge des gerenderten
    /// Exports in Unicode-Zeichen (nicht je Eintrag). Fehlt der Schlüssel im
    /// Marker, bleibt es `None` — keine Begrenzung.
    pub(super) max_chars: Option<usize>,
}

/// Erkennt `/export [--tools] [--datei <pfad>]` in der rohen Befehlszeile.
///
/// # Beschreibung
/// Tokenisiert über [`crate::input::tokenize`] — dieselbe Quotierung wie der
/// reguläre `/command`-Dispatch — statt naiv auf Leerzeichen zu splitten (wie
/// [`is_goal_check_command`](super::is_goal_check_command)): `--datei` kann einen Pfad mit Leerzeichen
/// tragen (`--datei "mit leerzeichen.md"`), den ein naiver Split zerrisse.
/// Spiegelt `harw_ops::export::ExportArgs::from_raw_args` (dort Op-intern,
/// von hier aus nicht referenzierbar) — siehe dessen Moduldoku für den
/// vollständigen Vertrag.
///
/// # Argumente
/// - `raw` (`&str`): die unveränderte Befehlszeile.
///
/// # Rückgabe
/// `Some(request)` für jede erkennbare `/export`-Zeile (auch mit unbekannten
/// Flags — die überlässt diese Funktion dem regulären `/command`-Dispatch,
/// der sie als Fehler meldet); `None` für jede andere Zeile oder bei einem
/// Tokenisierungsfehler (der reguläre Dispatch meldet ihn ohnehin bereits als
/// Systemzeile).
pub(super) fn export_request_for_command(raw: &str) -> Option<ExportRequest> {
    let rest = raw.trim().strip_prefix('/')?;
    let mut tokens = crate::input::tokenize(rest).ok()?.into_iter();
    if tokens.next()?.as_str() != "export" {
        return None;
    }
    let tail: Vec<String> = tokens.collect();

    let mut include_tool_calls = true;
    let mut include_reasoning_summary = false;
    let mut format = ExportOutputFormat::Markdown;
    let mut path = None;
    let mut index = 0;
    while index < tail.len() {
        match tail[index].as_str() {
            "--tools" => {
                include_tool_calls = true;
                index += 1;
            }
            "--datei" => {
                let Some(value) = tail.get(index + 1) else {
                    // Fehlender Pfad: der reguläre Dispatch meldet den Fehler
                    // über `OpError::InvalidArguments`; hier keine Auswahl öffnen.
                    return Some(ExportRequest {
                        format,
                        include_tool_calls,
                        include_reasoning_summary,
                        path: None,
                        max_chars: None,
                    });
                };
                path = Some(value.clone());
                index += 2;
            }
            "--format" => {
                if let Some(value) = tail.get(index + 1) {
                    format = match value.as_str() {
                        "json" => ExportOutputFormat::Json,
                        "md" | "markdown" => ExportOutputFormat::Markdown,
                        _ => format,
                    };
                    index += 2;
                } else {
                    index += 1;
                }
            }
            "--no-tools" => {
                include_tool_calls = false;
                index += 1;
            }
            "--reasoning-summary" => {
                include_reasoning_summary = true;
                index += 1;
            }
            _ => {
                // Unbekanntes Token: der reguläre Dispatch meldet den Fehler.
                index += 1;
            }
        }
    }
    Some(ExportRequest {
        format,
        include_tool_calls,
        include_reasoning_summary,
        path,
        // `--max-chars` ist Sache des strukturierten `export.request`-Markers
        // (`export_request_from_data`) — der Legacy-Raw-Fallback hier kennt
        // dieses Flag bewusst nicht (siehe `ExportRequest::max_chars`-Doku).
        max_chars: None,
    })
}

/// Liest den kanonischen `export.request`-Marker aus `OpOutput.data`.
///
/// Fehlende optionale Felder werden auf die Vertragsdefaults gesetzt. Ein
/// falscher Feldtyp oder ein unbekanntes Format verwirft den Marker; der
/// Aufrufer kann dann den Legacy-Fallback über die Rohzeile verwenden.
pub(super) fn export_request_from_data(data: &serde_json::Value) -> Option<ExportRequest> {
    let object = data.as_object()?;
    if object.get("kind").and_then(serde_json::Value::as_str) != Some("export.request") {
        return None;
    }
    let format = match object
        .get("format")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("markdown")
    {
        "json" => ExportOutputFormat::Json,
        "md" | "markdown" => ExportOutputFormat::Markdown,
        _ => return None,
    };
    let include_tool_calls = match object.get("include_tool_calls") {
        None => true,
        Some(value) => value.as_bool()?,
    };
    let include_reasoning_summary = match object.get("include_reasoning_summary") {
        None => false,
        Some(value) => value.as_bool()?,
    };
    let path = match object.get("path") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_str()?.to_owned()),
    };
    // `max_chars` fehlt im Marker komplett, wenn `--max-chars` nicht
    // angegeben wurde (kein `null` — siehe `harw_ops::export`s Marker-Bau);
    // nur ein positiver Wert wird übernommen.
    let max_chars = object
        .get("max_chars")
        .and_then(serde_json::Value::as_u64)
        .filter(|value| *value > 0)
        .map(|value| value as usize);
    Some(ExportRequest {
        format,
        include_tool_calls,
        include_reasoning_summary,
        path,
        max_chars,
    })
}

/// Baut einen dateinamensicheren Zeitstempel aus der Systemzeit.
///
/// # Beschreibung
/// `time` und `jiff` sind in `harw-tui` **Produktions**-Abhängigkeiten (siehe
/// `Cargo.toml`); `jiff` formatiert das lesbare Datum in der Export-Kopfzeile
/// bereits ([`export::format_export_timestamp`]). Diese Funktion liefert
/// trotzdem bewusst weiterhin Sekunden seit der Unix-Epoche
/// (`"1757831400"`) als reinen Dezimalstring: das ist das Dateinamens-Token
/// für [`export::default_export_path`] (zeitzonenunabhängig, sortierbar,
/// ohne Sonderzeichen); Kollisionen fängt ohnehin [`export::write_export`]
/// über Nummernsuffixe ab. Dieselbe Zeichenkette dient auch als `started_at`
/// in [`build_export_meta`] — [`export::format_started_at_for_display`]
/// erkennt den reinen Zahlenstring und macht daraus über
/// [`export::format_export_timestamp`] ein lesbares Datum, ohne dass diese
/// Funktion selbst kalendarisch formatieren müsste.
pub(super) fn export_timestamp_now() -> String {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

/// Baut die [`ExportMeta`]-Kopfzeile für `/export` (Titel, Session-ID,
/// Verzeichnis, Modell) — gemeinsam für [`build_export_markdown`] und den
/// JSON-Zweig von [`build_export`], damit beide Formate dieselbe
/// Session-Auflösung verwenden. `started_at` bleibt `None` (siehe
/// [`export_timestamp_now`] für den Grund); Titel, Verzeichnis und
/// Session-ID kommen aus der laufenden Sitzung.
///
/// # Argumente
/// - `app` (`&ChatApp`): liefert Titel, Projekt-Root, Session-ID und Verlauf.
fn build_export_meta(app: &ChatApp) -> ExportMeta {
    let controller = SessionController::snapshot(app.session_controller.as_ref());
    let config = app.resolved_config();
    // Aufgelöstes Modell der UIA statt `anthropic/default` (siehe
    // `export_capture::export_model_label`).
    let model = export_capture::export_model_label(
        &controller,
        config.as_deref(),
        app.session_ui.export_session_model.as_deref(),
    );
    ExportMeta {
        title: app.session_title().map(str::to_owned),
        session_id: app.session_id().to_string(),
        started_at: app.session_ui.export_started_at.clone(),
        cwd: if app.project_root().is_empty() {
            None
        } else {
            Some(app.project_root().to_owned())
        },
        model,
    }
}

/// Rendert den Export ausschließlich als Markdown.
///
/// # Beschreibung
/// Eigenständiger Markdown-Zweig von [`build_export`]: baut dieselben
/// [`ExportMeta`] über [`build_export_meta`] und rendert sie über
/// [`export::render_markdown_with_extensions`]. [`build_export`] ruft diese
/// Funktion für [`ExportOutputFormat::Markdown`] auf statt die Logik zu
/// duplizieren — so bleibt genau eine Stelle maßgeblich für das
/// Markdown-Rendering.
///
/// # Argumente
/// - `app` (`&ChatApp`): liefert Titel, Projekt-Root, Session-ID und Verlauf.
/// - `opts` (`&ExportOptions`): Inhaltsauswahl (siehe [`export_request_for_command`]).
///
/// # Rückgabe
/// Das fertige Markdown-Dokument.
pub(super) fn build_export_markdown(app: &ChatApp, opts: &ExportOptions) -> String {
    let meta = build_export_meta(app);
    export::render_markdown_with_extensions(
        &meta,
        &app.session_ui.export_entries,
        opts,
        &app.session_ui.export_meta_extensions,
    )
}

/// Baut das Exportdokument aus dem parallel mitgeführten [`ExportEntry`](crate::export::ExportEntry)-Verlauf
/// ([`ChatApp::export_entries`]) im angeforderten Format.
///
/// # Beschreibung
/// Werkzeugaufrufe und Denkschritte bleiben standardmäßig ausgeblendet
/// ([`ExportOptions::default`]) — dieselbe Zurückhaltung wie im Freigabe-Panel:
/// beide können interne Details offenlegen, die nicht jeder Export teilen
/// soll. `started_at` bleibt `None` (siehe [`export_timestamp_now`] für den
/// Grund); Titel, Verzeichnis und Session-ID kommen aus der laufenden Sitzung.
/// Delegiert für Markdown an [`build_export_markdown`]; für JSON rendert sie
/// direkt über [`export::render_json_with_extensions`].
///
/// # Argumente
/// - `app` (`&ChatApp`): liefert Titel, Projekt-Root, Session-ID und Verlauf.
/// - `opts` (`&ExportOptions`): Inhaltsauswahl (siehe [`export_request_for_command`]).
/// - `format` (`ExportOutputFormat`): Markdown oder JSON.
pub(super) fn build_export(
    app: &ChatApp,
    opts: &ExportOptions,
    format: ExportOutputFormat,
) -> String {
    match format {
        ExportOutputFormat::Markdown => build_export_markdown(app, opts),
        ExportOutputFormat::Json => {
            let meta = build_export_meta(app);
            export::render_json_with_extensions(
                &meta,
                &app.session_ui.export_entries,
                opts,
                &app.session_ui.export_meta_extensions,
            )
        }
    }
}

/// Führt eine erkannte Exportanfrage mit genau deren Format und Optionen aus.
///
/// Bei einem Datei-Export wird der von `write_export_path` tatsächlich
/// gewählte Pfad gemeldet; dadurch bleibt auch ein Kollisionssuffix (`-2`, …)
/// in der Erfolgsmeldung sichtbar.
pub(super) fn resolve_export_request(app: &mut ChatApp, request: &ExportRequest) {
    crate::i18n::with_language(app.language, || resolve_export_request_scoped(app, request));
}

fn resolve_export_request_scoped(app: &mut ChatApp, request: &ExportRequest) {
    let opts = ExportOptions {
        include_tool_calls: request.include_tool_calls,
        include_reasoning: request.include_reasoning_summary,
        max_chars: request.max_chars,
        ..ExportOptions::default()
    };
    if let Some(path) = request.path.as_deref() {
        app.session_ui.pending_export_options = None;
        let content = build_export(app, &opts, request.format);
        // Runde 6, Teil C: `~`/`$HOME` expandieren, Verzeichnis → Standardname
        // mit Format-Endung; die Traversal-Prüfung bleibt in `write_export_path`.
        let target = export_capture::export_target_path(path, request.format);
        match export::write_export_path(&target, &content) {
            Ok(written_path) => app.push_line(
                Role::System,
                tr_args(
                    "app_notices.export_saved",
                    "Export saved: {path}",
                    &[("path", &written_path.display().to_string())],
                ),
            ),
            Err(error) => app.push_line(
                Role::System,
                tr_args(
                    "app_notices.export_failed",
                    "Export failed: {error}",
                    &[("error", &error.to_string())],
                ),
            ),
        }
    } else {
        app.session_ui.pending_export_options = Some(opts);
        app.session_ui.pending_export_format = request.format;
        app.open_export_choice();
    }
}

/// Löst eine getroffene `/export`-Auswahl ein (Zwischenablage/Datei/Abbrechen).
///
/// # Beschreibung
/// Index `0` kopiert über [`clipboard::copy_or_sequence`] in die
/// Zwischenablage; landet die Sequenz dabei als [`ClipboardTarget::Osc52`]
/// (kein Systemwerkzeug erreichbar), wird sie roh auf `stdout` geschrieben —
/// denselben Deskriptor, den auch `TerminalGuard` für das Terminal verwendet;
/// ein `TerminalGuard` ist an dieser Stelle (Overlay-Tastenbehandlung) nicht
/// erreichbar. Index `1` schreibt über [`export::write_export_path`] in das
/// aktuelle Arbeitsverzeichnis. Jeder andere Index (insbesondere „Abbrechen")
/// tut nichts. Das Ergebnis erscheint als Systemzeile.
///
/// # Argumente
/// - `app` (`&mut ChatApp`): liefert den Verlauf und nimmt die Ergebniszeile auf.
/// - `bus` (`&HarwEventSender`): ungenutzt heute; symmetrische Signatur zu
///   [`handle_overlay_key`](super::handle_overlay_key), falls ein künftiger Export-Pfad asynchron wird.
/// - `index` (`usize`): der von [`ChoiceDialog`] gemeldete Auswahlindex.
pub(super) fn resolve_export_choice(app: &mut ChatApp, _bus: &HarwEventSender, index: usize) {
    crate::i18n::with_language(app.language, || {
        resolve_export_choice_scoped(app, _bus, index)
    })
}

fn resolve_export_choice_scoped(app: &mut ChatApp, _bus: &HarwEventSender, index: usize) {
    let opts = app
        .session_ui
        .pending_export_options
        .take()
        .unwrap_or_default();
    let format = app.session_ui.pending_export_format;
    match index {
        0 => {
            let content = build_export(app, &opts, format);
            match clipboard::copy_or_sequence(&content) {
                Ok((ClipboardTarget::Osc52, Some(sequence))) => {
                    // A7: in tmux fängt der Multiplexer OSC-Sequenzen seiner
                    // Kindprozesse ab, statt sie an das echte Terminal
                    // weiterzureichen — die Sequenz muss deshalb in ein
                    // DCS-Passthrough gehüllt werden.
                    let sequence = if std::env::var_os("TMUX").is_some() {
                        clipboard::wrap_osc52_for_tmux(&sequence)
                    } else {
                        sequence
                    };
                    let mut stdout = io::stdout();
                    let written = stdout
                        .write_all(sequence.as_bytes())
                        .and_then(|()| stdout.flush());
                    if written.is_ok() {
                        app.push_line(
                            Role::System,
                            tr(
                                "app_notices.export_osc_success",
                                "Export copied to clipboard (OSC-52).",
                            ),
                        );
                    } else {
                        app.push_line(
                            Role::System,
                            tr(
                                "app_notices.export_osc_failed",
                                "Export: could not write OSC-52 sequence.",
                            ),
                        );
                    }
                }
                Ok((target, _)) => {
                    app.push_line(
                        Role::System,
                        tr_args(
                            "app_notices.export_copied",
                            "Export copied to clipboard ({target}).",
                            &[("target", &format!("{target:?}"))],
                        ),
                    );
                }
                // A7: weder Systemwerkzeug noch OSC-52 verfügbar (z. B. harw
                // läuft in tmux ohne Zwischenablagen-Weiterleitung und der
                // Text übersteigt die OSC-52-Nutzlastgrenze) — statt nur den
                // Fehler zu melden, wird der Export als Datei gespeichert.
                Err(ExportError::NoClipboard) => {
                    write_export_to_default_path(app, &content, true, format);
                }
                Err(error) => {
                    app.push_line(
                        Role::System,
                        tr_args(
                            "app_notices.export_clipboard_error",
                            "Export: clipboard unavailable: {error}",
                            &[("error", &error.to_string())],
                        ),
                    );
                }
            }
        }
        1 => {
            let content = build_export(app, &opts, format);
            write_export_to_default_path(app, &content, false, format);
        }
        _ => {}
    }
}

/// Schreibt `content` über [`export::default_export_path`] ins aktuelle
/// Arbeitsverzeichnis und hängt je nach Ergebnis eine Systemzeile mit
/// der vollständigen Erfolgsmeldung bzw. dem Fehlschlag an.
///
/// # Beschreibung
/// Gemeinsamer Schreibpfad für die reguläre Datei-Auswahl in
/// [`resolve_export_choice`] (Index `1`) und deren A7-Fallback, wenn beim
/// reinen `/export` (Index `0`) weder ein Zwischenablage-Werkzeug noch
/// OSC-52 verfügbar war.
///
/// # Argumente
/// - `app` (`&mut ChatApp`): nimmt die Ergebniszeile auf.
/// - `content` (`&str`): der bereits gerenderte Exportinhalt.
/// - `success_prefix` (`&str`): Text vor dem geschriebenen Pfad bei Erfolg.
/// - `format` (`ExportOutputFormat`): bestimmt die Dateiendung (Runde 6, Teil C).
fn write_export_to_default_path(
    app: &mut ChatApp,
    content: &str,
    clipboard_unavailable: bool,
    format: ExportOutputFormat,
) {
    // Runde 6, Teil C: die Dateiendung folgt dem Format (`.json` bei JSON).
    let path = export_capture::default_export_target(format);
    match export::write_export_path(&path, content) {
        Ok(written_path) => app.push_line(
            Role::System,
            if clipboard_unavailable {
                tr_args(
                    "app_notices.export_fallback",
                    "No clipboard — export saved to {path}",
                    &[("path", &written_path.display().to_string())],
                )
            } else {
                tr_args(
                    "app_notices.export_saved",
                    "Export saved: {path}",
                    &[("path", &written_path.display().to_string())],
                )
            },
        ),
        Err(error) => app.push_line(
            Role::System,
            tr_args(
                "app_notices.export_failed",
                "Export failed: {error}",
                &[("error", &error.to_string())],
            ),
        ),
    }
}

pub(super) fn export_choice_dialog() -> ChoiceDialog {
    ChoiceDialog::new(
        tr("app_notices.export_title", "Export"),
        Some(
            tr(
                "app_notices.export_prompt",
                "How should the session be exported?",
            )
            .to_owned(),
        ),
        vec![
            tr("app_notices.export_clipboard", "Copy to clipboard").to_owned(),
            tr("app_notices.export_file", "Save as file").to_owned(),
            tr("app_notices.cancel", "Cancel").to_owned(),
        ],
    )
}

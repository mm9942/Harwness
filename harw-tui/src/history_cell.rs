//! Typisierte Ausgabe-Zellen für die Chat-History.
//!
//! # Verantwortung
//! Dieses Modul definiert das [`HistoryCell`]-Trait sowie neun konkrete
//! Implementierungen (`PlainHistoryCell`, `UserHistoryCell`,
//! `AssistantHistoryCell`, `ReasoningHistoryCell`, `SubAgentCell`,
//! `PlanGraphCell`, `GoalCell`, `ToolCell`, `ToolGroupCell`) sowie die freien
//! Hilfsfunktionen [`wrap_plain`] (wortweises Umbruchverhalten) und
//! [`truncate_chars`] (zeichensichere Kürzung).
//!
//! Die früheren Verlaufszellen `ToolCallHistoryCell`/`ToolResultHistoryCell`
//! (angeforderter bzw. abgeschlossener Werkzeugaufruf als zwei separate,
//! unveränderliche Items) und `ApprovalPromptCell`/`ApprovalPromptView`
//! (Freigabefrage als Verlaufszelle) sind entfallen: Werkzeugaufrufe laufen
//! seit Plan Schritt 2 vollständig über [`ToolCell`]/[`ToolGroupCell`]
//! (eine geteilte, über den Lebenszyklus fortgeschriebene Zelle statt zweier
//! Items), die Freigabe läuft seit der Panel-Umstellung ausschließlich über
//! [`crate::approval_dialog::ApprovalDialog`] (kein Verlaufseintrag mehr
//! während die Frage offen ist). `ApprovalArgument`/`ApprovalArgumentValue`
//! bleiben bestehen, weil `approval_dialog.rs` genau diese Zerlegung eines
//! `ToolCall` weiterverwendet.
//!
//! # Terminal-Sicherheit (W1-08, G-007/G-008)
//! **Jeder** Text, der nicht aus einem festen Literal dieses Moduls stammt
//! (Modell-, Werkzeug-, Plan-, Ziel- und Nutzertext), läuft vor dem Rendern
//! durch eine Funktion aus [`crate::sanitize`]: Fließtext über
//! `sanitize_display`, einzeilige Felder über `sanitize_inline` (die
//! Freigabefrage selbst rendert `approval_dialog.rs` und sanitisiert dort
//! über `sanitize_reveal`/`sanitize_reveal_inline` — nichts wird verschluckt,
//! damit sichtbar ist, was freigegeben wird). ESC-Sequenzen,
//! C0/C1-Steuerzeichen, Bidi- und Zero-Width-Zeichen erreichen damit nie den
//! ratatui-Buffer. Eine Kürzung (`truncate_chars`) erfolgt immer **vor** der
//! Bereinigung, damit keine Markierung `⟨U+XXXX⟩` zerschnitten wird.
//!
//! # Schlüsseltypen
//! - [`HistoryCell`]: Trait — jede Zelle kennt ihre eigene Render-Logik.
//! - [`PlainHistoryCell`]: Unveränderliche Zeilen (z.B. System-Nachrichten).
//! - [`UserHistoryCell`]: Nutzer-Eingabe mit `"> "`-Präfix und Wort-Wrapping.
//! - [`AssistantHistoryCell`]: Assistenten-Antwort, speichert Quelltext; bricht bei
//!   unterschiedlichem `width` unterschiedlich um (Re-Render-on-Resize).
//! - [`ReasoningHistoryCell`]: Reasoning-Zusammenfassung als lesbarer
//!   Nachrichtenblock (Kopfzeile `∴ Reasoning`, Markdown-Körper mit gedimmter
//!   Randspalte `│ `, optionale Agenten-Herkunft; Renderer in
//!   [`crate::reasoning_cell`], PL-97 R1); Startzustand nach `[tui] reasoning`,
//!   per Ctrl+O über [`SharedReasoningCell`] ein-/ausklappbar.
//! - [`SubAgentCell`]: laufender/beendeter Kind-Agent (`TurnEvent::ChildSpawned`
//!   / `ChildProgress` / `ChildCompleted`); **aktualisierbar** über
//!   [`SubAgentCell::apply_progress`] / [`SubAgentCell::apply_completion`].
//! - [`PlanGraphCell`]: kompakte Übersicht eines `harw_plan::Plan`, kürzt bei
//!   vielen Knoten und nennt die Zahl der ausgelassenen.
//! - [`GoalCell`]: Ziel-Statement gegen einen `harw_plan::goal::GoalReport`.
//! - [`ToolCell`]: Claude-Code-artige Darstellung **eines** Werkzeugaufrufs
//!   über seinen gesamten Lebenszyklus (angefordert → läuft → abgeschlossen),
//!   geteilt über [`SharedToolCell`] und aktualisiert über
//!   [`ToolCell::complete`] (Plan Schritt 2, Contract A5) — ersetzt
//!   vollständig die früheren Alttypen `ToolCallHistoryCell`/
//!   `ToolResultHistoryCell` (siehe Modul-Verantwortung oben).
//! - [`ToolGroupCell`]: fasst aufeinanderfolgende beobachtende Aufrufe auf
//!   Pfaden (`fs.read`, `fs.search`, `fs.grep`, `fs.list`, `fs.glob`,
//!   `doc.read_pdf`) zu einer Sammelzeile zusammen, oder zeigt genau eine
//!   Projektion des Aktivitäts-Reducers (PL-97 M3: `file-edit-read-loop@1`
//!   eines Pfads als `A · Edit ×1 · Read ×3`, `job-lifecycle@1` eines Jobs
//!   als eine fortgeschriebene Zelle). Welche Aufrufe zusammengehören,
//!   entscheidet der Reducer (`crate::app::activity_glue`) über die
//!   Aktivitätsdeskriptoren der Werkzeuge
//!   ([`harw_registry_defaults::activity_for`]), nicht eine Namensliste.
//!
//! # Verbosity (Schritt 2)
//! [`ToolCell`] und [`ToolGroupCell`] rendern zusätzlich über
//! [`ToolCell::display_lines_with`] / [`ToolGroupCell::display_lines_with`]
//! mit einem [`ToolVerbosity`]-Parameter: `Verbose` verhält sich wie
//! ausgeklappt und zeigt zusätzlich die rohen Aufrufargumente (eingerückt
//! als JSON) unter dem Label; `Activity` (PL-97 M3, aus PR #76) zeigt eine
//! einzelne Zeile je Werkzeugzelle.
//!
//! # Nebenläufigkeit
//! Alle Typen implementieren [`Send`] + [`Sync`] (erzwungen durch den Trait-Bound).
//! `SubAgentCell` und `ToolCell` sind intern veränderlich (`&mut self`-
//! Methoden), aber nicht selbst synchronisiert — geteilter Zugriff über Threads
//! erfordert wie bei jedem `&mut`-Typ eine äußere Synchronisation durch den Aufrufer
//! (bei `ToolCell` über [`SharedToolCell`] = `Arc<Mutex<ToolCell>>`).
//!
//! # Fehler
//! Dieses Modul produziert keine Fehler; ungültige `width`-Werte werden defensiv
//! behandelt (`width == 0` → 1 Spalte).
//!
//! # Beispiele
//! ```ignore
//! use harw_tui::history_cell::{AssistantHistoryCell, HistoryCell};
//! let cell = AssistantHistoryCell { source: "Hallo Welt".to_owned() };
//! let lines = cell.display_lines(40);
//! assert!(!lines.is_empty());
//! ```
//!
//! Spec-Quelle: `docs/design/tui-architecture.md` §2.10 / SLICE 7
//! und `docs/design/tui-architecture.md` §3 sowie
//! AP W5-01 / W5-10a.

use std::sync::{Arc, Mutex};

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use harw_activity::{ConstituentStatus, Effect, PatternId, PatternInstance};
use harw_extension_api::ToolCall;
use harw_plan::goal::GoalReport;
use harw_plan::{Plan, PlanNode, PlanNodeStatus, TaskId};
use harw_protocol::items::{ToolCallResult, ToolPlacement};

use crate::i18n::{tr, tr_args, with_language};
use crate::sanitize::{sanitize_display, sanitize_inline};
use crate::style;
use harw_config::UiLanguage;

// Only owned templates enter the catalog; values remain literal payload.
macro_rules! message {
    ($key:literal, $english:literal $(, $name:ident = $value:expr)* $(,)?) => {
        tr_args($key, $english, &[$((stringify!($name), &$value.to_string())),*])
    };
}

// ─── Trait ───────────────────────────────────────────────────────────────────

/// Trait für eine einzelne typisierte Zelle in der Chat-History.
///
/// # Beschreibung
/// Jede Zelle ist für ihre eigene Render-Logik verantwortlich. Das ermöglicht
/// korrektes Re-Rendering nach Terminal-Resize: Zellen mit textueller Quelle
/// (`AssistantHistoryCell`) können bei jedem `display_lines(width)`-Aufruf neu
/// umbrechen; Zellen mit bereits gerenderten Zeilen (`PlainHistoryCell`) geben
/// diese unverändert zurück.
///
/// # Argumente
/// - `width` (`u16`): Nutzbare Terminalbreite in Spalten. `0` wird wie `1` behandelt.
///
/// # Rückgabe
/// `Vec<Line<'static>>` — vollständig gerenderter Inhalt der Zelle.
///
/// # Nebenläufigkeit
/// Implementierungen müssen [`Send`] + [`Sync`] sein, da Zellen in einem
/// `Arc<Vec<Box<dyn HistoryCell>>>` über Threads geteilt werden können.
///
/// # Beispiele
/// ```ignore
/// use harw_tui::history_cell::{PlainHistoryCell, HistoryCell};
/// use ratatui::text::Line;
/// let cell = PlainHistoryCell { lines: vec![Line::from("Test")] };
/// assert_eq!(cell.desired_height(80), 1);
/// ```
pub(crate) trait HistoryCell: Send + Sync + std::fmt::Debug {
    /// Rendert den Zellinhalt für die gegebene Terminalbreite.
    ///
    /// # Argumente
    /// - `width` (`u16`): Verfügbare Spaltenbreite. `0` wird als `1` behandelt.
    ///
    /// # Rückgabe
    /// Vollständig formatierter Inhalt als Liste von [`Line`]-Werten.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>>;

    /// Only immutable, locale-independent cells can opt into retained layout.
    /// The cell ID must keep naming the same source until the transcript resets.
    fn immutable_source_len(&self) -> Option<usize> {
        None
    }

    /// Gibt die gewünschte Anzahl von Zeilen für die gegebene Breite zurück.
    ///
    /// # Beschreibung
    /// Standardimplementierung delegiert an [`display_lines`](Self::display_lines)
    /// und zählt die zurückgegebenen Zeilen. Kann für performante Layout-Berechnung
    /// überschrieben werden, wenn die Höhe bekannt ist ohne den vollen Render auszuführen.
    ///
    /// # Argumente
    /// - `width` (`u16`): Verfügbare Spaltenbreite.
    ///
    /// # Rückgabe
    /// Anzahl Zeilen als `u16`.
    #[allow(dead_code)]
    fn desired_height(&self, width: u16, theme: style::Theme) -> u16 {
        self.display_lines(width, theme).len() as u16
    }
}

// ─── PlainHistoryCell ─────────────────────────────────────────────────────────

/// Unveränderliche Zelle mit vorgerenderten Zeilen.
///
/// # Beschreibung
/// Geeignet für System-Nachrichten, Trennlinien oder andere Ausgaben, deren
/// Darstellung nicht von der Terminalbreite abhängt. Die gespeicherten [`Line`]-Werte
/// werden bei `display_lines()` geklont; Stil und Ausrichtung bleiben erhalten,
/// der Inhalt jedes Spans läuft durch `sanitize_inline` (Command-Ausgaben wie
/// `/diff` können Werkzeug- oder Dateitext mit ESC-Sequenzen tragen).
///
/// # Felder
/// - `lines` (`Vec<Line<'static>>`): Vorgerenderte Zeilen.
///
/// # Spec-Referenz
/// `docs/design/tui-architecture.md`.
#[derive(Debug)]
pub(crate) struct PlainHistoryCell {
    /// Vorgerenderte, breitenunabhängige Ausgabezeilen.
    pub lines: Vec<Line<'static>>,
}

impl HistoryCell for PlainHistoryCell {
    /// Gibt einen bereinigten Klon der gespeicherten Zeilen zurück; ignoriert `width`.
    ///
    /// # Argumente
    /// - `width` (`u16`): Wird ignoriert, da die Zeilen bereits finalisiert sind.
    ///
    /// # Rückgabe
    /// Geklonte Liste der internen Zeilen, jeder Span-Inhalt terminal-sicher.
    fn display_lines(&self, _width: u16, _theme: style::Theme) -> Vec<Line<'static>> {
        let mut lines = self.lines.clone();
        for line in &mut lines {
            for span in &mut line.spans {
                span.content = sanitize_inline(&span.content).into();
            }
        }
        lines
    }
}

// ─── UserHistoryCell ──────────────────────────────────────────────────────────

/// Nutzer-Eingabe-Zelle mit `"> "`-Präfix und wortweisem Wrapping.
///
/// # Beschreibung
/// Speichert den Rohtext der Nutzereingabe. Bei `display_lines(width)` wird der Text
/// zunächst mit [`wrap_plain`] umbrochen; die erste Zeile erhält den Präfix `"> "`,
/// Folgezeilen werden mit entsprechendem Leerzeichen-Einzug versehen, um die
/// visuelle Ausrichtung zu erhalten.
///
/// # Felder
/// - `text` (`String`): Rohtext der Nutzereingabe.
///
/// # Spec-Referenz
/// `docs/design/tui-architecture.md`.
#[derive(Debug)]
pub(crate) struct UserHistoryCell {
    /// Rohtext der Nutzereingabe vor der Darstellung.
    pub text: String,
}

impl HistoryCell for UserHistoryCell {
    /// Rendert den Nutzertext mit `"> "`-Präfix und wortweisem Wrapping.
    ///
    /// # Beschreibung
    /// Der effektive Textbereich ist `width.saturating_sub(2)` Spalten breit, um
    /// Platz für den `"> "`-Präfix zu schaffen. Folgezeilen erhalten zwei führende
    /// Leerzeichen als Einzug. Leerer Text ergibt genau eine Zeile mit `"> "`.
    ///
    /// # Argumente
    /// - `width` (`u16`): Gesamtbreite in Spalten (inklusive Präfix).
    ///
    /// # Rückgabe
    /// Liste der darstellbaren Zeilen beginnend mit `"> <erster Textabschnitt>"`.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        let prefix_len = 2_u16;
        let text_width = width.saturating_sub(prefix_len).max(1);
        let user_style = style::user_style(theme);
        let text = sanitize_display(&crate::assistant_instruction::shown(
            crate::i18n::current_language(),
            &self.text,
        ));

        if text.is_empty() {
            return vec![Line::from(vec![Span::styled("> ", user_style)])];
        }

        let wrapped = wrap_plain(&text, text_width);
        wrapped
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let raw_content: String = line
                    .spans
                    .into_iter()
                    .map(|s| s.content.into_owned())
                    .collect();
                let prefix_span = if i == 0 {
                    Span::styled("> ", user_style)
                } else {
                    Span::raw("  ")
                };
                Line::from(vec![prefix_span, Span::raw(raw_content)])
            })
            .collect()
    }
}

// ─── AssistantHistoryCell ─────────────────────────────────────────────────────

/// Finalisierte Assistenten-Antwort mit Re-Render-on-Resize.
///
/// # Beschreibung
/// Speichert den Quelltext der Antwort als `String`. Bei jedem `display_lines(width)`-
/// Aufruf wird der Text neu umbrochen — dadurch passt sich die Darstellung korrekt an
/// unterschiedliche Terminalbreiten an (z.B. nach einem Resize-Event). Der Text
/// wird als Markdown gerendert ([`crate::markdown::render_markdown`]) und
/// anschließend stilerhaltend wortweise umbrochen.
///
/// # Felder
/// - `source` (`String`): Quelltext der Assistenten-Antwort.
///
/// # Nebenläufigkeit
/// Lesen auf `source` ist nebenläufig sicher; [`Send`] + [`Sync`] sind ableitbar,
/// da `String` beide Bounds erfüllt.
///
/// # Spec-Referenz
/// `docs/design/tui-architecture.md`
/// ("`AgentMarkdownCell { source }` — Re-rendert bei jeder `display_lines(width)`-Anfrage").
#[derive(Debug)]
pub(crate) struct AssistantHistoryCell {
    /// Quelltext der Assistenten-Antwort; wird bei jedem Render neu umbrochen.
    pub source: String,
}

impl HistoryCell for AssistantHistoryCell {
    fn immutable_source_len(&self) -> Option<usize> {
        Some(self.source.len())
    }

    /// Rendert den Quelltext als Markdown (Überschriften, Listen, Code mit
    /// Hervorhebung, Tabellen, Links — siehe [`crate::markdown`]) und setzt
    /// einen `» `-Präfix auf die erste Zeile (Folgezeilen: `  `), damit
    /// Assistenten-Antworten visuell klar von Nutzer-Zeilen (`> `-Präfix, grün)
    /// unterschieden werden können. Das Umbrechen übernimmt der Verlauf
    /// (`Paragraph` mit `Wrap`).
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        let assistant_style = style::assistant_style(theme);
        let text_width = usize::from(width.saturating_sub(2).max(1));
        let mut lines: Vec<Line<'static>> = crate::markdown::render_markdown(&self.source, theme)
            .into_iter()
            .flat_map(|line| wrap_styled(line, text_width))
            .collect();
        if lines.is_empty() {
            lines.push(Line::raw(" "));
        }
        lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let prefix_span = if i == 0 {
                    Span::styled("» ", assistant_style)
                } else {
                    Span::raw("  ")
                };
                let mut spans = Vec::with_capacity(line.spans.len() + 1);
                spans.push(prefix_span);
                spans.extend(line.spans);
                Line::from(spans).style(line.style)
            })
            .collect()
    }
}

/// Bricht eine gestylte Zeile wortweise auf `width` Spalten um und erhält
/// dabei die Styles der einzelnen Spans. Wörter, die allein breiter sind als
/// `width`, werden hart geteilt. Auch von [`crate::reasoning_cell`] genutzt
/// (PL-97 R1), damit Reasoning-Körper genau wie Assistenten-Antworten umbrechen.
pub(crate) fn wrap_styled(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    let width = width.max(1);
    let line_style = line.style;
    let total: usize = line
        .spans
        .iter()
        .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    if total <= width {
        return vec![line];
    }
    // Tokens: (Text, Style, ist Leerraum)
    let mut tokens: Vec<(String, ratatui::style::Style, bool)> = Vec::new();
    for span in &line.spans {
        let mut current = String::new();
        let mut current_ws: Option<bool> = None;
        for ch in span.content.chars() {
            let ws = ch == ' ';
            if current_ws.is_some_and(|prev| prev != ws) {
                tokens.push((
                    std::mem::take(&mut current),
                    span.style,
                    current_ws == Some(true),
                ));
            }
            current.push(ch);
            current_ws = Some(ws);
        }
        if !current.is_empty() {
            tokens.push((current, span.style, current_ws == Some(true)));
        }
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    let flush = |spans: &mut Vec<Span<'static>>, out: &mut Vec<Line<'static>>, used: &mut usize| {
        out.push(Line::from(std::mem::take(spans)).style(line_style));
        *used = 0;
    };
    for (text, span_style, is_ws) in tokens {
        let token_width = unicode_width::UnicodeWidthStr::width(text.as_str());
        if is_ws {
            // Leerraum am Zeilenumbruch entfällt.
            if used > 0 && used + token_width <= width {
                spans.push(Span::styled(text, span_style));
                used += token_width;
            } else if used > 0 {
                flush(&mut spans, &mut out, &mut used);
            }
            continue;
        }
        if used + token_width <= width {
            spans.push(Span::styled(text, span_style));
            used += token_width;
            continue;
        }
        if used > 0 && token_width <= width {
            flush(&mut spans, &mut out, &mut used);
            spans.push(Span::styled(text, span_style));
            used = token_width;
            continue;
        }
        // Split an overlong word only at extended grapheme boundaries.
        let mut chunk = String::new();
        for grapheme in text.graphemes(true) {
            let cw = UnicodeWidthStr::width(grapheme);
            if used + cw > width && used > 0 {
                if !chunk.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut chunk), span_style));
                }
                flush(&mut spans, &mut out, &mut used);
            }
            chunk.push_str(grapheme);
            used += cw;
        }
        if !chunk.is_empty() {
            spans.push(Span::styled(chunk, span_style));
        }
    }
    if !spans.is_empty() || out.is_empty() {
        out.push(Line::from(spans).style(line_style));
    }
    out
}

// ─── ReasoningHistoryCell ─────────────────────────────────────────────────────

/// Zeigt eine Reasoning-Zusammenfassung des Modells an — als lesbarer
/// Nachrichtenblock, ein- oder ausgeklappt (PL-97 R1).
///
/// # Beschreibung
/// Wird bei `TurnEvent::ItemAdded { item: TurnItem::Reasoning(..), .. }`
/// erzeugt. Gerendert wird über [`crate::reasoning_cell::display_lines`]:
/// eine Kopfzeile `∴ Reasoning` (gedimmt, optional gefolgt von der Herkunft
/// `[rolle]`) und darunter der Körper als Markdown (wie Assistenten-
/// Antworten: Überschriften, Listen, Code-Zäune, Tabellen) in der normalen
/// Textfarbe des Themes mit gedimmter Randspalte `│ `.
///
/// Eingeklappt sind nur Kopfzeile, erste Körperzeile und der Hinweis
/// `"… (N Zeilen · Ctrl+O)"` sichtbar, wobei `N` die Zahl der Körperzeilen
/// bei der aktuellen Breite ist. Passt der Körper in eine Zeile, entfällt
/// der Hinweis. Den Startzustand bestimmt `app.rs` nach `[tui] reasoning`
/// (`message` → ausgeklappt, `collapsed` → eingeklappt) über
/// [`ReasoningHistoryCell::with_expanded`]; umgeschaltet wird genau wie bei
/// [`ToolCell`] über [`ReasoningHistoryCell::set_expanded`] — geteilt über
/// [`SharedReasoningCell`], damit `app.rs` (Ctrl+O) den Zustand einer bereits
/// in den Verlauf geschobenen Zelle umschalten kann.
///
/// # Felder
/// - `summary` (`String`): Zusammengefasster Denkprozess-Text (die Einträge
///   aus `ReasoningItem::summary_text`, mit Leerzeilen zu Absätzen verbunden).
/// - `expanded` (`bool`): Nutzer-Umschalter (Ctrl+O); `new` startet mit `false`.
/// - `origin` (`Option<String>`): Rolle des Agenten, von dem das Reasoning
///   stammt (z. B. ein Kind-Agent); `None` für den Hauptagenten.
///
/// # Spec-Referenz
/// Welle 3 — Verdrahtung von `TurnEvent::ItemAdded(Reasoning)` in
/// `app.rs::run_loop`; Runde 2 / Welle 2 — einklappbares Reasoning;
/// PL-97 R1 — lesbarer Nachrichtenblock.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReasoningHistoryCell {
    /// Locale of this generated historical presentation. Never inferred from text.
    pub(crate) language: UiLanguage,
    /// Zusammengefasster Denkprozess-Text.
    pub summary: String,
    /// Nutzer-Umschalter (Ctrl+O): `true` zeigt den vollständigen Text.
    pub expanded: bool,
    /// Rolle des Ursprungs-Agenten (roh, unsanitisiert); `None` = Hauptagent.
    pub origin: Option<String>,
}

/// Geteilte Reasoning-Zelle (`Arc<Mutex<ReasoningHistoryCell>>`).
///
/// # Beschreibung
/// Analog zu [`SharedToolCell`]: `app.rs` schiebt `Box::new(Arc::clone(&cell))`
/// in den Verlauf (siehe `impl HistoryCell for SharedReasoningCell`) und hält
/// eine zweite Referenz, um den Ausklapp-Zustand per Ctrl+O zu schreiben.
pub(crate) type SharedReasoningCell = Arc<Mutex<ReasoningHistoryCell>>;

impl ReasoningHistoryCell {
    /// Erzeugt eine eingeklappte Reasoning-Zelle ohne Herkunftskennung.
    ///
    /// # Argumente
    /// - `summary` (`impl Into<String>`): Zusammengefasster Denkprozess-Text.
    pub(crate) fn new(summary: impl Into<String>) -> Self {
        Self {
            language: crate::i18n::current_language(),
            summary: summary.into(),
            expanded: false,
            origin: None,
        }
    }

    /// Versieht die Zelle mit der Rolle des Ursprungs-Agenten (Builder).
    ///
    /// # Argumente
    /// - `role` (`&str`): Rolle, z. B. `"explorer"`. Leer bzw. nur aus
    ///   Leerraum bestehend entfernt die Herkunft wieder.
    ///
    /// # Rückgabe
    /// Die Zelle mit gesetzter (bzw. entfernter) Herkunft; gerendert als
    /// gedimmtes `"[rolle]"` hinter der Kopfzeile `∴ Reasoning`.
    #[must_use]
    pub(crate) fn with_origin(mut self, role: &str) -> Self {
        let trimmed = role.trim();
        self.origin = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        };
        self
    }

    /// Setzt den Startzustand (Builder): `[tui] reasoning = "message"`
    /// startet ausgeklappt, `"collapsed"` eingeklappt (PL-97 R1).
    ///
    /// # Argumente
    /// - `expanded` (`bool`): `true` zeigt den vollständigen Körper.
    #[must_use]
    pub(crate) fn with_expanded(mut self, expanded: bool) -> Self {
        self.expanded = expanded;
        self
    }

    /// Setzt den Ausklapp-Zustand direkt (Ctrl+O) — dieselbe Semantik wie
    /// [`ToolCell::set_expanded`]: der Aufrufer liest den vorherigen Zustand
    /// über [`ReasoningHistoryCell::is_expanded`] und schreibt hier nur.
    pub(crate) fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
    }

    /// Liefert den aktuellen Ausklapp-Zustand.
    #[must_use]
    pub(crate) fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// Erzeugt die geteilte Variante dieser Zelle (siehe [`SharedReasoningCell`]).
    #[must_use]
    pub(crate) fn into_shared(self) -> SharedReasoningCell {
        Arc::new(Mutex::new(self))
    }
}

impl HistoryCell for ReasoningHistoryCell {
    /// Rendert Kopfzeile `∴ Reasoning` (+ optionale Herkunft `[rolle]`) und
    /// den Markdown-Körper mit Randspalte `│ ` über
    /// [`crate::reasoning_cell::display_lines`]; eingeklappt nur Kopfzeile,
    /// erste Körperzeile und `"… (N Zeilen · Ctrl+O)"`.
    ///
    /// # Argumente
    /// - `width` (`u16`): Gesamtbreite in Spalten (inklusive Randspalte).
    ///
    /// # Rückgabe
    /// Liste der darstellbaren Zeilen beginnend mit `"∴ Reasoning"`.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        with_language(self.language, || self.localized_lines(width, theme))
    }
}

impl ReasoningHistoryCell {
    fn localized_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        crate::reasoning_cell::display_lines(
            &self.summary,
            self.origin.as_deref(),
            self.expanded,
            width,
            theme,
        )
    }
}

impl HistoryCell for SharedReasoningCell {
    /// Delegiert an die geteilte [`ReasoningHistoryCell`]; ein vergifteter
    /// Lock ergibt eine sichtbare Hinweiszeile statt eines Panics.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        match self.lock() {
            Ok(guard) => guard.display_lines(width, theme),
            Err(_) => vec![Line::from(Span::styled(
                tr(
                    "history.reasoning_lock",
                    "⚠ Reasoning cell unreadable (poisoned lock)",
                ),
                style::warning_style(theme),
            ))],
        }
    }
}

// ─── SubAgentCell ─────────────────────────────────────────────────────────────

/// Terminal-column budget for the child task preview; clipped at grapheme boundaries.
const SUBAGENT_QUESTION_PREVIEW_COLUMNS: usize = 80;

/// Obergrenze für die angezeigte Kind-Kennung in [`SubAgentCell`].
///
/// Kurz genug, dass die Zeile nicht von der ID beherrscht wird, lang genug, um
/// gleichzeitig laufende Kinder derselben Rolle auseinanderzuhalten.
const SUBAGENT_CHILD_ID_PREVIEW_COLUMNS: usize = 12;

/// Kürzt eine Kind-Kennung auf ihr **Ende** statt auf ihren Anfang.
///
/// # Beschreibung
/// Kind-Kennungen sind typischerweise gleich lang und teilen sich einen
/// Präfix (`child-explorer-1`, `child-explorer-2` …). Vorne zu kürzen macht sie
/// deshalb ununterscheidbar — genau das, wozu die Kennung in der Zeile steht.
/// Der unterscheidende Teil sitzt am Ende, also bleibt das Ende stehen und der
/// Anfang wird durch `…` ersetzt.
///
/// # Argumente
/// - `id` (`&str`): die vollständige Kennung.
/// - `max_chars` (`usize`): Terminal-column budget, including the ellipsis.
///
/// # Rückgabe
/// Die Kennung, falls sie kurz genug ist; sonst `…` gefolgt von ihren letzten
/// the remaining display columns. Extended grapheme clusters remain intact.
fn truncate_id_tail(id: &str, max_chars: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    if UnicodeWidthStr::width(id) <= max_chars {
        return id.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut used = 1;
    let mut tail = Vec::new();
    for g in id.graphemes(true).rev() {
        let w = UnicodeWidthStr::width(g);
        if used + w > max_chars {
            break;
        }
        used += w;
        tail.push(g);
    }
    format!("…{}", tail.into_iter().rev().collect::<String>())
}

/// Laufzeitstatus eines Sub-Agenten innerhalb einer [`SubAgentCell`].
///
/// # Beschreibung
/// `Running` gilt ab `TurnEvent::ChildSpawned` bis zum Empfang des
/// zugehörigen `TurnEvent::ChildCompleted`. `outcome` in `Done` ist die
/// Kurzform aus `TurnEvent::ChildCompleted` (`"completed"`,
/// `"budget_exceeded"`, `"cancelled"`, `"failed"`); nur `"completed"` gilt
/// als Erfolg (grüner `"✓ "`-Präfix), jeder andere Wert als Fehlschlag
/// (roter `"✗ "`-Präfix).
///
/// # Spec-Referenz
/// AP W5-01 — `harw-protocol/src/events.rs::TurnEvent::{ChildSpawned,
/// ChildProgress, ChildCompleted}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubAgentStatus {
    /// Kind läuft noch; `tool_calls`/`tokens` der besitzenden [`SubAgentCell`]
    /// werden über [`SubAgentCell::apply_progress`] laufend aktualisiert.
    Running,
    /// Kind ist terminiert.
    Done {
        /// Kurzform des Ergebnisses (siehe Typdokumentation oben).
        outcome: String,
        /// Laufzeit des Kindes in Millisekunden.
        duration_ms: u64,
    },
}

/// Zeigt einen laufenden oder beendeten Sub-Agenten (Kind-Session) an.
///
/// # Beschreibung
/// Wird bei `TurnEvent::ChildSpawned` erzeugt und für dasselbe Kind bei
/// jedem folgenden `TurnEvent::ChildProgress` / `TurnEvent::ChildCompleted`
/// **in derselben Zelleninstanz** über [`SubAgentCell::apply_progress`] bzw.
/// [`SubAgentCell::apply_completion`] aktualisiert — ein Kind erzeugt drei
/// Events nacheinander, nicht drei Zellen. Rendert Rolle, gekürzte
/// Frage/Auftrag, Status (laufend / fertig / gescheitert), Tool-Aufruf-Zahl
/// und verbrauchte Token in einer wortweise umgebrochenen Zeile.
///
/// # Felder
/// - `child_id` (`String`): Bezeichner des Kindes (`SessionId::as_str()`);
///   dient dem Aufrufer zur Zuordnung eingehender `ChildProgress`/
///   `ChildCompleted`-Events auf die richtige Zelleninstanz.
/// - `role` (`String`): Rolle des Kindes (z. B. `"explorer"`).
/// - `question` (`Option<String>`): Auftrag/Frage an das Kind, `None` wenn
///   keine mitgegeben wurde.
/// - `tool_calls` (`u32`): Bisherige Anzahl ausgeführter Tool-Aufrufe.
/// - `tokens` (`u64`): Bisher verbrauchte Token.
/// - `status` ([`SubAgentStatus`]): Laufzeitstatus.
///
/// # Aktualisierbarkeit (Abweichung vom Bestandsmuster)
/// `history_cell.rs` kannte vor diesem AP kein Muster für nachträglich
/// veränderte Zellen — alle bisherigen Zellen sind unveränderlich und werden
/// einmalig konstruiert. Diese Zelle bietet daher die inhärenten Methoden
/// [`SubAgentCell::apply_progress`] und [`SubAgentCell::apply_completion`]
/// an. Der Aufrufer muss die konkrete `SubAgentCell`-Instanz (nicht nur
/// `Box<dyn HistoryCell>`) referenzierbar halten, um sie aufzurufen (z. B.
/// über einen nach `child_id` indizierten Seitenkanal), da [`HistoryCell`]
/// kein Downcasting anbietet.
///
/// # Spec-Referenz
/// AP W5-01 — `harw-protocol/src/events.rs::TurnEvent::{ChildSpawned,
/// ChildProgress, ChildCompleted}`.
#[derive(Debug)]
pub(crate) struct SubAgentCell {
    /// Locale of this generated historical presentation. Never inferred from text.
    pub(crate) language: UiLanguage,
    /// Bezeichner des Kindes (`SessionId::as_str()`).
    pub child_id: String,
    /// Rolle des Kindes.
    pub role: String,
    /// Auftrag/Frage an das Kind, `None` wenn keine mitgegeben wurde.
    pub question: Option<String>,
    /// Bisherige Anzahl ausgeführter Tool-Aufrufe.
    pub tool_calls: u32,
    /// Bisher verbrauchte Token.
    pub tokens: u64,
    /// Laufzeitstatus.
    pub status: SubAgentStatus,
}

impl SubAgentCell {
    /// Aktualisiert Tool-Aufruf-Zahl und Token-Verbrauch bei
    /// `TurnEvent::ChildProgress`.
    ///
    /// # Argumente
    /// - `tool_calls` (`u32`): neue Gesamtzahl ausgeführter Tool-Aufrufe.
    /// - `tokens` (`u64`): neue Gesamtzahl verbrauchter Token.
    ///
    /// # Beispiele
    /// ```ignore
    /// use harw_tui::history_cell::{SubAgentCell, SubAgentStatus};
    /// let mut cell = SubAgentCell {
    ///     child_id: "child-1".to_owned(),
    ///     role: "explorer".to_owned(),
    ///     question: None,
    ///     tool_calls: 0,
    ///     tokens: 0,
    ///     status: SubAgentStatus::Running,
    /// };
    /// cell.apply_progress(3, 128);
    /// assert_eq!(cell.tool_calls, 3);
    /// ```
    pub(crate) fn apply_progress(&mut self, tool_calls: u32, tokens: u64) {
        self.tool_calls = tool_calls;
        self.tokens = tokens;
    }

    /// Markiert das Kind als terminiert bei `TurnEvent::ChildCompleted`.
    ///
    /// # Argumente
    /// - `outcome` (`impl Into<String>`): Kurzform des Ergebnisses
    ///   (`"completed"`, `"budget_exceeded"`, `"cancelled"`, `"failed"`).
    /// - `duration_ms` (`u64`): Laufzeit des Kindes in Millisekunden.
    ///
    /// # Beispiele
    /// ```ignore
    /// use harw_tui::history_cell::{SubAgentCell, SubAgentStatus};
    /// let mut cell = SubAgentCell {
    ///     child_id: "child-1".to_owned(),
    ///     role: "explorer".to_owned(),
    ///     question: None,
    ///     tool_calls: 2,
    ///     tokens: 64,
    ///     status: SubAgentStatus::Running,
    /// };
    /// cell.apply_completion("completed", 512);
    /// assert_eq!(cell.status, SubAgentStatus::Done { outcome: "completed".to_owned(), duration_ms: 512 });
    /// ```
    pub(crate) fn apply_completion(&mut self, outcome: impl Into<String>, duration_ms: u64) {
        self.status = SubAgentStatus::Done {
            outcome: outcome.into(),
            duration_ms,
        };
    }
}

impl HistoryCell for SubAgentCell {
    /// Rendert Rolle, gekürzte Frage, Status, Tool-Aufruf-Zahl und Token in
    /// einer Zeile mit statusabhängigem Präfix (`"▶ "` laufend, `"✓ "`
    /// fertig, `"✗ "` gescheitert) und wortweisem Wrapping.
    ///
    /// # Argumente
    /// - `width` (`u16`): Gesamtbreite in Spalten (inklusive Präfix).
    ///
    /// # Rückgabe
    /// Liste der darstellbaren Zeilen beginnend mit dem Status-Präfix.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        with_language(
            if self.status == SubAgentStatus::Running {
                crate::i18n::current_language()
            } else {
                self.language
            },
            || self.localized_lines(width, theme),
        )
    }
}

impl SubAgentCell {
    fn localized_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        let prefix_len = 2_u16;
        let text_width = width.saturating_sub(prefix_len).max(1);

        let question_display = match &self.question {
            Some(q) if !q.is_empty() => sanitize_inline(&crate::status_line::fit_width(
                q,
                SUBAGENT_QUESTION_PREVIEW_COLUMNS,
            )),
            _ => tr("history.no_task", "(no task supplied)").to_owned(),
        };

        let (glyph, cell_style, status_text) = match &self.status {
            SubAgentStatus::Running => (
                "▶ ",
                style::tool_style(theme),
                tr("history.running", "running").to_owned(),
            ),
            SubAgentStatus::Done {
                outcome,
                duration_ms,
            } if outcome == "completed" => (
                "✓ ",
                style::success_style(theme),
                message!(
                    "history.done",
                    "done ({duration}ms)",
                    duration = duration_ms
                ),
            ),
            SubAgentStatus::Done {
                outcome,
                duration_ms,
            } => (
                "✗ ",
                style::error_style(theme),
                message!(
                    "history.failed",
                    "failed: {outcome} ({duration}ms)",
                    outcome = sanitize_inline(outcome),
                    duration = duration_ms
                ),
            ),
        };

        // Die Kind-Kennung gehört sichtbar in die Zeile: bei einem Fan-out
        // laufen mehrere Kinder derselben Rolle gleichzeitig, und vier Zeilen
        // „explorer: …" wären nicht auseinanderzuhalten. Gekürzt wird am
        // **Anfang** (`truncate_id_tail`), weil Kennungen sich am Ende
        // unterscheiden — eine Kürzung von hinten machte sie wieder gleich.
        let text = message!(
            "history.agent",
            "{role} [{child}]: {question} — {status} · {tools} tools · {tokens} tokens",
            role = sanitize_inline(&self.role),
            child = sanitize_inline(&truncate_id_tail(
                &self.child_id,
                SUBAGENT_CHILD_ID_PREVIEW_COLUMNS
            )),
            question = question_display,
            status = status_text,
            tools = self.tool_calls,
            tokens = self.tokens
        );

        let wrapped = wrap_plain(&text, text_width);
        wrapped
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let raw: String = line
                    .spans
                    .into_iter()
                    .map(|s| s.content.into_owned())
                    .collect();
                let prefix_span = if i == 0 {
                    Span::styled(glyph, cell_style)
                } else {
                    Span::raw("  ")
                };
                Line::from(vec![prefix_span, Span::raw(raw)])
            })
            .collect()
    }
}

// ─── PlanGraphCell ────────────────────────────────────────────────────────────

/// Obergrenze der in [`PlanGraphCell`] gleichzeitig dargestellten
/// Plan-Knoten. Bei mehr Knoten werden die überzähligen abgeschnitten und
/// ihre Anzahl in einer Sammelzeile genannt (siehe
/// [`PlanGraphCell::display_lines`]).
const PLAN_GRAPH_MAX_NODES: usize = 25;

/// Terminal-column budget for each objective preview; clipped at grapheme boundaries.
const PLAN_GRAPH_OBJECTIVE_PREVIEW_COLUMNS: usize = 48;

/// Höchstzahl der in der Delta-Darstellung einzeln gezeigten geänderten
/// Knoten; darüber nennt eine Sammelzeile den Rest (R18 F4).
const PLAN_GRAPH_MAX_CHANGED: usize = 5;

/// Breite des Fortschrittsbalkens in Zeichen.
const PLAN_GRAPH_PROGRESS_BAR_CHARS: usize = 10;

/// Zeigt eine kompakte Übersicht eines `harw_plan::Plan` an.
///
/// # Beschreibung
/// Rendert je Knoten eine Zeile mit ID, Art (`PlanNodeKind`), Status
/// (`PlanNodeStatus`), Welle und gekürztem Ziel. Die Zeile ist vollständig
/// in einer statusabhängigen Farbe eingefärbt (nicht nur ein Präfix-Glyph
/// wie bei den übrigen Zellen dieses Moduls), damit fertige (grün),
/// blockierte (rot) und bereite (Akzentfarbe, fett) Knoten auf einen Blick
/// optisch unterscheidbar sind; laufende Knoten erhalten eine Warnfarbe,
/// Entwurfs-/terminale Knoten (`Draft`, `Superseded`, `Invalidated`) eine
/// gedimmte Farbe.
///
/// Zwei Formen (R18 F4, vorher druckte jeder `plan step` alle 95 Knoten
/// neu):
/// - **Vollbild** ([`PlanGraphCell::full`], erster gezeigter Stand eines
///   Plans): Knotenliste, eingeklappt höchstens [`PLAN_GRAPH_MAX_NODES`]
///   Knoten plus Sammelzeile mit der Zahl der ausgelassenen Knoten.
/// - **Delta** ([`PlanGraphCell::delta`], jeder weitere Stand desselben
///   Plans): eingeklappt nur eine Fortschrittszeile und die gegenüber dem
///   vorigen Stand geänderten Knoten; die vollständige Liste erst
///   ausgeklappt (Ctrl+O, [`PlanGraphCell::set_expanded`]).
///
/// Ausgeklappt zeigen beide Formen alle Knoten.
///
/// # Felder
/// - `plan` (`harw_plan::Plan`): der darzustellende Plan.
/// - `changed` (`Option<Vec<TaskId>>`): `None` = Vollbild; `Some` = Delta mit
///   den geänderten bzw. neuen Knoten in Plan-Reihenfolge.
/// - `removed` (`usize`): im Delta entfernte Knoten.
/// - `expanded` (`bool`): Nutzer-Umschalter (Ctrl+O).
///
/// # Spec-Referenz
/// AP W5-01 — `harw-plan/src/types.rs::{Plan, PlanNode, PlanNodeStatus,
/// PlanNodeKind}`; R18 F4.
#[derive(Debug, Clone)]
pub(crate) struct PlanGraphCell {
    /// Locale of this generated historical presentation. Never inferred from text.
    pub(crate) language: UiLanguage,
    /// Der darzustellende Plan.
    pub plan: Plan,
    /// Geänderte Knoten gegenüber dem vorigen Stand; `None` = Vollbild.
    pub changed: Option<Vec<TaskId>>,
    /// Zahl der gegenüber dem vorigen Stand entfernten Knoten.
    pub removed: usize,
    /// Nutzer-Umschalter (Ctrl+O): `true` zeigt alle Knoten.
    pub expanded: bool,
}

/// Geteilte Plan-Zelle (`Arc<Mutex<PlanGraphCell>>`), damit `app.rs` sie
/// per Ctrl+O auf-/zuklappen kann (wie [`SharedReasoningCell`]).
pub(crate) type SharedPlanGraphCell = Arc<Mutex<PlanGraphCell>>;

impl PlanGraphCell {
    /// Vollbild eines erstmals gezeigten Plans.
    #[must_use]
    pub(crate) fn full(plan: Plan) -> Self {
        Self {
            language: crate::i18n::current_language(),
            plan,
            changed: None,
            removed: 0,
            expanded: false,
        }
    }

    /// Delta gegenüber `previous`.
    ///
    /// # Beschreibung
    /// Ist `previous` ein anderer Plan (andere ID), entsteht ein Vollbild.
    /// Sonst gilt ein Knoten als geändert, wenn er neu ist oder sich Status,
    /// Art, Welle, Ziel oder die Zahl der Belege unterscheiden.
    #[must_use]
    pub(crate) fn delta(previous: &Plan, plan: Plan) -> Self {
        if previous.id != plan.id {
            return Self::full(plan);
        }
        let changed: Vec<TaskId> = plan
            .nodes
            .iter()
            .filter(|node| {
                previous
                    .nodes
                    .iter()
                    .find(|old| old.id == node.id)
                    .is_none_or(|old| {
                        old.status != node.status
                            || old.kind != node.kind
                            || old.wave != node.wave
                            || old.objective != node.objective
                            || old.evidence.len() != node.evidence.len()
                    })
            })
            .map(|node| node.id.clone())
            .collect();
        let removed = previous
            .nodes
            .iter()
            .filter(|old| !plan.nodes.iter().any(|node| node.id == old.id))
            .count();
        Self {
            language: crate::i18n::current_language(),
            plan,
            changed: Some(changed),
            removed,
            expanded: false,
        }
    }

    /// Setzt den Ausklapp-Zustand (Ctrl+O).
    pub(crate) fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
    }

    /// Liefert den Ausklapp-Zustand.
    #[must_use]
    pub(crate) fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// Erzeugt die geteilte Variante (siehe [`SharedPlanGraphCell`]).
    #[must_use]
    pub(crate) fn into_shared(self) -> SharedPlanGraphCell {
        Arc::new(Mutex::new(self))
    }

    /// Fortschrittszeile: `Plan <id> @<rev> · ▰▰▱▱ 3/10 erledigt (30 %)`.
    fn progress_text(&self) -> String {
        let total = self.plan.nodes.len();
        let done = self
            .plan
            .nodes
            .iter()
            .filter(|node| node.status == PlanNodeStatus::Completed)
            .count();
        let percent = (done * 100).checked_div(total).unwrap_or(0);
        let filled = (done * PLAN_GRAPH_PROGRESS_BAR_CHARS)
            .checked_div(total)
            .unwrap_or(0);
        let bar = format!(
            "{}{}",
            "▰".repeat(filled),
            "▱".repeat(PLAN_GRAPH_PROGRESS_BAR_CHARS.saturating_sub(filled))
        );
        message!(
            "activity_chrome.progress",
            "Plan {id} @{revision} · {bar} {done}/{total} done ({percent} %)",
            id = sanitize_inline(self.plan.id.as_str()),
            revision = self.plan.revision,
            bar = bar,
            done = done,
            total = total,
            percent = percent
        )
    }

    /// Hängt die Zeilen eines Knotens statusgefärbt und umgebrochen an.
    fn push_node(
        lines: &mut Vec<Line<'static>>,
        node: &PlanNode,
        text_width: u16,
        theme: style::Theme,
    ) {
        let node_style = match node.status {
            PlanNodeStatus::Completed => style::success_style(theme),
            PlanNodeStatus::Blocked => style::error_style(theme),
            PlanNodeStatus::Ready => style::selected_style(theme),
            PlanNodeStatus::InProgress => style::warning_style(theme),
            PlanNodeStatus::Draft | PlanNodeStatus::Superseded | PlanNodeStatus::Invalidated => {
                style::dim_style(theme)
            }
        };

        let wave_display = node
            .wave
            .map(|w| w.to_string())
            .unwrap_or_else(|| "–".to_owned());
        let objective_preview = sanitize_inline(&crate::status_line::fit_width(
            &node.objective,
            PLAN_GRAPH_OBJECTIVE_PREVIEW_COLUMNS,
        ));
        let node_text = message!(
            "activity_chrome.node",
            "{id} · {kind} · {status} · Wave {wave} · {objective}",
            id = sanitize_inline(node.id.as_ref()),
            kind = plan_node_kind_text(node.kind),
            status = plan_node_status_text(node.status),
            wave = wave_display,
            objective = objective_preview
        );
        let wrapped = wrap_plain(&node_text, text_width);

        for (i, line) in wrapped.into_iter().enumerate() {
            let raw: String = line
                .spans
                .into_iter()
                .map(|s| s.content.into_owned())
                .collect();
            let content = if i == 0 {
                format!("● {raw}")
            } else {
                format!("  {raw}")
            };
            lines.push(Line::from(Span::styled(content, node_style)));
        }
    }
}

impl HistoryCell for PlanGraphCell {
    /// Rendert Vollbild bzw. Delta (siehe Typdokumentation).
    ///
    /// # Argumente
    /// - `width` (`u16`): Gesamtbreite in Spalten (inklusive Glyph-Präfix).
    ///
    /// # Rückgabe
    /// Liste der darstellbaren Zeilen; enthält bei einem leeren Plan genau
    /// eine gedimmte Platzhalterzeile statt einer leeren Liste.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        with_language(self.language, || self.localized_lines(width, theme))
    }
}

impl PlanGraphCell {
    fn localized_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        let prefix_len = 2_u16;
        let text_width = width.saturating_sub(prefix_len).max(1);
        let dim = style::dim_style(theme);
        let mut lines: Vec<Line<'static>> = Vec::new();
        let total = self.plan.nodes.len();

        if let (Some(changed), false) = (&self.changed, self.expanded) {
            for piece in wrap_plain(&self.progress_text(), width.max(1)) {
                let raw: String = piece.spans.iter().map(|s| s.content.as_ref()).collect();
                lines.push(Line::from(Span::styled(raw, dim)));
            }
            let changed_nodes: Vec<&PlanNode> = self
                .plan
                .nodes
                .iter()
                .filter(|node| changed.contains(&node.id))
                .collect();
            for node in changed_nodes.iter().take(PLAN_GRAPH_MAX_CHANGED) {
                Self::push_node(&mut lines, node, text_width, theme);
            }
            let mut notes: Vec<String> = Vec::new();
            if changed_nodes.len() > PLAN_GRAPH_MAX_CHANGED {
                notes.push(message!(
                    "activity_chrome.changed",
                    "{count} more changed nodes",
                    count = changed_nodes.len() - PLAN_GRAPH_MAX_CHANGED
                ));
            }
            if changed_nodes.is_empty() {
                notes.push(tr("activity_chrome.unchanged", "no node changes").to_owned());
            }
            if self.removed > 0 {
                notes.push(message!(
                    "activity_chrome.removed",
                    "{count} nodes removed",
                    count = self.removed
                ));
            }
            notes.push(message!(
                "activity_chrome.expand",
                "{count} nodes · ctrl+o to expand",
                count = total
            ));
            let note = format!("… {}", notes.join(" · "));
            for piece in wrap_plain(&note, width.max(1)) {
                let raw: String = piece.spans.iter().map(|s| s.content.as_ref()).collect();
                lines.push(Line::from(Span::styled(raw, dim)));
            }
            return lines;
        }

        if self.changed.is_some() {
            // Ausgeklapptes Delta: Fortschritt vor der vollständigen Liste.
            lines.push(Line::from(Span::styled(self.progress_text(), dim)));
        }
        let visible = if self.expanded {
            total
        } else {
            total.min(PLAN_GRAPH_MAX_NODES)
        };
        for node in self.plan.nodes.iter().take(visible) {
            Self::push_node(&mut lines, node, text_width, theme);
        }

        if total > visible {
            let elided = total - visible;
            let note = message!(
                "activity_chrome.hidden",
                "… {count} more nodes hidden ({total} total)",
                count = elided,
                total = total
            );
            lines.push(Line::from(Span::styled(note, dim)));
        }

        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                tr("activity_chrome.empty", "(no nodes in plan)"),
                dim,
            )));
        }

        lines
            .into_iter()
            .flat_map(|line| wrap_styled(line, usize::from(width.max(1))))
            .collect()
    }
}

impl HistoryCell for SharedPlanGraphCell {
    /// Delegiert an die geteilte [`PlanGraphCell`]; ein vergifteter Lock
    /// ergibt eine sichtbare Hinweiszeile statt eines Panics.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        match self.lock() {
            Ok(guard) => guard.display_lines(width, theme),
            Err(_) => vec![Line::from(Span::styled(
                tr(
                    "activity_chrome.plan_lock",
                    "⚠ Plan cell unreadable (poisoned lock)",
                ),
                style::warning_style(theme),
            ))],
        }
    }
}

// ─── ApprovalArgument ─────────────────────────────────────────────────────────
//
// Gemeinsame Zerlegung eines Werkzeugaufrufs in Schlüssel/Wert-Paare für die
// Freigabedarstellung. Die frühere Verlaufszelle, die diese Typen zusammen
// mit einer eigenen `display_lines`-Ansicht nutzte (`ApprovalPromptCell`/
// `ApprovalPromptView`), ist entfallen — die Freigabe läuft seit der
// Panel-Umstellung ausschließlich über [`crate::approval_dialog::ApprovalDialog`].
// `ApprovalArgument`/`ApprovalArgumentValue` bleiben bestehen, weil
// `approval_dialog.rs` genau diese Zerlegung weiterverwendet
// (`ApprovalArgument::from_call`), damit die Darstellung konsistent bleibt.

/// Höchstzahl umgebrochener Zeilen, die der **eingeklappte** Block der
/// übrigen Argumente in [`crate::approval_dialog::ApprovalDialog`] zeigt.
/// Darüber hinaus wird nie still gekürzt: eine Hinweiszeile nennt die Zahl
/// der ausgeblendeten Zeilen und die Taste `[v]`. Das Hauptargument (`path`
/// bei `fs.write`, `command` bei `shell.exec`) wird **nie** eingeklappt.
pub(crate) const APPROVAL_COLLAPSED_ARGUMENT_LINES: usize = 8;

/// Wert eines einzelnen Freigabe-Arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApprovalArgumentValue {
    /// JSON-Zeichenkette, bereits dekodiert (Escapes aufgelöst, **roh**).
    Text(String),
    /// Jeder andere JSON-Wert in kompakter Serialisierung.
    Json(String),
}

/// Ein Argument der Freigabefrage, aus dem JSON-Objekt des Aufrufs gelöst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalArgument {
    /// Schlüssel im Argument-Objekt (roh).
    pub key: String,
    /// Wert (roh).
    pub value: ApprovalArgumentValue,
}

impl ApprovalArgument {
    /// Zerlegt die Argumente eines Werkzeugaufrufs in Schlüssel/Wert-Paare.
    ///
    /// # Beschreibung
    /// Liest direkt aus dem vom Kern festgehaltenen `ToolCall::arguments`
    /// (`serde_json::Value`), nicht aus einer Zweit-Serialisierung. Die
    /// Reihenfolge ist die des JSON-Objekts (mit `serde_json/preserve_order`
    /// die Modellreihenfolge, sonst alphabetisch) — die Darstellung zieht das
    /// Hauptargument ohnehin nach vorn.
    ///
    /// # Argumente
    /// - `call` (`&ToolCall`): der anzuzeigende Aufruf.
    ///
    /// # Rückgabe
    /// `Some(Argumente)`, wenn die Argumente ein JSON-Objekt sind; sonst `None`
    /// (die Darstellung zeigt dann den Rohtext).
    pub(crate) fn from_call(call: &ToolCall) -> Option<Vec<Self>> {
        let object = call.arguments.as_object()?;
        Some(
            object
                .iter()
                .map(|(key, value)| Self {
                    key: key.clone(),
                    value: match value.as_str() {
                        Some(text) => ApprovalArgumentValue::Text(text.to_owned()),
                        None => ApprovalArgumentValue::Json(value.to_string()),
                    },
                })
                .collect(),
        )
    }
}

/// Setzt eine einzeilige Zeichenkette in Anführungszeichen (`"`/`\` escaped).
///
/// Genutzt von [`unknown_tool_label`] für das Klartext-Label unbekannter
/// Werkzeuge.
fn quote_approval_text(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

// ─── GoalCell ─────────────────────────────────────────────────────────────────

/// Terminal-column budget for the goal statement preview; clipped at grapheme boundaries.
const GOAL_STATEMENT_PREVIEW_COLUMNS: usize = 100;

/// Zeigt ein Goal gegen einen ausgewerteten `harw_plan::goal::GoalReport` an.
///
/// # Beschreibung
/// Rendert das gekürzte Ziel-Statement, danach eine Zusammenfassungszeile
/// (`"Kriterien: {erfüllt} von {gesamt} erfüllt ({prozent} %)"`), je eine
/// Zeile pro Akzeptanzkriterium (**1-basiert** nummeriert, erfüllt grün /
/// offen gedimmt) und — falls vorhanden — je eine rote Zeile pro verletzter
/// Invariante. Die Gesamtzahl der Kriterien ergibt sich aus
/// `criteria_met.len() + criteria_open.len()`, da `evaluate_goal` jedes
/// Kriterium genau einer der beiden Listen zuordnet.
///
/// Die Prozentanzeige rundet `coverage * 100.0` und castet nach `u32`; seit
/// Rust 1.45 sättigen `as`-Casts von Gleitkomma nach Ganzzahl `NaN` und
/// negative Werte auf `0` (kein Panic, kein `NaN` in der Anzeige) — das
/// deckt sowohl eine leere Kriterienliste (per `evaluate_goal`-Konvention
/// `coverage == 1.0`, also 100 %) als auch 0 von N erfüllten Kriterien
/// (`coverage == 0.0`, also 0 %) sicher ab.
///
/// # Felder
/// - `statement` (`String`): Ziel-Statement (`Goal::statement`).
/// - `report` (`harw_plan::goal::GoalReport`): Auswertungsergebnis aus
///   `evaluate_goal`.
///
/// # Spec-Referenz
/// AP W5-10a — `harw-plan/src/goal.rs::{GoalReport, evaluate_goal}`.
#[derive(Debug, Clone)]
pub(crate) struct GoalCell {
    /// Locale of this generated historical presentation. Never inferred from text.
    pub(crate) language: UiLanguage,
    /// Ziel-Statement (`Goal::statement`).
    pub statement: String,
    /// Auswertungsergebnis aus `evaluate_goal`.
    pub report: GoalReport,
}

impl HistoryCell for GoalCell {
    /// Rendert Ziel-Statement, Kriterien-Coverage, Einzelkriterien (1-basiert)
    /// und verletzte Invarianten.
    ///
    /// # Argumente
    /// - `width` (`u16`): Gesamtbreite in Spalten (inklusive Glyph-Präfix
    ///   der Ziel-Zeile).
    ///
    /// # Rückgabe
    /// Liste der darstellbaren Zeilen.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        with_language(self.language, || self.localized_lines(width, theme))
    }
}

impl GoalCell {
    fn localized_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        let prefix_len = 2_u16;
        let text_width = width.saturating_sub(prefix_len).max(1);
        let mut lines: Vec<Line<'static>> = Vec::new();

        let statement_preview = sanitize_inline(&crate::status_line::fit_width(
            &self.statement,
            GOAL_STATEMENT_PREVIEW_COLUMNS,
        ));
        let header_text = message!(
            "activity_chrome.goal",
            "Goal: {title}",
            title = statement_preview
        );
        let header_style = style::selected_style(theme);
        let wrapped_header = wrap_plain(&header_text, text_width);
        for (i, line) in wrapped_header.into_iter().enumerate() {
            let raw: String = line
                .spans
                .into_iter()
                .map(|s| s.content.into_owned())
                .collect();
            let prefix_span = if i == 0 {
                Span::styled("◎ ", header_style)
            } else {
                Span::raw("  ")
            };
            lines.push(Line::from(vec![prefix_span, Span::raw(raw)]));
        }

        let met_count = self.report.criteria_met.len();
        let total_count = met_count + self.report.criteria_open.len();
        // Sättigender Cast (siehe Typdokumentation): NaN/negativ → 0, kein Panic.
        let coverage_pct = (self.report.coverage * 100.0).round() as u32;
        lines.push(Line::from(Span::raw(message!(
            "activity_chrome.criteria",
            "Criteria: {met} of {total} met ({percent} %)",
            met = met_count,
            total = total_count,
            percent = coverage_pct
        ))));

        let mut criteria: Vec<(usize, bool)> = self
            .report
            .criteria_met
            .iter()
            .map(|&idx| (idx, true))
            .chain(self.report.criteria_open.iter().map(|&idx| (idx, false)))
            .collect();
        criteria.sort_by_key(|&(idx, _)| idx);
        for (idx, is_met) in criteria {
            let (label, crit_style) = if is_met {
                (
                    message!(
                        "activity_chrome.criterion_met",
                        "  Criterion {number}: met",
                        number = idx + 1
                    ),
                    style::success_style(theme),
                )
            } else {
                (
                    message!(
                        "activity_chrome.criterion_open",
                        "  Criterion {number}: open",
                        number = idx + 1
                    ),
                    style::dim_style(theme),
                )
            };
            lines.push(Line::from(Span::styled(label, crit_style)));
        }

        for invariant_id in &self.report.invariants_violated {
            lines.push(Line::from(Span::styled(
                message!(
                    "activity_chrome.invariant",
                    "  Invariant '{id}' not evidenced",
                    id = sanitize_inline(invariant_id)
                ),
                style::error_style(theme),
            )));
        }

        lines
            .into_iter()
            .flat_map(|line| wrap_styled(line, usize::from(width.max(1))))
            .collect()
    }
}

// ─── Hilfsfunktion ───────────────────────────────────────────────────────────

/// Bricht `text` wortweise auf Zeilen der Breite `width` um.
///
/// # Beschreibung
/// Wörter werden an Leerzeichen getrennt und auf Zeilen aufgeteilt; gemessen
/// wird in Anzeigespalten (`unicode-width`, PL-97 M3). Passt ein einzelnes
/// Wort nicht in die Spaltenbreite, wird es zuerst an weichen Trennpunkten
/// (`/`, `·`, `_`) und erst dann hart an `width` Spalten aufgeteilt (siehe
/// [`split_at_soft_breaks`]). `width == 0` wird wie `1` behandelt.
///
/// Leerer `text` ergibt eine leere [`Vec`]. Zeilenumbrüche im Eingabetext (`\n`)
/// erzeugen explizite Zeilentrennungen.
///
/// # Argumente
/// - `text` (`&str`): Der zu brechende Text (borrowed; wird intern geklont).
/// - `width` (`u16`): Ziel-Spaltenbreite. `0` → 1 Spalte.
///
/// # Rückgabe
/// `Vec<Line<'static>>` — jede Zeile ist ein einzelner [`Span`] mit unveränderlichem
/// Inhalt.
///
/// # Panics
/// Keine.
///
/// # Beispiele
/// ```ignore
/// use harw_tui::history_cell::wrap_plain;
/// let lines = wrap_plain("Hallo schöne Welt", 10);
/// assert!(lines.len() >= 2);
/// ```
///
/// Spec-Quelle: `docs/design/tui-architecture.md`.
pub(crate) fn wrap_plain(text: &str, width: u16) -> Vec<Line<'static>> {
    use unicode_width::UnicodeWidthStr;
    let col_width = (width as usize).max(1);
    let mut result: Vec<Line<'static>> = Vec::new();

    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            result.push(Line::from(""));
            continue;
        }

        let mut current_line = String::new();
        let mut current_len: usize = 0;

        for word in paragraph.split_ascii_whitespace() {
            // PL-97 M3 (aus PR #76, B14): Breite in Anzeigespalten
            // (unicode-width), nicht Zeichenanzahl — CJK/Emoji zählen breit.
            // Überlange Wörter werden zuerst an weichen Trennpunkten (`/`,
            // `·`, `_`) zerlegt; nur Segmente, die allein immer noch zu breit
            // sind, werden hart (spaltengenau) geteilt.
            if UnicodeWidthStr::width(word) >= col_width {
                // Harte Trennung: aktuell akkumulierte Zeile erst flushen
                if !current_line.is_empty() {
                    result.push(Line::from(Span::raw(std::mem::take(&mut current_line))));
                    current_len = 0;
                }
                // Jedes Segment auf eine eigene Zeile (wie die frühere harte
                // Trennung); das nächste Wort beginnt eine neue Zeile.
                for segment in split_at_soft_breaks(word, col_width) {
                    result.push(Line::from(Span::raw(segment)));
                }
                continue;
            }
            let word_len = UnicodeWidthStr::width(word);

            // Wort passt in eine Zeile
            if current_len == 0 {
                // Erste Wort auf leerer Zeile
                current_line.push_str(word);
                current_len = word_len;
            } else if current_len + 1 + word_len <= col_width {
                // Wort plus Leerzeichen passt noch auf die aktuelle Zeile
                current_line.push(' ');
                current_line.push_str(word);
                current_len += 1 + word_len;
            } else {
                // Aktuelle Zeile fertig; neues Wort auf nächster Zeile
                result.push(Line::from(Span::raw(current_line.clone())));
                current_line = word.to_owned();
                current_len = word_len;
            }
        }

        if !current_line.is_empty() {
            result.push(Line::from(Span::raw(current_line)));
        }
    }

    result
}

/// Zerlegt ein überlanges Wort greedy an weichen Trennpunkten (`/`, `·`, `_`)
/// in Segmente von höchstens `col_width` Anzeigespalten (PL-97 M3, aus PR #76
/// B14). Segmente, die allein breiter sind, werden zeichenweise und
/// spaltengenau hart geteilt (CJK- und Emoji-sicher). Der Trenner bleibt am
/// Segmentende, damit Pfade als `crates/` + `harw-tui/` brechen. Kein
/// Zeichen geht verloren oder kommt hinzu.
fn split_at_soft_breaks(word: &str, col_width: usize) -> Vec<String> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    // Break after the complete original grapheme containing a separator,
    // including any combining marks attached to that separator.
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    for grapheme in word.graphemes(true) {
        current.push_str(grapheme);
        if matches!(grapheme.chars().next(), Some('/' | '·' | '_')) {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    // Greedy zu Segmenten <= col_width packen.
    let mut segments: Vec<String> = Vec::new();
    let mut segment = String::new();
    let mut segment_width: usize = 0;
    for token in tokens {
        let token_width = UnicodeWidthStr::width(token.as_str());
        if segment_width + token_width <= col_width {
            segment.push_str(&token);
            segment_width += token_width;
            continue;
        }
        if !segment.is_empty() {
            segments.push(std::mem::take(&mut segment));
            segment_width = 0;
        }
        if token_width <= col_width {
            segment = token;
            segment_width = token_width;
            continue;
        }
        // Split at grapheme boundaries; the remainder stays in the open segment.
        for grapheme in token.graphemes(true) {
            let char_width = UnicodeWidthStr::width(grapheme);
            if segment_width + char_width > col_width && !segment.is_empty() {
                segments.push(std::mem::take(&mut segment));
                segment_width = 0;
            }
            segment.push_str(grapheme);
            segment_width += char_width;
        }
    }
    if !segment.is_empty() {
        segments.push(segment);
    }
    segments
}

/// Kürzt `text` char-sicher auf höchstens `max_chars` Zeichen.
///
/// # Beschreibung
/// Zählt und iteriert über [`char`]s statt über Bytes — ein mehrbyte-
/// UTF-8-Zeichen (Umlaut, Emoji, …) wird daher nie mitten im Zeichen
/// zerschnitten (das wäre bei einer byteweisen Kürzung `&text[..n]` ein
/// möglicher Panic, da `n` keine Zeichengrenze träfe). Ist `text` nicht
/// länger als `max_chars`, wird es unverändert zurückgegeben. Andernfalls
/// werden `max_chars - 1` Zeichen behalten und eine Ellipse (`"…"`)
/// angehängt, sodass das Ergebnis insgesamt höchstens `max_chars` Zeichen
/// umfasst. `max_chars == 0` liefert einen leeren String.
///
/// # Argumente
/// - `text` (`&str`): der zu kürzende Text (borrowed).
/// - `max_chars` (`usize`): maximale Zeichenzahl des Ergebnisses.
///
/// # Rückgabe
/// `String` mit höchstens `max_chars` Zeichen.
///
/// # Panics
/// Keine.
///
/// # Beispiele
/// ```ignore
/// use harw_tui::history_cell::truncate_chars;
/// assert_eq!(truncate_chars("Hallo", 10), "Hallo");
/// assert_eq!(truncate_chars("Hallo Welt", 5), "Hall…");
/// ```
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let keep = max_chars.saturating_sub(1);
    let mut truncated: String = text.chars().take(keep).collect();
    truncated.push('…');
    truncated
}

// ─── ToolCell (Plan Schritt 2 / Contract A5) ──────────────────────────────────

/// Höchstzahl der in eingeklappter Darstellung gezeigten Ergebniszeilen
/// (Zusammenfassungszeile ausgenommen) einer [`ToolCell`] — gezählt in
/// umgebrochenen Bildschirmzeilen, nicht in logischen Zeilen.
const TOOL_CELL_COLLAPSED_LINES: usize = 3;

/// Höchstzahl der in ausgeklappter Darstellung gezeigten Ergebniszeilen
/// (umgebrochene Bildschirmzeilen) einer [`ToolCell`], bevor auch dort eine Sammelzeile die Anzahl der
/// ausgelassenen Zeilen nennt — ein Terminal, das tausende Zeilen Rohausgabe
/// zeigt, ist unbrauchbar (dieselbe Erwägung wie bei [`PLAN_GRAPH_MAX_NODES`]).
const TOOL_CELL_EXPANDED_LINES: usize = 200;

/// Höchstzahl der Zeichen je Vorschauzeile einer [`ToolCell`] (siehe
/// [`ToolCell::complete`]); längere Zeilen werden über [`truncate_chars`]
/// mit `…` gekürzt.
const TOOL_CELL_PREVIEW_MAX_CHARS: usize = 500;

/// Höchstzahl der Zeilen der rohen Aufrufargumente in [`ToolVerbosity::Verbose`].
const TOOL_CELL_VERBOSE_ARGUMENT_LINES: usize = 20;

/// Einrückung der Fortsetzungszeilen des Ergebnisblocks (`"  ⎿  "` auf der
/// ersten Zeile, danach fünf Leerzeichen in derselben Breite).
const TOOL_RESULT_LEAD: &str = "  ⎿  ";
/// Fortsetzungs-Einzug für den Ergebnisblock (siehe [`TOOL_RESULT_LEAD`]).
const TOOL_RESULT_CONTINUATION: &str = "     ";

/// Laufzeitstatus eines Werkzeugaufrufs innerhalb einer [`ToolCell`].
///
/// # Beschreibung
/// `Running` gilt zwischen [`ToolCell::started`] und dem zugehörigen
/// [`ToolCell::complete`]-Aufruf. Danach entscheidet bei `shell.exec` der
/// Exit-Code, sonst `ToolCallResult::{Success, Error}`, ob `Succeeded` oder
/// `Failed` gilt.
///
/// # Spec-Referenz
/// Plan Schritt 2 — `history_cell.rs::ToolCell`, Contract-Slice A5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolState {
    /// Aufruf angefordert, Ergebnis steht noch aus.
    Running,
    /// Abgeschlossen ohne Fehler (bzw. `exit_code == 0` bei `shell.exec`).
    Succeeded,
    /// Abgeschlossen mit Fehler (bzw. `exit_code != 0` bei `shell.exec`).
    Failed,
}

/// Detailgrad der Darstellung einer [`ToolCell`]/[`ToolGroupCell`].
///
/// # Beschreibung
/// `Verbose` (Kommandozeilen-`--verbose`/Statuszeilen-Umschalter) verhält
/// sich wie ausgeklappt (`expanded == true`) und zeigt **zusätzlich** die
/// rohen Aufrufargumente als eingerücktes JSON unter dem Label — nützlich
/// zur Fehlersuche, wenn das kompakte Label ein wichtiges Argument verbirgt.
/// `Activity` (PL-97 M3, aus PR #76 B11a) rendert jede eingeklappte
/// Werkzeugzelle als genau eine Zeile; `Compact` bleibt der Default,
/// `/verbose` schaltet `Compact → Verbose → Activity → Compact`.
///
/// # Spec-Referenz
/// Plan Schritt 2, Contract-Slice A5 („Verbosity“).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolVerbosity {
    /// Einzeilige Aktivität: Statuspunkt, Label, Zusammenfassung und Dauer —
    /// keine Vorschau- oder Diff-Zeilen. Ausklappen (Ctrl+O) zeigt die
    /// Details wie `Compact`.
    Activity,
    /// Nur das an- bzw. ausgeklappte Ergebnis, keine rohen Argumente.
    Compact,
    /// Wie ausgeklappt, zusätzlich die rohen Aufrufargumente als JSON.
    Verbose,
}

/// Geteilte, aktualisierbare Zelle **eines** Werkzeugaufrufs.
///
/// # Beschreibung
/// Analog zu [`SubAgentCell`]: eine Instanz pro `call_id`, erzeugt bei
/// `TurnEvent::ToolCallRequested` über [`ToolCell::started`] und in
/// derselben Instanz bei `TurnEvent::ToolCallCompleted` über
/// [`ToolCell::complete`] fortgeschrieben — kein zweites, separates
/// Ergebnis-Item wie bei den entfallenen Alttypen `ToolCallHistoryCell`/
/// `ToolResultHistoryCell`. Der Aufrufer hält die Zelle in einer
/// `HashMap<ToolCallId, SharedToolCell>` (`call_id` als Schlüssel dieser
/// Map, siehe `app.rs::TurnEventState::pending_tool_cells`), um eingehende
/// `ToolCallCompleted`-Events der richtigen Instanz zuzuordnen — die Zelle
/// selbst trägt ihre `call_id` deshalb **nicht** zusätzlich als eigenes
/// Feld (wäre nie gelesen worden).
///
/// # Felder
/// - `tool_name` (`String`): roher Werkzeugname (z. B. `"shell.exec"`).
/// - `label` (`String`): vorab über [`tool_label`] berechnetes Klartext-Label
///   (z. B. `"Shell(git status)"`), niemals rohes JSON.
/// - `state` ([`ToolState`]): Laufzeitstatus.
/// - `duration_ms` (`Option<u64>`): Laufzeit in Millisekunden, `None` solange
///   `state == Running`.
/// - `preview` (`Vec<String>`): eingeklappt gezeigte Ergebniszeilen (siehe
///   [`ToolCell::complete`] für die Herleitung je Werkzeug).
/// - `hidden_lines` (`usize`): Zahl der bei `preview` ausgelassenen Zeilen.
/// - `summary` (`Option<String>`): kurze Zusammenfassung (`"N Zeilen"`,
///   `"N Treffer"`, `"exit 1"`, …), `None` wenn keine sinnvolle Kurzform
///   existiert.
/// - `expanded` (`bool`): Nutzer-Umschalter (Ctrl+O), zeigt bei `true`
///   [`ToolCell::full_output`] statt `preview`.
/// - `approval_note` (`Option<String>`): kompakte Freigabe-Notiz
///   (`"✓ freigegeben"` / `"✗ abgelehnt"`), gesetzt über
///   [`ToolCell::set_approval_note`].
/// - `full_output` (`Vec<String>`): vollständige Ausgabezeilen für die
///   ausgeklappte Darstellung.
/// - `placement` (`Option<ToolPlacement>`): Ausführungsort (R18 D-D), in der
///   Kopfzeile als ` · host`/` · sandbox`/` · gateway` gezeigt.
///
/// Zusätzlich hält die Zelle die rohe, kompakte JSON-Serialisierung der
/// Aufrufargumente (`arguments_json`) — **nicht** Teil der oben zitierten
/// Kernfelder der Spec, aber ohne sie ließe sich
/// [`ToolVerbosity::Verbose`] (rohe Argumente unter dem Label) nicht
/// abbilden. Das Feld ist privat und wird nur von
/// [`ToolCell::display_lines_with`] gelesen.
///
/// # Nebenläufigkeit
/// Wie [`SubAgentCell`]: intern veränderlich, aber nicht selbst
/// synchronisiert. Geteilter Zugriff läuft über [`SharedToolCell`]
/// (`Arc<Mutex<ToolCell>>`).
///
/// # Spec-Referenz
/// Plan Schritt 2 — `history_cell.rs::ToolCell`, Contract-Slice A5.
#[derive(Debug)]
pub(crate) struct ToolCell {
    /// Locale of this generated historical presentation. Never inferred from text.
    pub(crate) language: UiLanguage,
    /// Roher Werkzeugname (z. B. `"shell.exec"`).
    pub tool_name: String,
    /// Vorab berechnetes Klartext-Label (siehe [`tool_label`]).
    pub label: String,
    live_label: Option<ToolLabelPresentation>,
    /// Laufzeitstatus.
    pub state: ToolState,
    /// Laufzeit in Millisekunden, `None` solange `state == Running`.
    pub duration_ms: Option<u64>,
    /// Eingeklappt gezeigte Ergebniszeilen.
    pub preview: Vec<String>,
    /// Zahl der bei `preview` ausgelassenen Zeilen.
    pub hidden_lines: usize,
    /// Kurze Zusammenfassung (`"N Zeilen"`, `"exit 1"`, …).
    pub summary: Option<String>,
    /// Nutzer-Umschalter (Ctrl+O): `true` zeigt `full_output` statt `preview`.
    pub expanded: bool,
    /// Kompakte Freigabe-Notiz (`"✓ freigegeben"` / `"✗ abgelehnt"`).
    pub approval_note: Option<String>,
    /// Vollständige Ausgabezeilen für die ausgeklappte Darstellung.
    pub full_output: Vec<String>,
    /// Rohe, kompakte JSON-Serialisierung der Aufrufargumente (nur für
    /// [`ToolVerbosity::Verbose`], siehe Typdokumentation oben).
    arguments_json: String,
    /// Wo der Aufruf lief (R18 D-D): aus `ToolCallCompleted::placement`,
    /// ersatzweise aus `executed_on` im Ergebnis. `None` = unbekannt; die
    /// Kopfzeile zeigt dann keinen Ort statt „host“ zu raten.
    pub placement: Option<ToolPlacement>,
}

/// Geteilte Zelle eines Werkzeugaufrufs (`Arc<Mutex<ToolCell>>`).
///
/// Analog zu den geteilten Zellen der Freigabeansicht (`Arc<Mutex<…>>` im
/// Stil von [`SubAgentCell`]); der Aufrufer hält typischerweise eine
/// `HashMap<ToolCallId, SharedToolCell>`, um `TurnEvent::ToolCallCompleted`
/// der richtigen Instanz zuzuordnen.
pub(crate) type SharedToolCell = Arc<Mutex<ToolCell>>;

/// Minimal owned wrapper data for a running call. Never stores write bodies,
/// JSON payloads, heredoc bodies or unknown-tool arguments for relocalization.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolLabelPresentation {
    Template {
        key: &'static str,
        english: &'static str,
        args: Vec<(&'static str, String)>,
    },
    Shell {
        head: String,
        heredoc_lines: Option<usize>,
    },
    Pdf {
        path: String,
        pages: Option<String>,
        remote_host: Option<String>,
    },
}

impl ToolLabelPresentation {
    fn from_call(call: &ToolCall) -> Option<Self> {
        let arg = |key: &str| {
            call.arguments
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
        };
        let single = |key, english, name, value: String| Self::Template {
            key,
            english,
            args: vec![(name, value)],
        };
        Some(match call.name.as_str() {
            "shell.exec" => Self::Shell {
                head: crate::status_line::fit_width(
                    arg("command").lines().next().unwrap_or(""),
                    SHELL_LABEL_MAX_COLUMNS,
                ),
                heredoc_lines: heredoc_body_lines(arg("command")),
            },
            "fs.read" => single(
                "tool_chrome.read",
                "Read({path})",
                "path",
                arg("path").to_owned(),
            ),
            "fs.list" | "fs.glob" => single(
                "tool_chrome.list",
                "List({path})",
                "path",
                arg("path").to_owned(),
            ),
            "fs.write" => single(
                "tool_chrome.write",
                "Write({path})",
                "path",
                arg("path").to_owned(),
            ),
            "fs.edit" => single(
                "tool_chrome.edit",
                "Edit({path})",
                "path",
                arg("path").to_owned(),
            ),
            "fs.search" | "fs.grep" => Self::Template {
                key: "tool_chrome.search",
                english: "Search(\"{pattern}\" in {path})",
                args: vec![
                    ("pattern", arg("pattern").to_owned()),
                    (
                        "path",
                        call.arguments
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or(".")
                            .to_owned(),
                    ),
                ],
            },
            "job.start" if !arg("name").trim().is_empty() => single(
                "tool_chrome.job",
                "Job({name})",
                "name",
                crate::status_line::fit_width(arg("name").trim(), 60),
            ),
            // Empty job names need a localized semantic fallback, not cached text.
            "job.start" => Self::Template {
                key: "tool_chrome.job_unnamed",
                english: "Job(unnamed)",
                args: vec![],
            },
            "agents.delegate" => match arg("agent").trim() {
                // Ohne Namen wählt der Kern; den Gewählten nennt erst das
                // Startergebnis ([`started_agent`]).
                "" => Self::Template {
                    key: "tool_chrome.agent_automatic",
                    english: "Agent(automatic choice)",
                    args: vec![],
                },
                agent => Self::agent(agent.to_owned()),
            },
            name if name.starts_with("transfer_to_") && name.len() > "transfer_to_".len() => {
                Self::agent(name["transfer_to_".len()..].to_owned())
            }
            "doc.read_pdf" => {
                let target = harw_registry_defaults::remote_ocr_target();
                Self::Pdf {
                    path: arg("path").to_owned(),
                    pages: call
                        .arguments
                        .get("pages")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                    remote_host: harw_registry_defaults::remote_ocr_host(call, target.as_ref())
                        .map(str::to_owned),
                }
            }
            _ => return None,
        })
    }

    /// `Agent(<rolle>)`.
    fn agent(role: String) -> Self {
        Self::Template {
            key: "tool_chrome.agent",
            english: "Agent({role})",
            args: vec![("role", role)],
        }
    }

    fn render(&self) -> String {
        match self {
            Self::Template { key, english, args } => tr_args(
                key,
                english,
                &args
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect::<Vec<_>>(),
            ),
            Self::Shell {
                head,
                heredoc_lines,
            } => shell_label(head, *heredoc_lines),
            Self::Pdf {
                path,
                pages,
                remote_host,
            } => read_pdf_label(path, pages.as_deref(), remote_host.as_deref()),
        }
    }
}

/// Baut das kompakte Klartext-Label eines Werkzeugaufrufs (Claude-Code-Stil),
/// niemals rohes JSON.
///
/// # Beschreibung
/// - `shell.exec` → `Shell(<Befehl, erste Zeile, max. 120 Zeichen>)` —
///   bewusst nicht `Bash(…)`: `shell.exec` läuft unter `/bin/sh` (POSIX sh,
///   R18 F3). Beginnt in der ersten Zeile ein Heredoc (`<<'EOF'`), wird sein
///   Rumpf zu `… heredoc N Zeilen` eingeklappt (R18 F7), siehe
///   [`shell_label`].
/// - `job.start` → `Job(<Name>)`; der Befehl erscheint nur ausgeklappt im
///   Ergebnis. `job.status`/`job.logs`/
///   `job.stop` → `job.<aktion>(<id>)`, `job.list` → `job.list(<art>)`.
/// - `plan {action: …}` → `plan(<aktion> <knoten> → <zustand>)`, siehe
///   [`plan_tool_label`].
/// - `fs.read` → `Read(<Pfad>)`.
/// - `fs.search`/`fs.grep` → `Search("<Muster>" in <Pfad oder .>)`.
/// - `fs.list`/`fs.glob` → `List(<Pfad>)`.
/// - `fs.write` → `Write(<Pfad>)`.
/// - `fs.edit` → `Edit(<Pfad>)`.
/// - `doc.read_pdf` → `ReadPdf(<Pfad>)`, bzw. `ReadPdf(<Pfad>, Seiten
///   <Bereich>)` wenn das Argument `pages` gesetzt ist (dieselbe
///   Darstellungsform wie `fs.read`, nur mit optionalem Seitenbereich);
///   geht die Datei an einen Remote-OCR-Dienst, folgt
///   `→ remote OCR (<Host>)`.
/// - `transfer_to_<rolle>` → `Agent(<rolle>)`, ebenso
///   `agents.delegate {agent: <rolle>}` (Plan R9, Teil C). Ohne `agent`
///   steht dort die automatische Wahl; den Namen liefert dann das
///   Startergebnis ([`started_agent`]).
/// - alles andere → `name(schlüssel: wert, …)` mit den ersten bis zu drei
///   **skalaren** Argumenten (Zeichenketten in Anführungszeichen, auf 40
///   Zeichen gekürzt); verschachtelte Objekte/Arrays werden übersprungen,
///   damit nie eine rohe JSON-Klammer erscheint.
///
/// Das Ergebnis ist **unsanitisiert** — die Terminal-Bereinigung erfolgt
/// erst beim Rendern ([`ToolCell::display_lines_with`]).
///
/// # Argumente
/// - `call` (`&ToolCall`): Name und Argumente, wie vom Kern festgehalten.
///   Diese Funktion nimmt bewusst `&ToolCall` statt getrennter
///   `tool_name`/`arguments`-Parameter entgegen: `harw-tui` führt
///   `serde_json` bewusst nicht als direkte Abhängigkeit (siehe
///   `approval.rs`), und `ToolCall` trägt beides bereits zusammen — genau
///   das Muster, das [`ApprovalArgument::from_call`] in dieser Datei schon
///   nutzt.
///
/// # Rückgabe
/// `String`, z. B. `"Shell(git status --short)"`, `"Read(src/app.rs)"`,
/// `"Search(\"TODO\" in src)"`, `"Agent(explorer)"`.
pub(crate) fn tool_label(call: &ToolCall) -> String {
    if let Some(presentation) = ToolLabelPresentation::from_call(call) {
        return presentation.render();
    }
    let tool_name = call.name.as_str();
    let str_arg = |key: &str| call.arguments.get(key).and_then(|v| v.as_str());
    match tool_name {
        "job.status" | "job.logs" => format!("{tool_name}({})", str_arg("job_id").unwrap_or("?")),
        "job.stop" => match str_arg("signal") {
            Some(signal) if !signal.is_empty() => {
                format!("job.stop({}, {signal})", str_arg("job_id").unwrap_or("?"))
            }
            _ => format!("job.stop({})", str_arg("job_id").unwrap_or("?")),
        },
        "job.list" => format!("job.list({})", str_arg("kind").unwrap_or("")),
        "plan" if str_arg("action").is_some() => plan_tool_label(call),
        _ => unknown_tool_label(call),
    }
}

/// Der Agent, den ein Startergebnis von `agents.delegate` nennt.
///
/// # Beschreibung
/// Ein Startergebnis trägt `child_id` und `status` `started` (Kern) oder
/// `running` (Hintergrund-Start der TUI). `selection.agent` geht vor, sonst
/// zählt `role`. Jede andere Form ergibt `None`: ein fremdes Ergebnis kann ein
/// eigenes `role` tragen.
fn started_agent(result: &ToolCallResult) -> Option<&str> {
    let ToolCallResult::Success { value } = result else {
        return None;
    };
    let text = |key: &str| value.get(key).and_then(|v| v.as_str());
    if text("child_id").is_none() || !matches!(text("status"), Some("started" | "running")) {
        return None;
    }
    let selected = value
        .get("selection")
        .and_then(|selection| selection.get("agent"))
        .and_then(|v| v.as_str());
    [selected, text("role")]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|agent| !agent.is_empty())
}

/// Höchstlänge der ersten Befehlszeile im `Shell(…)`-Label.
const SHELL_LABEL_MAX_COLUMNS: usize = 120;

/// Label für `shell.exec`: `Shell(<erste Zeile>)`, bei einem Heredoc mit
/// eingeklapptem Rumpf.
///
/// # Beschreibung
/// `shell.exec` läuft unter `/bin/sh -c` (POSIX sh, nicht bash; R18 F3),
/// darum `Shell(…)`. Öffnet die erste Zeile ein Heredoc (`<<EOF`,
/// `<<'EOF'`, `<<-"EOF"`), zeigt das Label nur diese Zeile und hängt
/// `… heredoc N Zeilen` an, statt den Rumpf zu verschlucken oder über
/// mehrere Zeilen zu drucken (R18 F7, `python3 - <<'EOF'`). Andere
/// mehrzeilige Befehle zeigen wie bisher nur die erste Zeile.
///
/// # Argumente
/// - `command` (`&str`): der rohe Befehlstext.
///
/// # Rückgabe
/// Das unsanitisierte Label, z. B. `"Shell(python3 - <<'EOF' … heredoc 12 Zeilen)"`.
fn shell_label(head: &str, heredoc_lines: Option<usize>) -> String {
    match heredoc_lines {
        Some(count) => message!(
            "tool_chrome.heredoc",
            "Shell({command} … heredoc {count} lines)",
            command = head,
            count = count
        ),
        None => message!("tool_chrome.shell", "Shell({command})", command = head),
    }
}

/// Zählt die Rumpfzeilen eines in der ersten Befehlszeile geöffneten
/// Heredocs.
///
/// # Beschreibung
/// Rein zeichenbasiert, kein Shell-Parser: sucht `<<` in der ersten Zeile,
/// überspringt ein optionales `-` (`<<-`), Leerraum und ein Anführungszeichen
/// und liest das Trennwort (`[A-Za-z0-9_]`). Gezählt werden die Zeilen nach
/// der ersten bis vor die Zeile, die (ohne führende Tabs/Leerzeichen) genau
/// das Trennwort ist; fehlt diese, zählen alle übrigen Zeilen. `<<<`
/// (Here-String) und ein mit einer Ziffer beginnendes Wort (`1<<2`) sind
/// kein Heredoc.
///
/// # Rückgabe
/// `Some(N)` bei einem Heredoc (auch `N = 0`), sonst `None`.
fn heredoc_body_lines(command: &str) -> Option<usize> {
    let mut lines = command.lines();
    let first = lines.next()?;
    let start = first.find("<<")?;
    let rest = &first[start + 2..];
    if rest.starts_with('<') {
        return None;
    }
    let rest = rest.strip_prefix('-').unwrap_or(rest).trim_start();
    let rest = rest.trim_start_matches(['\'', '"', '\\']);
    let delimiter: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    // Leeres oder mit Ziffer beginnendes Wort: kein Heredoc (z. B. die
    // Arithmetik `$((1<<2))`).
    if delimiter.is_empty() || delimiter.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let count = lines.take_while(|line| line.trim() != delimiter).count();
    Some(count)
}

/// Label für das Plan-Werkzeug (`plan {action: …}`), kompakt statt aller
/// Argumente (R18 F4).
///
/// # Beschreibung
/// - `step`/`status` → `plan(step <knoten> → <zustand>)`,
/// - Aktionen mit Knoten-ID → `plan(<aktion> <knoten>)`,
/// - sonst `plan(<aktion>)`.
///
/// Der Beleg (`evidence`) und das Ziel erscheinen nicht im Label; sie stehen
/// im (aufklappbaren) Ergebnis.
fn plan_tool_label(call: &ToolCall) -> String {
    let object = call.arguments.as_object();
    let str_arg = |key: &str| -> Option<&str> {
        object
            .and_then(|entries| entries.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let action = str_arg("action").unwrap_or("?");
    let target = str_arg("state").or_else(|| str_arg("status"));
    match (str_arg("id"), target) {
        (Some(id), Some(state)) => format!(
            "plan({action} {} → {})",
            crate::status_line::fit_width(id, 40),
            crate::status_line::fit_width(state, 20)
        ),
        (Some(id), None) => format!("plan({action} {})", crate::status_line::fit_width(id, 40)),
        _ => format!("plan({action})"),
    }
}

/// Label für `doc.read_pdf`: `ReadPdf(<Pfad>[, Seiten <Bereich>])`, mit
/// Zusatz `→ remote OCR (<Host>)`, wenn die Datei an einen Remote-OCR-Dienst
/// geht (`remote_host` ist `Some`).
fn read_pdf_label(path: &str, pages: Option<&str>, remote_host: Option<&str>) -> String {
    let base = match pages {
        Some(pages) if !pages.is_empty() => message!(
            "tool_chrome.pdf_pages",
            "ReadPdf({path}, pages {pages})",
            path = path,
            pages = pages
        ),
        _ => message!("tool_chrome.pdf", "ReadPdf({path})", path = path),
    };
    match remote_host {
        Some(host) => message!(
            "tool_chrome.remote_ocr",
            "{label} → remote OCR ({host})",
            label = base,
            host = host
        ),
        None => base,
    }
}

/// Fallback-Label für unbekannte Werkzeuge: `name(schlüssel: wert, …)`.
///
/// # Beschreibung
/// Siehe [`tool_label`]. Zeigt die ersten bis zu drei **skalaren**
/// Argumente (Zeichenkette, Zahl, Bool, `null`) in Objekt-Reihenfolge;
/// verschachtelte Objekte/Arrays werden übersprungen, damit nie eine rohe
/// JSON-Klammer im Label erscheint. Zeichenketten werden über
/// [`quote_approval_text`] in Anführungszeichen gesetzt und vorher auf 40
/// Zeichen gekürzt.
fn unknown_tool_label(call: &ToolCall) -> String {
    let tool_name = call.name.as_str();
    let Some(object) = call.arguments.as_object() else {
        return format!("{tool_name}()");
    };

    let mut parts: Vec<String> = Vec::new();
    for (key, value) in object.iter() {
        if parts.len() >= 3 {
            break;
        }
        let rendered = if let Some(text) = value.as_str() {
            quote_approval_text(&crate::status_line::fit_width(text, 40))
        } else if value.is_number() || value.is_boolean() || value.is_null() {
            value.to_string()
        } else {
            // Objekt oder Array: übersprungen statt roher JSON-Klammern.
            continue;
        };
        parts.push(format!("{key}: {rendered}"));
    }
    format!("{tool_name}({})", parts.join(", "))
}

/// Kurzform des Ausführungsorts für die Kopfzeile einer [`ToolCell`]
/// (R18 D-D): `host`, `sandbox`, `gateway` bzw. `gateway <knoten>`,
/// `unknown` für eine unbekannte Ortsart (nie als `host` geraten).
pub(crate) fn placement_badge(placement: &ToolPlacement) -> String {
    match placement {
        ToolPlacement::Gateway { node: Some(node) } if !node.trim().is_empty() => {
            message!(
                "tool_chrome.gateway_node",
                "gateway {node}",
                node = crate::status_line::fit_width(node.trim(), 32)
            )
        }
        ToolPlacement::Host => tr("tool_chrome.host", "host").to_owned(),
        ToolPlacement::Sandbox => tr("tool_chrome.sandbox", "sandbox").to_owned(),
        ToolPlacement::Gateway { .. } => tr("tool_chrome.gateway", "gateway").to_owned(),
        _ => tr("tool_chrome.unknown", "unknown").to_owned(),
    }
}

/// Ersatz-Ort aus dem Ergebnis: `executed_on` (`"host"`, `"sandbox"`,
/// `"gateway"`) auf oberster Ebene oder unter `status`.
/// Andere Werte ergeben `None` — geraten wird nicht.
fn placement_from_result(result: &ToolCallResult) -> Option<ToolPlacement> {
    let ToolCallResult::Success { value } = result else {
        return None;
    };
    let executed_on = value
        .get("executed_on")
        .or_else(|| {
            value
                .get("status")
                .and_then(|status| status.get("executed_on"))
        })
        .and_then(|v| v.as_str())?;
    match executed_on {
        "host" => Some(ToolPlacement::Host),
        "sandbox" => Some(ToolPlacement::Sandbox),
        "gateway" => Some(ToolPlacement::Gateway { node: None }),
        _ => None,
    }
}

/// Extrahiert den Seitenangaben-Teil aus der Kopfzeile eines
/// `doc.read_pdf`-Ergebnisses (`"{path} — Seiten X–Y von N
/// (Mistral OCR|lokal)"`), zur Nutzung als Erfolgs-Zusammenfassung anstelle
/// von „N Zeilen" (siehe [`ToolCell::apply_success`]). Rein
/// zeichenbasiert über [`str::find`], kein Parser.
///
/// # Argumente
/// - `header` (`&str`): die erste Zeile des `doc.read_pdf`-Ergebnistexts.
///
/// # Rückgabe
/// `Some("Seiten X–Y von N (…)")` wenn die Kopfzeile das Teilwort
/// `"Seiten "` enthält, sonst `None` (dann greift die generische Vorschau).
fn parse_read_pdf_page_summary(header: &str) -> Option<String> {
    let idx = header.find("Seiten ")?;
    let tail = header[idx..].trim();
    if tail.is_empty() {
        None
    } else {
        Some(tail.to_owned())
    }
}

/// Formatiert eine kompakte JSON-Zeichenkette mit Einzügen.
///
/// # Beschreibung
/// Rein zeichenbasiert (kein zweiter JSON-Parser): verschiebt nur
/// Whitespace um `{`/`}`/`[`/`]`/`,`/`:`, ohne den Werteinhalt zu verändern.
/// Zeichen innerhalb einer Zeichenkette (erkannt an unescaped `"`) werden
/// unverändert durchgereicht, damit ein `,` oder `{` im Wert selbst keinen
/// Zeilenumbruch auslöst. Genutzt für [`ToolVerbosity::Verbose`] und die
/// ausgeklappte Darstellung der `explore.*`-Ergebnisse — `harw-tui` führt `serde_json` bewusst nicht als direkte
/// Abhängigkeit (siehe `approval.rs`), ein `serde_json::to_string_pretty`
/// steht deshalb hier nicht zur Verfügung.
///
/// # Argumente
/// - `compact` (`&str`): kompakte JSON-Zeichenkette (z. B. `Value::to_string()`).
///
/// # Rückgabe
/// `String` mit zweispaltigem Einzug je Verschachtelungsebene.
fn pretty_print_json(compact: &str) -> String {
    let mut out = String::new();
    let mut indent: usize = 0;
    let mut in_string = false;
    let mut escaped = false;

    for c in compact.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                indent += 1;
                out.push(c);
                out.push('\n');
                out.push_str(&"  ".repeat(indent));
            }
            '}' | ']' => {
                indent = indent.saturating_sub(1);
                out.push('\n');
                out.push_str(&"  ".repeat(indent));
                out.push(c);
            }
            ',' => {
                out.push(c);
                out.push('\n');
                out.push_str(&"  ".repeat(indent));
            }
            ':' => {
                out.push(c);
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

impl ToolCell {
    /// Erzeugt eine neue Zelle für einen soeben angeforderten Werkzeugaufruf.
    ///
    /// # Beschreibung
    /// Entspricht `TurnEvent::ToolCallRequested`. `state` startet als
    /// `ToolState::Running`, `label` wird sofort über [`tool_label`]
    /// berechnet (nicht erst beim Rendern), damit ein `display_lines`-Aufruf
    /// während des Laufs bereits das fertige Label zeigt.
    ///
    /// # Argumente
    /// - `call` (`&ToolCall`): vollständiger Aufruf (Name + Argumente). Die
    ///   `call_id` reicht der Aufrufer separat als Schlüssel in seine eigene
    ///   `HashMap<ToolCallId, SharedToolCell>` ein (siehe Typdokumentation) —
    ///   diese Konstruktionsfunktion braucht sie nicht.
    ///
    /// # Rückgabe
    /// Neue [`ToolCell`] im Zustand `Running`.
    pub(crate) fn started(call: &ToolCall) -> Self {
        let live_label = ToolLabelPresentation::from_call(call);
        let label = live_label
            .as_ref()
            .map(ToolLabelPresentation::render)
            .unwrap_or_else(|| tool_label(call));
        Self {
            language: crate::i18n::current_language(),
            tool_name: call.name.as_str().to_owned(),
            label,
            live_label,
            state: ToolState::Running,
            duration_ms: None,
            preview: Vec::new(),
            hidden_lines: 0,
            summary: None,
            expanded: false,
            approval_note: None,
            full_output: Vec::new(),
            arguments_json: call.arguments.to_string(),
            placement: None,
        }
    }

    /// Erzeugt eine laufende Zelle aus Werkzeugname und fertigem Label, ohne
    /// die Argumente zu halten.
    ///
    /// # Beschreibung
    /// Für die Spur der Agenten-Detailansicht (`agent_monitor.rs`): sie merkt
    /// sich je Aufruf nur Name und [`tool_label`] und wertet das Ergebnis
    /// erst bei `ToolCallCompleted` über [`ToolCell::complete_at`] aus — die
    /// (möglicherweise großen) Argumente bleiben so nicht im Speicher.
    /// [`ToolVerbosity::Verbose`] zeigt für eine solche Zelle keine Argumente.
    pub(crate) fn labelled(tool_name: &str, label: String) -> Self {
        Self {
            language: crate::i18n::current_language(),
            tool_name: tool_name.to_owned(),
            label,
            live_label: None,
            state: ToolState::Running,
            duration_ms: None,
            preview: Vec::new(),
            hidden_lines: 0,
            summary: None,
            expanded: false,
            approval_note: None,
            full_output: Vec::new(),
            arguments_json: String::new(),
            placement: None,
        }
    }

    /// Einzeiliger Ausgang einer abgeschlossenen Zelle (roh, unsanitisiert):
    /// Dauer, Ort (falls bekannt) und Zusammenfassung bzw. erste
    /// Vorschauzeile, getrennt durch ` · `, z. B. `"42ms · sandbox · exit 1"`.
    ///
    /// # Rückgabe
    /// Leer, solange der Aufruf läuft und nichts bekannt ist.
    #[must_use]
    pub(crate) fn compact_outcome(&self) -> String {
        let tail = self.header_tail();
        let mut parts: Vec<String> = Vec::new();
        let head = tail.trim_start_matches(" · ");
        if !head.is_empty() {
            parts.push(head.to_owned());
        }
        let detail = self
            .summary
            .clone()
            .or_else(|| self.preview.first().cloned());
        if let Some(detail) = detail {
            let detail = detail.trim().to_owned();
            if !detail.is_empty() {
                parts.push(detail);
            }
        }
        parts.join(" · ")
    }

    /// Übernimmt die echten Aufrufdaten für eine beim Resume zunächst
    /// synthetisch angelegte Result-Zelle.
    pub(crate) fn resume_call(&mut self, call: &ToolCall) {
        self.tool_name = call.name.as_str().to_owned();
        self.label = with_language(self.language, || tool_label(call));
        self.live_label = (self.state == ToolState::Running)
            .then(|| ToolLabelPresentation::from_call(call))
            .flatten();
        self.arguments_json = call.arguments.to_string();
    }

    /// Markiert einen beim Resume offenen Aufruf sichtbar als unvollständig.
    ///
    /// Nur für den echten Resume-Pfad (Wiederaufnahme eines persistierten
    /// Verlaufs); ein Turn-Ende nennt seinen echten Grund über
    /// [`Self::mark_incomplete_with`] (Runde 5, Teil M).
    pub(crate) fn mark_incomplete(&mut self) {
        let reason = crate::i18n::tr_for(
            self.language,
            "tool_chrome.incomplete",
            "incomplete (resume interrupted)",
        );
        self.mark_incomplete_with(reason);
    }

    /// Runde 5, Teil M: markiert einen offenen Aufruf als unvollständig und
    /// nennt den echten Grund (z. B. „unvollständig (abgebrochen)").
    pub(crate) fn mark_incomplete_with(&mut self, reason: &str) {
        if self.state == ToolState::Running {
            self.state = ToolState::Failed;
            self.live_label = None;
            self.summary = Some(reason.to_owned());
        }
    }

    /// Schreibt das Ergebnis eines abgeschlossenen Werkzeugaufrufs fort.
    ///
    /// # Beschreibung
    /// Entspricht `TurnEvent::ToolCallCompleted`. Die Herleitung von
    /// `state`/`summary`/`preview`/`full_output`/`hidden_lines` hängt vom
    /// Werkzeugnamen und dem Ergebnistyp ab:
    /// - `ToolCallResult::Error { message }`: `state = Failed`, `preview`
    ///   ist die erste Zeile von `message`, `full_output` alle Zeilen.
    /// - `ToolCallResult::Success { value }` bei `shell.exec`: liest
    ///   `exit_code`/`stdout`/`stderr`; `state = Failed` bei `exit_code != 0`
    ///   (dann `summary = Some("exit N")`), `full_output` = Zeilen von
    ///   `stdout` gefolgt von `stderr`, `preview` die ersten drei
    ///   **nicht-leeren** Zeilen, `hidden_lines` der Rest.
    /// - `fs.read`: `summary = Some("N Zeilen")` (Zeilen von `content`/`text`,
    ///   sonst der JSON-Form), keine `preview`-Zeilen.
    /// - `fs.search`/`fs.grep`: `summary = Some("N Treffer")` (Länge von
    ///   `matches`/`results`, sonst `0`).
    /// - `fs.edit`: `summary = Some("N Ersetzung(en) in <pfad>")` aus
    ///   `replacements`/`path`; `preview` die ersten drei `-`/`+`-Zeilen aus
    ///   `diff_excerpt`, `full_output` der ganze Diff-Ausschnitt.
    /// - `doc.read_pdf`: `summary` aus dem Seitenangaben-Teil der Kopfzeile
    ///   (`"Seiten X–Y von N (…)"`), wenn diese das erwartete Muster enthält
    ///   (siehe [`parse_read_pdf_page_summary`]) — dann keine `preview`-Zeilen,
    ///   analog zu `fs.read`. Sonst (Kopfzeile nicht parsebar) `summary =
    ///   None` und eine generische Vorschau wie im Fallback-Zweig unten.
    /// - `explore.projects`/`explore.find`/`explore.relations`: `summary`
    ///   `"N Projekte"`/`"N Treffer"`/`"N Beziehungen"` (bzw. ein vorhandenes
    ///   `summary`-Feld, außer bei `explore.projects`), `preview` je Eintrag
    ///   eine Zeile (`root (kind)`, `path (kind)`, `from → to (kind)`),
    ///   `full_output` das formatierte JSON ([`pretty_print_json`]).
    /// - `job.start`/`job.status`: `summary` aus Job-ID, Zustand und Exit-Code; keine `preview`, der
    ///   Befehl (`Befehl: …`), `cwd` und die letzten Zeilen nur ausgeklappt.
    /// - alle anderen Werkzeuge: `summary = None`, `preview` die ersten drei
    ///   Zeilen einer kompakten Klartext-Darstellung (Zeichenketten
    ///   unverändert, Objekte als `schlüssel: wert`-Zeilen).
    ///
    ///
    /// Jede Vorschauzeile wird danach auf [`TOOL_CELL_PREVIEW_MAX_CHARS`]
    /// Zeichen gekappt. Die Anzeige begrenzt zusätzlich in umgebrochenen
    /// Bildschirmzeilen (siehe [`ToolCell::display_lines_with`]).
    ///
    /// # Argumente
    /// - `result` (`&ToolCallResult`): das vom Kern festgehaltene Ergebnis.
    /// - `duration_ms` (`u64`): Laufzeit des Aufrufs in Millisekunden.
    pub(crate) fn complete(&mut self, result: &ToolCallResult, duration_ms: u64) {
        self.complete_at(result, duration_ms, None);
    }

    /// Wie [`ToolCell::complete`], zusätzlich mit dem Ausführungsort aus
    /// `TurnEvent::ToolCallCompleted::placement` (R18 D-D).
    ///
    /// # Beschreibung
    /// `placement` hat Vorrang; fehlt es, gilt `executed_on` im Ergebnis
    /// (`job.*` liefert `"host"`/`"sandbox"`, teils unter `status`).
    /// Fehlt beides, bleibt der Ort unbekannt (`None`).
    ///
    /// # Argumente
    /// - `result`, `duration_ms`: wie bei [`ToolCell::complete`].
    /// - `placement` (`Option<&ToolPlacement>`): vom ausführenden Teil
    ///   gesetzter Ort, `None` bei älteren Sendern.
    pub(crate) fn complete_at(
        &mut self,
        result: &ToolCallResult,
        duration_ms: u64,
        placement: Option<&ToolPlacement>,
    ) {
        with_language(self.language, || {
            self.complete_at_localized(result, duration_ms, placement)
        });
    }

    fn complete_at_localized(
        &mut self,
        result: &ToolCallResult,
        duration_ms: u64,
        placement: Option<&ToolPlacement>,
    ) {
        self.placement = placement.cloned().or_else(|| placement_from_result(result));
        self.duration_ms = Some(duration_ms);
        self.live_label = None;
        if self.tool_name == "agents.delegate"
            && let Some(agent) = started_agent(result)
        {
            self.label = ToolLabelPresentation::agent(agent.to_owned()).render();
        }
        match result {
            ToolCallResult::Error { message } => self.apply_error(message),
            ToolCallResult::Success { .. } => self.apply_success(result),
        }
        // Jede Vorschauzeile zusätzlich hart kappen: auch umgebrochen und
        // zeilenbegrenzt soll eine 64-KiB-Zeile nicht bei jedem Rendern
        // vollständig umgebrochen werden.
        for line in &mut self.preview {
            if line.chars().count() > TOOL_CELL_PREVIEW_MAX_CHARS {
                *line = truncate_chars(line, TOOL_CELL_PREVIEW_MAX_CHARS);
            }
        }
    }

    /// Teil von [`ToolCell::complete`]: Fehlerzweig.
    fn apply_error(&mut self, message: &str) {
        self.state = ToolState::Failed;
        // Runde 5, Teil M: der Endbericht eines Kind-Agenten nennt den
        // echten Grund („abgebrochen: Zeitbudget 15 min erreicht · Übergabe
        // verfügbar") statt eines generischen Fehlers.
        self.summary = harw_core::parse_child_end(message).map(|header| child_end_summary(&header));
        let first_line = message.lines().next().unwrap_or(message).to_owned();
        self.full_output = message.lines().map(str::to_owned).collect();
        self.preview = vec![first_line];
        self.hidden_lines = self.full_output.len().saturating_sub(1);
    }

    /// Teil von [`ToolCell::complete`]: Erfolgszweig, verzweigt nach
    /// Werkzeugname. Nimmt bewusst `&ToolCallResult` (statt `&Value`)
    /// entgegen und entpackt `value` erst intern — derselbe Grund wie bei
    /// [`tool_label`]: `harw-tui` kann `serde_json::Value` nicht als
    /// Parametertyp benennen, ohne die Crate als direkte Abhängigkeit zu
    /// führen.
    fn apply_success(&mut self, result: &ToolCallResult) {
        let ToolCallResult::Success { value } = result else {
            return;
        };

        match self.tool_name.as_str() {
            "shell.exec" => {
                let exit_code = value.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0);
                let stdout = value.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
                let stderr = value.get("stderr").and_then(|v| v.as_str()).unwrap_or("");

                let all_lines: Vec<String> = stdout
                    .lines()
                    .chain(stderr.lines())
                    .map(str::to_owned)
                    .collect();
                let non_empty: Vec<String> = all_lines
                    .iter()
                    .filter(|line| !line.trim().is_empty())
                    .cloned()
                    .collect();

                self.state = if exit_code == 0 {
                    ToolState::Succeeded
                } else {
                    ToolState::Failed
                };
                self.summary = if exit_code == 0 {
                    None
                } else {
                    Some(message!(
                        "tool_chrome.exit",
                        "exit {code}",
                        code = exit_code
                    ))
                };
                self.preview = non_empty
                    .iter()
                    .take(TOOL_CELL_COLLAPSED_LINES)
                    .cloned()
                    .collect();
                self.hidden_lines = non_empty.len().saturating_sub(self.preview.len());
                self.full_output = all_lines;
            }
            "fs.read" => {
                let text = value
                    .get("content")
                    .and_then(|v| v.as_str())
                    .or_else(|| value.get("text").and_then(|v| v.as_str()));
                let (line_count, lines) = match text {
                    Some(t) => (
                        t.lines().count(),
                        t.lines().map(str::to_owned).collect::<Vec<_>>(),
                    ),
                    None => {
                        let rendered = value.to_string();
                        let lines: Vec<String> = rendered.lines().map(str::to_owned).collect();
                        (lines.len(), lines)
                    }
                };
                self.state = ToolState::Succeeded;
                self.summary = Some(message!(
                    "tool_chrome.lines",
                    "{count} lines",
                    count = line_count
                ));
                self.preview = Vec::new();
                self.hidden_lines = 0;
                self.full_output = lines;
            }
            "doc.read_pdf" => {
                let text = value
                    .get("content")
                    .and_then(|v| v.as_str())
                    .or_else(|| value.get("text").and_then(|v| v.as_str()));
                let lines: Vec<String> = match text {
                    Some(t) => t.lines().map(str::to_owned).collect(),
                    None => value.to_string().lines().map(str::to_owned).collect(),
                };
                self.state = ToolState::Succeeded;
                self.summary = lines
                    .first()
                    .and_then(|header| parse_read_pdf_page_summary(header));
                if self.summary.is_some() {
                    self.preview = Vec::new();
                    self.hidden_lines = 0;
                } else {
                    self.preview = lines
                        .iter()
                        .take(TOOL_CELL_COLLAPSED_LINES)
                        .cloned()
                        .collect();
                    self.hidden_lines = lines.len().saturating_sub(self.preview.len());
                }
                self.full_output = lines;
            }
            "explore.projects" | "explore.find" | "explore.relations" => {
                // Eigene Darstellung statt des generischen `schlüssel: wert`-
                // Fallbacks, der das ganze Array zu einer Riesenzeile machte.
                let (array_key, noun) = match self.tool_name.as_str() {
                    "explore.projects" => {
                        ("projects", ("tool_chrome.projects", "{count} projects"))
                    }
                    "explore.find" => ("matches", ("tool_chrome.hits", "{count} hits")),
                    _ => ("relations", ("tool_chrome.relations", "{count} relations")),
                };
                let is_relations = self.tool_name == "explore.relations";
                let entries = value.get(array_key).and_then(|v| v.as_array());
                self.state = ToolState::Succeeded;
                self.preview = entries
                    .map(|entries| {
                        entries
                            .iter()
                            .map(|entry| {
                                let field = |key: &str| {
                                    entry.get(key).and_then(|v| v.as_str()).unwrap_or("?")
                                };
                                if is_relations {
                                    format!(
                                        "{} → {} ({})",
                                        field("from"),
                                        field("to"),
                                        field("kind")
                                    )
                                } else if array_key == "projects" {
                                    format!("{} ({})", field("root"), field("kind"))
                                } else {
                                    format!("{} ({})", field("path"), field("kind"))
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let total = value
                    .get("total")
                    .or_else(|| value.get("count"))
                    .and_then(|v| v.as_u64())
                    .map_or(self.preview.len(), |n| {
                        usize::try_from(n).unwrap_or(usize::MAX)
                    });
                let truncated = value
                    .get("truncated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mut summary = match value.get("summary").and_then(|v| v.as_str()) {
                    Some(text) if array_key != "projects" => text.to_owned(),
                    _ => tr_args(noun.0, noun.1, &[("count", &total.to_string())]),
                };
                if truncated {
                    summary = message!(
                        "tool_chrome.truncated",
                        "{summary} (truncated)",
                        summary = summary
                    );
                }
                self.summary = Some(summary);
                self.hidden_lines = 0;
                self.full_output = pretty_print_json(&value.to_string())
                    .lines()
                    .map(str::to_owned)
                    .collect();
            }
            // Runde 4, Teil E: fehlt LaTeX, muss die Nutzerin das sehen —
            // Zusammenfassung mit den fehlenden Programmen, `user_message`
            // (je Hinweis eine Zeile) aufgeklappt statt verschluckt. Übrige
            // `latex.build`-Ergebnisse laufen über den generischen Arm.
            "latex.build"
                if value.get("status").and_then(|v| v.as_str()) == Some("not_installed") =>
            {
                let missing: Vec<&str> = value
                    .get("missing")
                    .and_then(|v| v.as_array())
                    .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
                    .unwrap_or_default();
                let message = value
                    .get("user_message")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| {
                        tr("tool_chrome.latex_unavailable", "LaTeX is not installed.")
                    });
                let lines: Vec<String> = message
                    .split(" · ")
                    .map(|part| part.trim().to_owned())
                    .filter(|part| !part.is_empty())
                    .collect();
                self.state = ToolState::Failed;
                self.summary = Some(message!(
                    "tool_chrome.latex_missing",
                    "LaTeX not installed: {programs}",
                    programs = missing.join(", ")
                ));
                self.preview = lines.clone();
                self.hidden_lines = 0;
                self.full_output = lines;
                self.expanded = true;
            }
            // Runde 5, Teil D: `fs.edit` liefert `{path, replacements,
            // diff_excerpt}`; die Zelle zeigt die Zahl der Ersetzungen und
            // den Diff-Ausschnitt als Vorschau.
            "fs.edit" => {
                let replacements = value
                    .get("replacements")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let path = value.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                let noun = if replacements == 1 {
                    ("tool_chrome.replacement", "{count} replacement in {path}")
                } else {
                    ("tool_chrome.replacements", "{count} replacements in {path}")
                };
                let diff: Vec<String> = value
                    .get("diff_excerpt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .lines()
                    .map(str::to_owned)
                    .collect();
                let changed: Vec<String> = diff
                    .iter()
                    .filter(|line| line.starts_with('-') || line.starts_with('+'))
                    .cloned()
                    .collect();
                self.state = ToolState::Succeeded;
                self.summary = Some(tr_args(
                    noun.0,
                    noun.1,
                    &[("count", &replacements.to_string()), ("path", path)],
                ));
                self.preview = changed
                    .iter()
                    .take(TOOL_CELL_COLLAPSED_LINES)
                    .cloned()
                    .collect();
                self.hidden_lines = changed.len().saturating_sub(self.preview.len());
                self.full_output = diff;
            }
            // R18 D-D: `job.*` zeigt Job, Zustand und Ausgang; der Befehl
            // steht nur in der ausgeklappten Darstellung, nie in der
            // eingeklappten Zelle.
            "job.start" | "job.status" if value.is_object() => {
                let status = value
                    .get("status")
                    .filter(|status| status.is_object())
                    .unwrap_or(value);
                let field = |key: &str| status.get(key).and_then(|v| v.as_str());
                let mut parts: Vec<String> = Vec::new();
                if let Some(outcome) = value.get("outcome").and_then(|v| v.as_str()) {
                    parts.push(outcome.to_owned());
                }
                parts.extend(field("job_id").map(str::to_owned));
                parts.extend(field("state").map(str::to_owned));
                if let Some(code) = status.get("exit_code").and_then(|v| v.as_i64()) {
                    parts.push(message!("tool_chrome.exit", "exit {code}", code = code));
                }
                let mut lines: Vec<String> = Vec::new();
                if let Some(command) = field("command") {
                    lines.push(message!(
                        "tool_chrome.command",
                        "Command: {command}",
                        command = command
                    ));
                }
                if let Some(cwd) = field("cwd") {
                    lines.push(format!("cwd: {cwd}"));
                }
                if let Some(last) = status.get("last_lines").and_then(|v| v.as_array()) {
                    lines.extend(
                        last.iter()
                            .filter_map(|line| line.as_str())
                            .map(str::to_owned),
                    );
                }
                self.state = ToolState::Succeeded;
                self.summary = if parts.is_empty() {
                    None
                } else {
                    Some(parts.join(" · "))
                };
                self.preview = Vec::new();
                self.hidden_lines = lines.len();
                self.full_output = lines;
            }
            "fs.search" | "fs.grep" => {
                let count = value
                    .get("matches")
                    .or_else(|| value.get("results"))
                    .and_then(|v| v.as_array())
                    .map(|matches| matches.len())
                    .unwrap_or(0);
                self.state = ToolState::Succeeded;
                self.summary = Some(message!("tool_chrome.hits", "{count} hits", count = count));
                self.preview = Vec::new();
                self.hidden_lines = 0;
                self.full_output = Vec::new();
            }
            _ => {
                self.state = ToolState::Succeeded;
                self.summary = None;
                let mut lines: Vec<String> = Vec::new();
                if let Some(text) = value.as_str() {
                    lines.extend(text.lines().map(str::to_owned));
                } else if let Some(object) = value.as_object() {
                    for (key, entry) in object.iter() {
                        let rendered = match entry.as_str() {
                            Some(text) => text.to_owned(),
                            None => entry.to_string(),
                        };
                        lines.push(format!("{key}: {rendered}"));
                    }
                } else {
                    lines.push(value.to_string());
                }
                self.preview = lines
                    .iter()
                    .take(TOOL_CELL_COLLAPSED_LINES)
                    .cloned()
                    .collect();
                self.hidden_lines = lines.len().saturating_sub(self.preview.len());
                self.full_output = lines;
            }
        }
    }

    /// Setzt eine kompakte Freigabe-Notiz nach einer Freigabe-Entscheidung.
    ///
    /// # Argumente
    /// - `note` (`&str`): z. B. `"✓ freigegeben"` oder `"✗ abgelehnt"`.
    pub(crate) fn set_approval_note(&mut self, note: &str) {
        self.approval_note = Some(note.to_owned());
    }

    /// Setzt den Ausklapp-Zustand direkt (Ctrl+O, sowohl „letzte" als auch
    /// „alle" — siehe `app.rs::ToolCellHandle::{toggle_expanded, set_expanded}`,
    /// die den vorherigen Zustand selbst über `is_expanded`/`expanded` liest
    /// und hier nur noch schreibt; ein eigenes `toggle_expanded` auf dieser
    /// Zelle wäre daher nie aufgerufen worden).
    pub(crate) fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
    }

    /// Baut den Dauer-/Ort-/Freigabe-Anhang der Kopfzeile (roh,
    /// unsanitisiert): ` · {duration}ms`/`s` wenn abgeschlossen, danach
    /// ` · {ort}` (R18 D-D, nur wenn bekannt) und ` · {approval_note}`.
    /// Leer, solange der Aufruf noch läuft und keine Notiz gesetzt ist.
    fn header_tail(&self) -> String {
        let mut text = String::new();
        if let Some(duration_ms) = self.duration_ms {
            if duration_ms < 1000 {
                text.push_str(&format!(" · {duration_ms}ms"));
            } else {
                text.push_str(&format!(" · {:.1}s", duration_ms as f64 / 1000.0));
            }
        }
        if let Some(placement) = &self.placement {
            text.push_str(" · ");
            text.push_str(&with_language(self.language, || placement_badge(placement)));
        }
        if let Some(note) = &self.approval_note {
            text.push_str(&format!(" · {note}"));
        }
        text
    }

    /// Rendert die Zelle mit explizitem [`ToolVerbosity`], unabhängig vom
    /// Ctrl+O-Zustand (`Verbose` verhält sich zusätzlich wie ausgeklappt).
    ///
    /// # Argumente
    /// - `width` (`u16`): Gesamtbreite in Spalten.
    /// - `theme` ([`style::Theme`]): aktives Farbschema.
    /// - `verbosity` ([`ToolVerbosity`]): `Compact` folgt `self.expanded`,
    ///   `Verbose` erzwingt Ausklappen und zeigt zusätzlich die rohen
    ///   Argumente.
    ///
    /// # Rückgabe
    /// Vollständig gerenderte Zeilen dieser Zelle.
    pub(crate) fn display_lines_with(
        &self,
        width: u16,
        theme: style::Theme,
        verbosity: ToolVerbosity,
    ) -> Vec<Line<'static>> {
        self.render_lines(width, theme, verbosity, self.expanded)
    }

    /// Wie [`ToolCell::display_lines_with`], aber mit explizitem
    /// Ausklapp-Zustand `expanded_flag` statt `self.expanded` — für eine
    /// einzelne Zelle in einer Reducer-Projektion, deren Gruppe Ctrl+O
    /// ausklappt (PL-97 M3).
    pub(crate) fn render_lines(
        &self,
        width: u16,
        theme: style::Theme,
        verbosity: ToolVerbosity,
        expanded_flag: bool,
    ) -> Vec<Line<'static>> {
        self.render_lines_with_label(width, theme, verbosity, expanded_flag, None)
    }

    /// A live projection can own its title after the underlying call completes.
    /// Override only the rendered label; the child keeps its historical data.
    fn render_lines_with_label(
        &self,
        width: u16,
        theme: style::Theme,
        verbosity: ToolVerbosity,
        expanded_flag: bool,
        label_override: Option<&str>,
    ) -> Vec<Line<'static>> {
        let label = label_override
            .map(str::to_owned)
            .or_else(|| self.live_label.as_ref().map(ToolLabelPresentation::render))
            .unwrap_or_else(|| self.label.clone());
        let verbose = matches!(verbosity, ToolVerbosity::Verbose);
        let expanded = expanded_flag || verbose;

        let (glyph_style, dot_glyph) = match self.state {
            ToolState::Running => (style::dim_style(theme), "● "),
            ToolState::Succeeded => (style::success_style(theme), "● "),
            ToolState::Failed => (style::error_style(theme), "● "),
        };
        let label_style = Style::default().add_modifier(Modifier::BOLD);
        let dim = style::dim_style(theme);

        let mut lines: Vec<Line<'static>> = Vec::new();

        // Aktivitätsmodus (PL-97 M3, aus PR #76 B11a): genau eine Kopfzeile —
        // Statuspunkt, Label, Zusammenfassung, Dauer; keine rohen Argumente,
        // kein Ergebnistext. Ausklappen bleibt über `self.expanded` möglich.
        if verbosity == ToolVerbosity::Activity && !expanded_flag {
            let tail = match &self.summary {
                Some(summary) => format!(" · {summary}{}", self.header_tail()),
                None => self.header_tail(),
            };
            push_header_line(
                &mut lines,
                HeaderPart {
                    // Fehlschlag nicht nur farblich, sondern per Textmarke zeigen.
                    text: if self.state == ToolState::Failed {
                        "✗ "
                    } else {
                        dot_glyph
                    },
                    style: glyph_style,
                },
                HeaderPart {
                    text: &label,
                    style: label_style,
                },
                HeaderPart {
                    text: &tail,
                    style: dim,
                },
                width,
            );
            return lines;
        }

        // Kopfzeile: Statuspunkt + fettes Label + gedimmte Dauer/Notiz,
        // wortweise umgebrochen wie die übrigen Zellen dieser Datei.
        push_header_line(
            &mut lines,
            HeaderPart {
                text: dot_glyph,
                style: glyph_style,
            },
            HeaderPart {
                text: &label,
                style: label_style,
            },
            HeaderPart {
                text: &self.header_tail(),
                style: dim,
            },
            width,
        );

        if verbose {
            let pretty = pretty_print_json(&self.arguments_json);
            let arg_lines: Vec<&str> = pretty.lines().collect();
            for raw in arg_lines.iter().take(TOOL_CELL_VERBOSE_ARGUMENT_LINES) {
                push_indented_wrapped(&mut lines, raw, width, TOOL_RESULT_CONTINUATION, dim);
            }
            if arg_lines.len() > TOOL_CELL_VERBOSE_ARGUMENT_LINES {
                let elided = arg_lines.len() - TOOL_CELL_VERBOSE_ARGUMENT_LINES;
                let note = message!(
                    "tool_chrome.arguments_hidden",
                    "… +{count} argument lines",
                    count = elided
                );
                push_indented_wrapped(&mut lines, &note, width, TOOL_RESULT_CONTINUATION, dim);
            }
        }

        let mut body_first = true;
        let push_body = |content: &str, lines: &mut Vec<Line<'static>>, body_first: &mut bool| {
            let lead = if *body_first {
                *body_first = false;
                TOOL_RESULT_LEAD
            } else {
                TOOL_RESULT_CONTINUATION
            };
            push_indented_wrapped(lines, content, width, lead, dim);
        };

        if let Some(summary) = &self.summary {
            push_body(summary, &mut lines, &mut body_first);
        }

        // Beide Zweige rechnen in umgebrochenen Bildschirmzeilen (Vorbild
        // `ReasoningHistoryCell`): eine einzelne 64-KiB-Zeile darf weder
        // eingeklappt noch ausgeklappt den Bildschirm füllen.
        if expanded {
            let hidden = self.push_body_rows(
                &mut lines,
                &mut body_first,
                self.full_output.iter(),
                TOOL_CELL_EXPANDED_LINES,
                width,
                dim,
            );
            if hidden > 0 {
                push_body(
                    &message!("tool_chrome.hidden", "… +{count} lines", count = hidden),
                    &mut lines,
                    &mut body_first,
                );
            }
        } else {
            let mut hidden = self.push_body_rows(
                &mut lines,
                &mut body_first,
                self.preview.iter(),
                TOOL_CELL_COLLAPSED_LINES,
                width,
                dim,
            );
            hidden += self
                .hidden_tail()
                .iter()
                .map(|row| wrapped_row_count(row, width, TOOL_RESULT_CONTINUATION))
                .sum::<usize>();
            if hidden > 0 {
                let note = message!(
                    "tool_chrome.expand",
                    "… +{count} lines (ctrl+o to expand)",
                    count = hidden
                );
                push_body(&note, &mut lines, &mut body_first);
            }
        }

        lines
    }

    /// Rendert `rows` als Ergebniszeilen mit einem Budget von höchstens
    /// `max_rows` **umgebrochenen Bildschirmzeilen** (siehe
    /// [`push_indented_wrapped_capped`]).
    ///
    /// # Argumente
    /// - `lines`: Ziel-Vektor.
    /// - `body_first`: `true`, solange noch keine Ergebniszeile gerendert
    ///   wurde (dann erhält die nächste Zeile [`TOOL_RESULT_LEAD`]).
    /// - `rows`: die logischen Zeilen.
    /// - `max_rows`: Budget in Bildschirmzeilen.
    /// - `width`: Gesamtbreite in Spalten.
    /// - `style`: Stil der Zeilen.
    ///
    /// # Rückgabe
    /// Zahl der wegen des Budgets nicht gezeigten Bildschirmzeilen (Rest der
    /// zuletzt gekürzten Zeile plus alle folgenden Zeilen, umgebrochen).
    fn push_body_rows<'a>(
        &self,
        lines: &mut Vec<Line<'static>>,
        body_first: &mut bool,
        rows: impl Iterator<Item = &'a String>,
        max_rows: usize,
        width: u16,
        style: Style,
    ) -> usize {
        let mut remaining = max_rows;
        let mut hidden = 0usize;
        for row in rows {
            if remaining == 0 {
                hidden += wrapped_row_count(row, width, TOOL_RESULT_CONTINUATION);
                continue;
            }
            let lead = if *body_first {
                TOOL_RESULT_LEAD
            } else {
                TOOL_RESULT_CONTINUATION
            };
            let before = lines.len();
            hidden += push_indented_wrapped_capped(lines, row, width, lead, style, remaining);
            *body_first = false;
            remaining = remaining.saturating_sub(lines.len() - before);
        }
        hidden
    }

    /// Die bei eingeklappter Darstellung zusätzlich zur Vorschau
    /// verborgenen logischen Zeilen: die letzten `hidden_lines` Einträge
    /// von `full_output`.
    ///
    /// # Beschreibung
    /// In allen Zweigen von [`ToolCell::apply_success`]/`apply_error`, die
    /// `hidden_lines > 0` setzen, folgen die verborgenen Zeilen in
    /// `full_output` auf die Vorschau. Bei `shell.exec` (Vorschau aus
    /// nicht-leeren Zeilen) ist das eine Näherung: gezählt werden die
    /// letzten `hidden_lines` Zeilen, leere eingeschlossen — sie überlappen
    /// die Vorschau nie.
    fn hidden_tail(&self) -> &[String] {
        let start = self.full_output.len().saturating_sub(self.hidden_lines);
        &self.full_output[start..]
    }
}

impl HistoryCell for ToolCell {
    /// Rendert mit `verbosity = Compact`, d. h. gesteuert allein über
    /// `self.expanded`. Siehe [`ToolCell::display_lines_with`].
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        self.display_lines_with(width, theme, ToolVerbosity::Compact)
    }
}

/// Teilt `text` an der `char_index`-ten Zeichengrenze (nicht Byte-Index) in
/// zwei Teile. Hilfsfunktion für [`push_header_line`], die Label (fett) und
/// Dauer/Notiz-Anhang (gedimmt) getrennt stylen muss, auch wenn beide in
/// derselben umgebrochenen Zeile landen.
fn split_at_char(text: &str, char_index: usize) -> (&str, &str) {
    match text.char_indices().nth(char_index) {
        Some((byte_index, _)) => (&text[..byte_index], &text[byte_index..]),
        None => (text, ""),
    }
}

/// Text und Stil eines Kopfzeilen-Teils für [`push_header_line`].
///
/// Bündelt die drei zusammengehörigen Text/Stil-Paare (Statuspunkt, Label,
/// Anhang) zu je einem Argument, damit `push_header_line` nicht mehr als
/// die von Clippys `too_many_arguments` erlaubte Parameterzahl braucht.
struct HeaderPart<'a> {
    /// Anzuzeigender Text (unsanitisiert bei `label`/`tail`, siehe Aufrufer).
    text: &'a str,
    /// Stil, mit dem `text` gerendert wird.
    style: Style,
}

/// Rendert die Kopfzeile einer [`ToolCell`]: Statuspunkt (`glyph`) auf der
/// ersten Zeile, gefolgt vom fett gestylten `label` und dem gedimmt
/// gestylten `tail` (Dauer/Freigabe-Notiz) — wortweise auf `width`
/// umgebrochen wie jede andere Zelle dieser Datei. Anders als
/// [`push_indented_wrapped`] trägt diese Funktion **zwei** Stile in
/// derselben logischen Zeile; bricht der Umbruch mitten im Übergang von
/// Label zu Anhang, wird genau diese eine Teilzeile an der Zeichengrenze in
/// zwei Spans aufgeteilt (siehe [`split_at_char`]).
///
/// # Argumente
/// - `lines`: Ziel-Vektor, an das die Kopfzeile(n) angehängt werden.
/// - `glyph`: Präfix der ersten Zeile (Statuspunkt) samt Stil.
/// - `label`: fett gestylter Werkzeugname/Label samt Stil.
/// - `tail`: gedimmt gestylter Anhang (Dauer, Freigabe-Notiz) samt Stil.
/// - `width`: Gesamtbreite in Spalten (inklusive Präfix).
fn push_header_line(
    lines: &mut Vec<Line<'static>>,
    glyph: HeaderPart<'_>,
    label: HeaderPart<'_>,
    tail: HeaderPart<'_>,
    width: u16,
) {
    let prefix_len = 2_u16;
    let text_width = width.saturating_sub(prefix_len).max(1);
    let sanitized_label = sanitize_inline(label.text);
    let sanitized_tail = sanitize_inline(tail.text);
    let label_chars = sanitized_label.chars().count();
    let combined = format!("{sanitized_label}{sanitized_tail}");
    let wrapped = wrap_plain(&combined, text_width);

    if wrapped.is_empty() {
        lines.push(Line::from(Span::styled(glyph.text.to_owned(), glyph.style)));
        return;
    }

    let mut consumed = 0usize;
    for (i, piece) in wrapped.into_iter().enumerate() {
        let raw: String = piece.spans.iter().map(|s| s.content.as_ref()).collect();
        let line_chars = raw.chars().count();
        let prefix_span = if i == 0 {
            Span::styled(glyph.text.to_owned(), glyph.style)
        } else {
            Span::raw("  ")
        };
        let mut spans = vec![prefix_span];
        if consumed >= label_chars {
            spans.push(Span::styled(raw, tail.style));
        } else if consumed + line_chars <= label_chars {
            spans.push(Span::styled(raw, label.style));
        } else {
            let split_at = label_chars - consumed;
            let (head, tail_piece) = split_at_char(&raw, split_at);
            spans.push(Span::styled(head.to_owned(), label.style));
            spans.push(Span::styled(tail_piece.to_owned(), tail.style));
        }
        lines.push(Line::from(spans));
        consumed += line_chars;
    }
}

/// Bricht `content` auf `width` um und hängt jede Teilzeile mit `lead` (erste
/// Teilzeile) bzw. gleich breiten Leerzeichen (Folgezeilen) versehen an
/// `lines` an — Fortsetzungszeilen bleiben so bündig unter dem Text der
/// ersten Zeile. Jede Zeile wird über [`sanitize_inline`] terminal-sicher
/// gemacht, bevor sie den `ratatui`-Buffer erreicht (W1-08).
fn push_indented_wrapped(
    lines: &mut Vec<Line<'static>>,
    content: &str,
    width: u16,
    lead: &str,
    style: Style,
) {
    let lead_width = u16::try_from(lead.chars().count()).unwrap_or(u16::MAX);
    let inner_width = width.saturating_sub(lead_width).max(1);
    let sanitized = sanitize_inline(content);
    let wrapped = wrap_plain(&sanitized, inner_width);
    let continuation = " ".repeat(lead.chars().count());
    if wrapped.is_empty() {
        lines.push(Line::from(Span::styled(lead.to_owned(), style)));
        return;
    }
    for (i, piece) in wrapped.into_iter().enumerate() {
        let raw: String = piece.spans.iter().map(|s| s.content.as_ref()).collect();
        let prefix = if i == 0 { lead } else { continuation.as_str() };
        lines.push(Line::from(Span::styled(format!("{prefix}{raw}"), style)));
    }
}

/// Zahl der Bildschirmzeilen, die [`push_indented_wrapped`] für `content`
/// bei Breite `width` und Präfix `lead` erzeugen würde (mindestens 1).
fn wrapped_row_count(content: &str, width: u16, lead: &str) -> usize {
    let lead_width = u16::try_from(lead.chars().count()).unwrap_or(u16::MAX);
    let inner_width = width.saturating_sub(lead_width).max(1);
    wrap_plain(&sanitize_inline(content), inner_width)
        .len()
        .max(1)
}

/// Wie [`push_indented_wrapped`], aber mit höchstens `max_rows`
/// Bildschirmzeilen.
///
/// # Beschreibung
/// Passt `content` umgebrochen nicht in `max_rows` Zeilen, endet die letzte
/// gezeigte Zeile mit `…` (bei voller Breite ersetzt `…` das letzte
/// Zeichen). Bei `max_rows == 0` wird nichts angehängt.
///
/// # Argumente
/// - `lines`: Ziel-Vektor.
/// - `content`: die (unsanitisierte) logische Zeile.
/// - `width`: Gesamtbreite in Spalten (inklusive Präfix).
/// - `lead`: Präfix der ersten Teilzeile (Folgezeilen gleich breit eingerückt).
/// - `style`: Stil aller Teilzeilen.
/// - `max_rows`: Höchstzahl der angehängten Bildschirmzeilen.
///
/// # Rückgabe
/// Zahl der nicht gezeigten Bildschirmzeilen dieser logischen Zeile.
fn push_indented_wrapped_capped(
    lines: &mut Vec<Line<'static>>,
    content: &str,
    width: u16,
    lead: &str,
    style: Style,
    max_rows: usize,
) -> usize {
    let lead_chars = lead.chars().count();
    let lead_width = u16::try_from(lead_chars).unwrap_or(u16::MAX);
    let inner_width = width.saturating_sub(lead_width).max(1);
    let sanitized = sanitize_inline(content);
    let wrapped: Vec<String> = wrap_plain(&sanitized, inner_width)
        .into_iter()
        .map(|piece| piece.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    let total = wrapped.len().max(1);
    if max_rows == 0 {
        return total;
    }
    if wrapped.is_empty() {
        lines.push(Line::from(Span::styled(lead.to_owned(), style)));
        return 0;
    }
    let shown = wrapped.len().min(max_rows);
    let hidden = wrapped.len() - shown;
    let continuation = " ".repeat(lead_chars);
    for (i, raw) in wrapped.into_iter().take(shown).enumerate() {
        let prefix = if i == 0 { lead } else { continuation.as_str() };
        let text = if hidden > 0 && i + 1 == shown {
            crate::status_line::fit_width(&format!("{raw}…"), usize::from(inner_width))
        } else {
            raw
        };
        lines.push(Line::from(Span::styled(format!("{prefix}{text}"), style)));
    }
    hidden
}

/// Sammelzelle für zusammengehörige Werkzeugaufrufe: aufeinanderfolgende
/// beobachtende Aufrufe auf Pfaden (`fs.read`, `fs.search`, `fs.grep`,
/// `fs.list`, `fs.glob`, `doc.read_pdf`) oder genau eine Projektion des
/// Aktivitäts-Reducers (PL-97 M3, siehe [`ToolGroupKind`]).
///
/// # Beschreibung
/// [`ToolGroupKind::Reads`] (Default, [`ToolGroupCell::new`]): eingeklappt
/// eine Sammelzeile mit Zählern je Kategorie (`"N Dateien gelesen, N Muster
/// gesucht, N Verzeichnisse gelistet"`, nur nicht-leere Kategorien);
/// ausgeklappt rendert sie jede enthaltene [`ToolCell`] einzeln über deren
/// eigene [`HistoryCell::display_lines`]. Die Kategorie kommt aus dem
/// Aktivitätsdeskriptor des Werkzeugs (Verb `read`, `search`/`grep`,
/// `list`/`glob`), nicht aus einer Namensliste.
///
/// [`ToolGroupKind::Activity`] ([`ToolGroupCell::for_projection`]): eine
/// Projektion (`file-edit-read-loop@1`, `job-lifecycle@1`), die sich an Ort
/// und Stelle fortschreibt. Mit nur einer Zelle sieht sie genau wie diese
/// Zelle aus; ab zwei Zellen eine kompakte Zeile aus dem Reducer-Stand
/// (`● A · Edit ×1 · Read ×3`, `● Job(build) · läuft · status ×2`), jeder
/// Fehlschlag bleibt als `✗` sichtbar. Ctrl+O zeigt die einzelnen Aufrufe.
///
/// Welche Aufrufe in welche Gruppe gehören, entscheidet der Reducer im
/// Adapter (`crate::app::activity_glue`); [`ToolGroupCell::accepts`] bleibt
/// das Deskriptor-Prädikat für die Lese-Gruppen der Kind-Live-Blöcke.
///
/// # Felder
/// - `cells` (`Vec<SharedToolCell>`): die gruppierten Zellen in
///   Ankunftsreihenfolge.
/// - `expanded` (`bool`): Nutzer-Umschalter (Ctrl+O).
/// - `kind` ([`ToolGroupKind`]): Lese-Gruppe oder Reducer-Projektion.
///
/// # Spec-Referenz
/// Plan Schritt 2 („Gruppierung“), Contract-Slice A5; PL-97 §3.5 „TUI
/// adapter“, PL-71/03.
///
/// # Semantische Grenze
/// - die enthaltenen `ToolCell`s und ihre `ToolCallId`s bleiben die
///   konkreten Laufzeitbeobachtungen;
/// - eine kompakte Sammelzeile ist nur eine abgeleitete Projektion und darf
///   die zugrunde liegenden Aufrufe nicht aus Verlauf/Audit entfernen;
/// - Gruppierung oder Mustererkennung ist ausdrücklich **keine
///   Authority-Schicht**: sie verändert weder Tool-Berechtigungen noch
///   Approval-Entscheidungen.
#[derive(Debug)]
pub(crate) struct ToolGroupCell {
    /// Locale of this generated historical presentation. Never inferred from text.
    pub(crate) language: UiLanguage,
    /// Die gruppierten Zellen in Ankunftsreihenfolge.
    pub cells: Vec<SharedToolCell>,
    /// Nutzer-Umschalter (Ctrl+O).
    pub expanded: bool,
    /// Lese-Gruppe oder Reducer-Projektion (PL-97 M3).
    pub kind: ToolGroupKind,
}

/// What a [`ToolGroupCell`] stands for (PL-97 M3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolGroupKind {
    /// Consecutive observing calls on paths: one or more
    /// `file-read-burst@1` instances opened one after another, rendered as
    /// the category tally (`"2 Dateien gelesen, 1 Muster gesucht"`).
    Reads,
    /// Exactly one reducer projection, updated in place.
    Activity(Box<ActivityProjection>),
}

/// Reducer-backed state of a [`ToolGroupKind::Activity`] group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActivityProjection {
    /// Title of the compact line: the path (`src/a.rs`) or the job label
    /// (`Job(build)`). Raw; sanitized when rendered.
    pub(crate) title: String,
    live_title: Option<ToolLabelPresentation>,
    /// Latest snapshot of the projection (`ProjectionUpdate::instance`).
    pub(crate) instance: PatternInstance,
}

impl Default for ToolGroupCell {
    /// Entspricht [`ToolGroupCell::new`] (leer, eingeklappt).
    fn default() -> Self {
        Self::new()
    }
}

impl ToolGroupCell {
    /// Erzeugt eine leere Lese-Gruppe (eingeklappt, ohne Zellen).
    pub(crate) fn new() -> Self {
        Self {
            language: crate::i18n::current_language(),
            cells: Vec::new(),
            expanded: false,
            kind: ToolGroupKind::Reads,
        }
    }

    /// An empty group for one reducer projection (PL-97 M3), titled `title`.
    pub(crate) fn for_projection(title: String, instance: PatternInstance) -> Self {
        Self {
            language: crate::i18n::current_language(),
            cells: Vec::new(),
            expanded: false,
            kind: ToolGroupKind::Activity(Box::new(ActivityProjection {
                title,
                live_title: None,
                instance,
            })),
        }
    }

    /// Keeps only the owned job-title semantics needed while its run is live.
    pub(crate) fn for_projection_with_call(
        title: String,
        instance: PatternInstance,
        call: &ToolCall,
    ) -> Self {
        let live_title = if instance.pattern == PatternId::JOB_LIFECYCLE {
            if call.name.as_str() == "job.start" {
                ToolLabelPresentation::from_call(call)
            } else {
                instance.key.as_ref().and_then(|key| match key {
                    harw_activity::ActivityKey::Job(id) => Some(ToolLabelPresentation::Template {
                        key: "tool_chrome.job",
                        english: "Job({name})",
                        args: vec![("name", id.clone())],
                    }),
                    _ => None,
                })
            }
        } else {
            None
        };
        let mut group = Self::for_projection(title, instance);
        if let ToolGroupKind::Activity(projection) = &mut group.kind {
            projection.live_title = live_title;
        }
        group
    }

    fn has_live_presentation(&self) -> bool {
        self.tally().running > 0
            || matches!(&self.kind, ToolGroupKind::Activity(projection) if projection.instance.state.counts.running > 0)
    }

    /// Takes over a newer snapshot of the group's projection.
    ///
    /// Ignored for a read group, for another projection and for a revision
    /// that is not newer than the one shown (PL-71: consumers drop stale
    /// updates).
    ///
    /// # Returns
    /// `true` when the snapshot changed.
    pub(crate) fn update_projection(&mut self, instance: &PatternInstance) -> bool {
        let ToolGroupKind::Activity(projection) = &mut self.kind else {
            return false;
        };
        if projection.instance.id != instance.id
            || instance.revision <= projection.instance.revision
        {
            return false;
        }
        projection.instance = instance.clone();
        true
    }

    /// Hängt eine weitere Zelle an die Gruppe an.
    ///
    /// # Argumente
    /// - `cell` ([`SharedToolCell`]): die anzuhängende, bereits geteilte
    ///   Zelle (dieselbe Instanz, die auch `TurnEvent::ToolCallCompleted`
    ///   fortschreibt).
    pub(crate) fn push(&mut self, cell: SharedToolCell) {
        self.cells.push(cell);
    }

    /// Prüft, ob ein Werkzeug in eine Lese-Gruppe passt.
    ///
    /// # Beschreibung
    /// PL-97 M3: entschieden über den Aktivitätsdeskriptor
    /// ([`harw_registry_defaults::activity_for`]) statt über eine
    /// Namensliste: bekannte Semantik, Effekt `observe`, Ressourcenfeld
    /// `path` — genau die Aufrufe, die `file-read-burst@1` bündelt.
    ///
    /// # Argumente
    /// - `tool_name` (`&str`): der zu prüfende Werkzeugname.
    ///
    /// # Rückgabe
    /// `true` für `fs.read`, `fs.search`, `fs.grep`, `fs.list`, `fs.glob`,
    /// `doc.read_pdf`; sonst `false` (z. B. `shell.exec`, `fs.write`,
    /// unbekannte Werkzeuge — jeder Aufruf mit Seiteneffekten oder
    /// unbekanntem Verhalten bleibt eine eigene, einzeln sichtbare Zelle).
    pub(crate) fn accepts(tool_name: &str) -> bool {
        harw_registry_defaults::activity_for(tool_name).is_some_and(|descriptor| {
            descriptor.is_known()
                && descriptor.effect == Effect::Observe
                && descriptor.resource_field.as_deref() == Some("path")
        })
    }

    /// Zählt Kategorie- und Fehlschlags-Vorkommen über alle enthaltenen
    /// Zellen. Ein vergifteter Lock zählt als `Running` (konservativ: eher
    /// zu viel „läuft noch“ anzeigen als einen Fehler zu verschlucken).
    fn tally(&self) -> ToolGroupTally {
        let mut tally = ToolGroupTally::default();
        for cell in &self.cells {
            let Ok(guard) = cell.lock() else {
                tally.running += 1;
                continue;
            };
            // Kategorie aus dem Verb des Deskriptors, nicht aus dem Namen.
            let verb = harw_registry_defaults::activity_for(&guard.tool_name)
                .map(|descriptor| descriptor.verb.into_owned());
            match verb.as_deref() {
                Some("read") => tally.read += 1,
                Some("search" | "grep") => tally.search += 1,
                Some("list" | "glob") => tally.list += 1,
                _ => tally.other += 1,
            }
            match guard.state {
                ToolState::Running => tally.running += 1,
                ToolState::Failed => tally.failed += 1,
                ToolState::Succeeded => {}
            }
        }
        tally
    }

    /// Rendert die Gruppe mit explizitem [`ToolVerbosity`] (siehe
    /// [`ToolCell::display_lines_with`] für die Bedeutung von `Verbose` und
    /// `Activity`).
    pub(crate) fn display_lines_with(
        &self,
        width: u16,
        theme: style::Theme,
        verbosity: ToolVerbosity,
    ) -> Vec<Line<'static>> {
        with_language(
            if self.has_live_presentation() {
                crate::i18n::current_language()
            } else {
                self.language
            },
            || self.localized_lines(width, theme, verbosity),
        )
    }

    fn localized_lines(
        &self,
        width: u16,
        theme: style::Theme,
        verbosity: ToolVerbosity,
    ) -> Vec<Line<'static>> {
        let expanded = self.expanded || matches!(verbosity, ToolVerbosity::Verbose);
        if let ToolGroupKind::Activity(projection) = &self.kind {
            return self.activity_lines(projection, expanded, width, theme, verbosity);
        }

        if expanded {
            let mut lines: Vec<Line<'static>> = Vec::new();
            self.push_cells(&mut lines, width, theme, verbosity);
            return lines;
        }

        let tally = self.tally();
        let mut parts: Vec<String> = Vec::new();
        if tally.read > 0 {
            parts.push(if tally.read == 1 {
                message!(
                    "activity_chrome.read_one",
                    "{count} file read",
                    count = tally.read
                )
            } else {
                message!(
                    "activity_chrome.read_many",
                    "{count} files read",
                    count = tally.read
                )
            });
        }
        if tally.search > 0 {
            parts.push(message!(
                "activity_chrome.searches",
                "{count} patterns searched",
                count = tally.search
            ));
        }
        if tally.list > 0 {
            parts.push(if tally.list == 1 {
                message!(
                    "activity_chrome.list_one",
                    "{count} directory listed",
                    count = tally.list
                )
            } else {
                message!(
                    "activity_chrome.list_many",
                    "{count} directories listed",
                    count = tally.list
                )
            });
        }
        if tally.other > 0 {
            parts.push(if tally.other == 1 {
                message!(
                    "activity_chrome.other_one",
                    "{count} other read",
                    count = tally.other
                )
            } else {
                message!(
                    "activity_chrome.other_many",
                    "{count} other reads",
                    count = tally.other
                )
            });
        }

        let summary = if parts.is_empty() {
            tr("activity_chrome.no_tools", "0 tools").to_owned()
        } else {
            parts.join(", ")
        };

        let glyph_style = if tally.failed > 0 {
            style::error_style(theme)
        } else if tally.running > 0 {
            style::dim_style(theme)
        } else {
            style::success_style(theme)
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        push_header_line(
            &mut lines,
            HeaderPart {
                text: "● ",
                style: glyph_style,
            },
            HeaderPart {
                text: &summary,
                style: Style::default().add_modifier(Modifier::BOLD),
            },
            HeaderPart {
                text: "",
                style: style::dim_style(theme),
            },
            width,
        );

        if tally.failed > 0 {
            let note = message!(
                "activity_chrome.failed_count",
                "{count} failed",
                count = tally.failed
            );
            push_indented_wrapped(
                &mut lines,
                &note,
                width,
                TOOL_RESULT_LEAD,
                style::error_style(theme),
            );
        }

        lines
    }

    /// Rendert jede enthaltene Zelle einzeln (ausgeklappte Ansicht).
    /// `Activity` zeigt ausgeklappt die Details wie `Compact`; nur `Verbose`
    /// reicht die rohen Argumente an die Zellen durch.
    fn push_cells(
        &self,
        lines: &mut Vec<Line<'static>>,
        width: u16,
        theme: style::Theme,
        verbosity: ToolVerbosity,
    ) {
        let child_verbosity = match verbosity {
            ToolVerbosity::Verbose => ToolVerbosity::Verbose,
            ToolVerbosity::Activity | ToolVerbosity::Compact => ToolVerbosity::Compact,
        };
        for cell in &self.cells {
            let Ok(guard) = cell.lock() else {
                lines.push(Line::from(Span::styled(
                    tr("tool_chrome.lock", "⚠ Tool cell unreadable (poisoned lock)"),
                    style::warning_style(theme),
                )));
                continue;
            };
            lines.extend(guard.display_lines_with(width, theme, child_verbosity));
        }
    }

    /// Rendert eine [`ToolGroupKind::Activity`]-Gruppe (PL-97 M3).
    ///
    /// A sole child keeps its own layout and historical data; an active job
    /// projection supplies its live title. Larger groups show the reducer
    /// summary, followed by individual calls when expanded.
    fn activity_lines(
        &self,
        projection: &ActivityProjection,
        expanded: bool,
        width: u16,
        theme: style::Theme,
        verbosity: ToolVerbosity,
    ) -> Vec<Line<'static>> {
        if self.cells.len() == 1
            && let Some(cell) = self.cells.first()
        {
            let live_title = if self.has_live_presentation() {
                projection
                    .live_title
                    .as_ref()
                    .map(ToolLabelPresentation::render)
            } else {
                None
            };
            return match cell.lock() {
                Ok(guard) => guard.render_lines_with_label(
                    width,
                    theme,
                    verbosity,
                    guard.expanded || expanded,
                    live_title.as_deref(),
                ),
                Err(_) => vec![Line::from(Span::styled(
                    tr("tool_chrome.lock", "⚠ Tool cell unreadable (poisoned lock)"),
                    style::warning_style(theme),
                ))],
            };
        }

        let instance = &projection.instance;
        let counts = instance.state.counts;
        let any_cell_running = self.cells.iter().any(|cell| {
            cell.lock()
                .map(|guard| guard.state == ToolState::Running)
                .unwrap_or(true)
        });
        let (glyph, glyph_style) = if counts.failed > 0 {
            ("✗ ", style::error_style(theme))
        } else if counts.running > 0 || any_cell_running {
            ("● ", style::dim_style(theme))
        } else {
            ("● ", style::success_style(theme))
        };
        let tail = activity_tail(instance);
        let title = if self.has_live_presentation() {
            projection
                .live_title
                .as_ref()
                .map(ToolLabelPresentation::render)
                .unwrap_or_else(|| projection.title.clone())
        } else {
            projection.title.clone()
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        push_header_line(
            &mut lines,
            HeaderPart {
                text: glyph,
                style: glyph_style,
            },
            HeaderPart {
                text: &title,
                style: Style::default().add_modifier(Modifier::BOLD),
            },
            HeaderPart {
                text: &tail,
                style: style::dim_style(theme),
            },
            width,
        );
        if counts.failed > 0 && verbosity != ToolVerbosity::Activity {
            push_indented_wrapped(
                &mut lines,
                &message!(
                    "activity_chrome.failed_count",
                    "{count} failed",
                    count = counts.failed
                ),
                width,
                TOOL_RESULT_LEAD,
                style::error_style(theme),
            );
        }
        if expanded {
            self.push_cells(&mut lines, width, theme, verbosity);
        }
        lines
    }
}

/// Anhang der kompakten Zeile einer Reducer-Projektion (PL-97 M3, PL-71/03):
/// - `file-edit-read-loop@1`: ` · Edit ×1 · Read ×3` (Verben in der
///   Reihenfolge ihres ersten Auftretens, ein Fehlschlag als ` ✗n` am Verb),
///   dazu ` · N läuft`, solange Aufrufe laufen;
/// - `job-lifecycle@1`: ` · <Zustand> · status ×2 · logs ×1` (ohne `start`
///   und den Lauf selbst, die Titel bzw. Zustand stellen).
fn activity_tail(instance: &PatternInstance) -> String {
    let is_job = instance.pattern == PatternId::JOB_LIFECYCLE;
    let mut parts: Vec<String> = Vec::new();
    if is_job {
        parts.push(job_phase_text(instance).to_owned());
    }
    for tally in &instance.state.verbs {
        let verb = tally.verb.as_ref();
        if is_job && matches!(verb, "start" | "run") {
            continue;
        }
        let shown = match verb {
            "read" | "edit" | "write" | "search" | "grep" | "list" | "glob" | "status" | "logs"
            | "stop" => activity_verb_text(verb),
            other if is_job => other.to_owned(),
            other => capitalize(other),
        };
        let mut part = format!("{shown} ×{}", tally.counts.total);
        if tally.counts.failed > 0 {
            part.push_str(&format!(" ✗{}", tally.counts.failed));
        }
        parts.push(part);
    }
    if !is_job && instance.state.counts.running > 0 {
        parts.push(message!(
            "activity_chrome.running_count",
            "{count} running",
            count = instance.state.counts.running
        ));
    }
    parts
        .iter()
        .map(|part| format!(" · {part}"))
        .collect::<String>()
}

/// Zustand eines Jobs aus seiner Lauf-Konstituente (`run`, nach dem Rebase
/// `Call(C) → Job(W)`); vor der Bindung `startet` bzw. `nicht gestartet`.
pub(crate) fn job_phase_text(instance: &PatternInstance) -> &'static str {
    let run = instance
        .state
        .members
        .iter()
        .find(|member| member.verb == "run");
    match run.map(|member| &member.status) {
        Some(ConstituentStatus::Running) => tr("activity_chrome.phase_running", "running"),
        Some(ConstituentStatus::Succeeded) => tr("activity_chrome.phase_finished", "finished"),
        Some(ConstituentStatus::Failed { .. }) => tr("activity_chrome.phase_failed", "failed"),
        Some(ConstituentStatus::Cancelled) => tr("activity_chrome.phase_stopped", "stopped"),
        None if instance.is_terminal() => tr("activity_chrome.phase_not_started", "not started"),
        None => tr("activity_chrome.phase_starting", "starting"),
    }
}

/// Presentation only; serialized node values and reducer identities remain unchanged.
pub(crate) fn plan_node_status_text(value: harw_plan::PlanNodeStatus) -> &'static str {
    match value {
        harw_plan::PlanNodeStatus::Draft => tr("activity_chrome.node_draft", "Draft"),
        harw_plan::PlanNodeStatus::Ready => tr("activity_chrome.node_ready", "Ready"),
        harw_plan::PlanNodeStatus::InProgress => {
            tr("activity_chrome.node_inprogress", "In progress")
        }
        harw_plan::PlanNodeStatus::Blocked => tr("activity_chrome.node_blocked", "Blocked"),
        harw_plan::PlanNodeStatus::Completed => tr("activity_chrome.node_completed", "Completed"),
        harw_plan::PlanNodeStatus::Superseded => {
            tr("activity_chrome.node_superseded", "Superseded")
        }
        harw_plan::PlanNodeStatus::Invalidated => {
            tr("activity_chrome.node_invalidated", "Invalidated")
        }
    }
}

/// Presentation only; serialized node values and reducer identities remain unchanged.
pub(crate) fn plan_node_kind_text(value: harw_plan::PlanNodeKind) -> &'static str {
    match value {
        harw_plan::PlanNodeKind::Research => tr("activity_chrome.node_research", "Research"),
        harw_plan::PlanNodeKind::Explore => tr("activity_chrome.node_explore", "Explore"),
        harw_plan::PlanNodeKind::Analysis => tr("activity_chrome.node_analysis", "Analysis"),
        harw_plan::PlanNodeKind::Synthesis => tr("activity_chrome.node_synthesis", "Synthesis"),
        harw_plan::PlanNodeKind::Contract => tr("activity_chrome.node_contract", "Contract"),
        harw_plan::PlanNodeKind::Coding => tr("activity_chrome.node_coding", "Coding"),
        harw_plan::PlanNodeKind::Integration => {
            tr("activity_chrome.node_integration", "Integration")
        }
        harw_plan::PlanNodeKind::Verification => {
            tr("activity_chrome.node_verification", "Verification")
        }
        harw_plan::PlanNodeKind::Docs => tr("activity_chrome.node_docs", "Documentation"),
        harw_plan::PlanNodeKind::Composite => tr("activity_chrome.node_composite", "Composite"),
    }
}

/// Local wrapper for typed child-end metadata; the report body and reason remain payload.
fn child_end_summary(header: &harw_core::ChildEndHeader) -> String {
    use harw_core::ChildEndStatus;
    match (header.status, header.handoff) {
        (ChildEndStatus::Failed, true) => message!(
            "tool_chrome.child_failed_handoff",
            "failed: {reason} · handoff available",
            reason = header.reason
        ),
        (ChildEndStatus::Failed, false) => message!(
            "tool_chrome.child_failed_journal",
            "failed: {reason} · journal available",
            reason = header.reason
        ),
        (_, true) => message!(
            "tool_chrome.child_cancelled_handoff",
            "cancelled: {reason} · handoff available",
            reason = header.reason
        ),
        (_, false) => message!(
            "tool_chrome.child_cancelled_journal",
            "cancelled: {reason} · journal available",
            reason = header.reason
        ),
    }
}

/// Localized presentation of known activity verbs; unknown extension verbs remain payload.
pub(crate) fn activity_verb_text(verb: &str) -> String {
    match verb {
        "read" => tr("activity_chrome.verb_read", "Read").to_owned(),
        "edit" => tr("activity_chrome.verb_edit", "Edit").to_owned(),
        "write" => tr("activity_chrome.verb_write", "Write").to_owned(),
        "search" | "grep" => tr("activity_chrome.verb_search", "Search").to_owned(),
        "list" | "glob" => tr("activity_chrome.verb_list", "List").to_owned(),
        "status" => tr("activity_chrome.verb_status", "status").to_owned(),
        "logs" => tr("activity_chrome.verb_logs", "logs").to_owned(),
        "stop" => tr("activity_chrome.verb_stop", "stop").to_owned(),
        other => other.to_owned(),
    }
}

/// `edit` → `Edit` (erstes Zeichen groß, der Rest unverändert).
fn capitalize(verb: &str) -> String {
    let mut chars = verb.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Ergebnis von [`ToolGroupCell::tally`]: Zählung je Kategorie und Status.
#[derive(Debug, Default, Clone, Copy)]
struct ToolGroupTally {
    /// Zahl der lesenden Zellen (Verb `read`: `fs.read`, `doc.read_pdf`).
    read: usize,
    /// Zahl der suchenden Zellen (Verb `search`/`grep`).
    search: usize,
    /// Zahl der listenden Zellen (Verb `list`/`glob`).
    list: usize,
    /// Zahl der übrigen beobachtenden Zellen (anderes Verb).
    other: usize,
    /// Zahl der Zellen mit `state == Failed`.
    failed: usize,
    /// Zahl der Zellen mit `state == Running` (plus vergiftete Locks).
    running: usize,
}

impl HistoryCell for ToolGroupCell {
    /// Rendert mit `verbosity = Compact`, d. h. gesteuert allein über
    /// `self.expanded`. Siehe [`ToolGroupCell::display_lines_with`].
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        self.display_lines_with(width, theme, ToolVerbosity::Compact)
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_plan::ids::{PathOrSymbol, PlanId, RevisionId, TaskId};
    use harw_plan::{PlanNode, PlanNodeKind};
    use time::OffsetDateTime;

    /// Testhilfe: konkateniert die Spans jeder Zeile zu je einem String (ein
    /// Eintrag pro Zeile), ohne die Zeilen selbst zu verbinden.
    fn lines_to_strings(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// Baut einen minimalen `PlanNode` mit den für `PlanGraphCell`-Tests
    /// relevanten Kernfeldern; `kind` ist immer `PlanNodeKind::Coding`.
    fn make_plan_node(
        id: &str,
        status: PlanNodeStatus,
        wave: Option<u32>,
        objective: &str,
    ) -> PlanNode {
        PlanNode {
            id: TaskId::new(id),
            objective: objective.to_owned(),
            dependencies: vec![],
            input_contracts: vec![],
            output_contracts: vec![],
            read_scope: vec![],
            write_scope: vec![PathOrSymbol::new(format!("src/{id}.rs"))],
            forbidden_scope: vec![],
            acceptance_criteria: vec![],
            invalidation_conditions: vec![],
            status,
            evidence: vec![],
            kind: PlanNodeKind::Coding,
            wave,
            assignment: None,
            parent: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    /// Baut einen minimalen `Plan` mit den übergebenen Knoten für
    /// `PlanGraphCell`-Tests.
    fn make_plan(nodes: Vec<PlanNode>) -> Plan {
        Plan {
            id: PlanId::new("p-test"),
            revision: RevisionId::new(1),
            parent_revision: None,
            goal_statement: "Testplan".to_owned(),
            goal_id: None,
            nodes,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            tenant: None,
        }
    }

    /// Prüft, dass `wrap_plain` einen langen Text bei kleinem `width` in mehrere Zeilen bricht.
    #[test]
    fn test_wrap_plain_breaks_long_line_at_small_width() {
        let text = "Dies ist ein langer Satz der definitiv umgebrochen werden muss";
        let lines = wrap_plain(text, 10);
        assert!(
            lines.len() >= 2,
            "Erwarte mindestens 2 Zeilen bei width=10, erhielt: {}",
            lines.len()
        );
    }

    /// Prüft, dass `AssistantHistoryCell` bei `width=10` mehr Zeilen liefert als bei `width=100`.
    #[test]
    fn test_assistant_cell_more_lines_at_narrow_width() {
        let long_text = "Ein sehr langer Assistenten-Text der bei schmaler Breite \
                         auf viele Zeilen verteilt wird aber bei breiten Terminals \
                         weniger Zeilen benötigt weil mehr Text pro Zeile passt.";
        let cell = AssistantHistoryCell {
            source: long_text.to_owned(),
        };
        let narrow = cell.display_lines(10, style::Theme::Dark);
        let wide = cell.display_lines(100, style::Theme::Dark);
        assert!(
            narrow.len() > wide.len(),
            "Schmal ({}) sollte mehr Zeilen haben als breit ({})",
            narrow.len(),
            wide.len()
        );
    }

    /// Prüft, dass `PlainHistoryCell::desired_height` exakt der Anzahl der gespeicherten Zeilen entspricht.
    #[test]
    fn test_plain_cell_desired_height_equals_line_count() {
        use ratatui::text::Line;
        let lines = vec![
            Line::from("Zeile 1"),
            Line::from("Zeile 2"),
            Line::from("Zeile 3"),
        ];
        let count = lines.len() as u16;
        let cell = PlainHistoryCell { lines };
        assert_eq!(
            cell.desired_height(80, style::Theme::Dark),
            count,
            "desired_height muss der Zeilenanzahl entsprechen"
        );
    }

    /// Prüft, dass `UserHistoryCell::display_lines` den `"> "`-Präfix auf der ersten Zeile enthält.
    #[test]
    fn test_user_cell_has_gt_prefix() {
        let cell = UserHistoryCell {
            text: "Hallo Welt".to_owned(),
        };
        let lines = cell.display_lines(80, style::Theme::Dark);
        assert!(!lines.is_empty(), "Mindestens eine Zeile erwartet");
        let first_content: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            first_content.starts_with("> "),
            "Erste Zeile muss mit '> ' beginnen, war: {:?}",
            first_content
        );
    }

    /// Prüft, dass `ReasoningHistoryCell::display_lines` mit der Kopfzeile
    /// `∴ Reasoning` beginnt, den Text mit Randspalte `│ ` darunter zeigt und
    /// ein einzeiliger Körper keinen Ausklapp-Hinweis bekommt (PL-97 R1).
    #[test]
    fn test_reasoning_cell_has_header_and_gutter() -> TestResult {
        let cell = ReasoningHistoryCell::new("Denke über die Lösung nach");
        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        let expected = vec![
            "∴ Reasoning".to_owned(),
            "│ Denke über die Lösung nach".to_owned(),
        ];
        if lines != expected {
            return Err(TestError::Unexpected(format!("war: {lines:?}")));
        }
        Ok(())
    }

    /// `new` startet eingeklappt: Kopfzeile, erste Körperzeile plus Hinweis
    /// mit der Zahl der Körperzeilen der ausgeklappten Darstellung.
    #[test]
    fn test_reasoning_cell_new_is_collapsed_and_shows_first_line_and_hint() -> TestResult {
        let cell = ReasoningHistoryCell::new("Erste Zeile\nZweite Zeile\nDritte Zeile");
        if cell.is_expanded() {
            return Err(TestError::Unexpected(
                "`new` muss eingeklappt sein".to_owned(),
            ));
        }
        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        let expected = vec![
            "∴ Reasoning".to_owned(),
            "│ Erste Zeile".to_owned(),
            "│ … (3 lines · Ctrl+O)".to_owned(),
        ];
        if lines != expected {
            return Err(TestError::Unexpected(format!("war: {lines:?}")));
        }
        Ok(())
    }

    /// Ausgeklappt (`with_expanded(true)`): vollständiger Körper mit
    /// Randspalte, ohne Hinweis.
    #[test]
    fn test_reasoning_cell_expanded_shows_full_text() -> TestResult {
        let cell = ReasoningHistoryCell::new("Erste Zeile\nZweite Zeile\nDritte Zeile")
            .with_expanded(true);
        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        let expected = vec![
            "∴ Reasoning".to_owned(),
            "│ Erste Zeile".to_owned(),
            "│ Zweite Zeile".to_owned(),
            "│ Dritte Zeile".to_owned(),
        ];
        if lines != expected {
            return Err(TestError::Unexpected(format!("war: {lines:?}")));
        }
        Ok(())
    }

    /// Zwei `summary_text`-Einträge (mit Leerzeile verbunden) bleiben zwei
    /// Absätze: dazwischen steht eine leere Randspalten-Zeile.
    #[test]
    fn test_reasoning_cell_keeps_paragraphs() -> TestResult {
        let summary = ["Erster Absatz.", "Zweiter Absatz."].join("\n\n");
        let cell = ReasoningHistoryCell::new(summary).with_expanded(true);
        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        let expected = vec![
            "∴ Reasoning".to_owned(),
            "│ Erster Absatz.".to_owned(),
            "│ ".to_owned(),
            "│ Zweiter Absatz.".to_owned(),
        ];
        if lines != expected {
            return Err(TestError::Unexpected(format!("war: {lines:?}")));
        }
        Ok(())
    }

    /// Der Körper läuft durch den Markdown-Renderer: Aufzählungspunkt und
    /// Code-Randspalte sind hinter der Reasoning-Randspalte sichtbar.
    #[test]
    fn test_reasoning_cell_renders_markdown_list_and_code_fence() -> TestResult {
        let cell = ReasoningHistoryCell::new("- Punkt\n\n```\nlet x = 1;\n```").with_expanded(true);
        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        if !lines.contains(&"│ • Punkt".to_owned()) || !lines.contains(&"│ ▏ let x = 1;".to_owned())
        {
            return Err(TestError::Unexpected(format!("war: {lines:?}")));
        }
        Ok(())
    }

    /// Ein langer Absatz ohne Zeilenumbruch wird eingeklappt ebenfalls auf
    /// Kopfzeile + eine Körperzeile + Hinweis reduziert; `N` entspricht der
    /// ausgeklappten Körperzeilenzahl.
    #[test]
    fn test_reasoning_cell_long_paragraph_collapses_to_one_row() -> TestResult {
        let text = "wort ".repeat(40);
        let collapsed = ReasoningHistoryCell::new(text.clone());
        let expanded = ReasoningHistoryCell::new(text).with_expanded(true);
        let full = expanded.display_lines(30, style::Theme::Dark);
        let short = lines_to_strings(&collapsed.display_lines(30, style::Theme::Dark));
        let hint = format!("… ({} lines · Ctrl+O)", full.len() - 1);
        if full.len() < 3 || short.len() != 3 || !short[2].contains(&hint) {
            return Err(TestError::Unexpected(format!(
                "voll: {} Zeilen, kurz: {short:?}",
                full.len()
            )));
        }
        Ok(())
    }

    /// Der Körper ist weder gedimmt noch kursiv (normale Textfarbe); nur
    /// die Randspalte ist gedimmt.
    #[test]
    fn test_reasoning_cell_body_is_readable_not_italic() -> TestResult {
        let cell = ReasoningHistoryCell::new("Lesbar");
        let lines = cell.display_lines(80, style::Theme::Dark);
        let body = lines.get(1).ok_or(TestError::Missing("Körperzeile"))?;
        let gutter = body.spans.first().ok_or(TestError::Missing("Randspalte"))?;
        let text_span = body.spans.last().ok_or(TestError::Missing("Text-Span"))?;
        if gutter.style.fg != Some(style::dim_color(style::Theme::Dark)) {
            return Err(TestError::Unexpected(format!(
                "Randspalte: {:?}",
                gutter.style
            )));
        }
        if text_span.style.add_modifier.contains(Modifier::ITALIC) || text_span.style.fg.is_some() {
            return Err(TestError::Unexpected(format!(
                "Stil: {:?}",
                text_span.style
            )));
        }
        Ok(())
    }

    /// `with_origin` rendert `" [rolle]"` hinter der Kopfzeile; der Körper
    /// bleibt davon unberührt; leere Rolle entfernt die Herkunft.
    #[test]
    fn test_reasoning_cell_with_origin_renders_role_in_header() -> TestResult {
        let cell = ReasoningHistoryCell::new("Plan prüfen\nDann lesen")
            .with_origin(" explorer ")
            .with_expanded(true);
        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        let expected = vec![
            "∴ Reasoning [explorer]".to_owned(),
            "│ Plan prüfen".to_owned(),
            "│ Dann lesen".to_owned(),
        ];
        if lines != expected {
            return Err(TestError::Unexpected(format!("war: {lines:?}")));
        }
        let cleared = ReasoningHistoryCell::new("x").with_origin("   ");
        if cleared.origin.is_some() {
            return Err(TestError::Unexpected(
                "leere Rolle muss None ergeben".to_owned(),
            ));
        }
        Ok(())
    }

    /// Schmale Breiten (auch 0) rendern ohne Panik, mit und ohne Herkunft.
    #[test]
    fn test_reasoning_cell_narrow_width_does_not_panic() {
        let text =
            "# Titel\n\n- ein sehr langer Aufzählungspunkt ohne jedes Ende\n\n```\ncode\n```";
        for width in [0u16, 1, 2, 24] {
            let _ = ReasoningHistoryCell::new(text).display_lines(width, style::Theme::Dark);
            let _ = ReasoningHistoryCell::new(text)
                .with_origin("explorer")
                .with_expanded(true)
                .display_lines(width, style::Theme::Light);
        }
    }

    /// Die geteilte Variante rendert wie die Zelle selbst und folgt dem über
    /// eine zweite Referenz gesetzten Ausklapp-Zustand (Ctrl+O-Pfad in `app.rs`).
    #[test]
    fn test_shared_reasoning_cell_follows_expansion_toggle() -> TestResult {
        let shared = ReasoningHistoryCell::new("a\nb").into_shared();
        let boxed: Box<dyn HistoryCell> = Box::new(Arc::clone(&shared));
        if boxed.display_lines(80, style::Theme::Dark).len() != 3 {
            return Err(TestError::Unexpected(
                "eingeklappt: 3 Zeilen erwartet".to_owned(),
            ));
        }
        {
            let mut guard = shared.lock().map_err(ctx("Mutex vergiftet"))?;
            let next = !guard.is_expanded();
            guard.set_expanded(next);
        }
        let lines = lines_to_strings(&boxed.display_lines(80, style::Theme::Dark));
        if lines != vec!["∴ Reasoning".to_owned(), "│ a".to_owned(), "│ b".to_owned()] {
            return Err(TestError::Unexpected(format!("war: {lines:?}")));
        }
        Ok(())
    }

    // ── SubAgentCell ────────────────────────────────────────────────────

    /// Prüft, dass `SubAgentCell::display_lines` Rolle, gekürzte Frage,
    /// Laufzeit-Status und Zähler in der ersten Zeile enthält.
    #[test]
    fn test_subagent_cell_renders_running_state_with_role_question_and_counts() {
        let cell = SubAgentCell {
            language: crate::i18n::current_language(),
            child_id: "child-1".to_owned(),
            role: "explorer".to_owned(),
            question: Some("Wie sieht X aus?".to_owned()),
            tool_calls: 3,
            tokens: 128,
            status: SubAgentStatus::Running,
        };
        let lines = cell.display_lines(120, style::Theme::Dark);
        let rendered = lines_to_strings(&lines);
        // Die Kind-Kennung steht in der Zeile, weil bei einem Fan-out mehrere
        // Kinder derselben Rolle laufen und sonst nicht unterscheidbar wären.
        assert_eq!(
            rendered[0], "▶ explorer [child-1]: Wie sieht X aus? — running · 3 tools · 128 tokens",
            "war: {:?}",
            rendered[0]
        );
    }

    /// Zwei gleichzeitig laufende Kinder derselben Rolle bleiben in der
    /// Darstellung unterscheidbar — der eigentliche Zweck der Kind-Kennung.
    #[test]
    fn test_subagent_cells_of_the_same_role_stay_distinguishable() {
        let render = |child: &str| {
            let cell = SubAgentCell {
                language: crate::i18n::current_language(),
                child_id: child.to_owned(),
                role: "explorer".to_owned(),
                question: Some("Wie sieht X aus?".to_owned()),
                tool_calls: 0,
                tokens: 0,
                status: SubAgentStatus::Running,
            };
            lines_to_strings(&cell.display_lines(120, style::Theme::Dark))[0].clone()
        };

        // Gemeinsamer Präfix, Unterschied am Ende — der realistische Fall bei
        // Session-Kennungen und genau der, an dem eine Kürzung von hinten
        // scheitern würde.
        let first = render("child-explorer-1");
        let second = render("child-explorer-2");
        assert_ne!(
            first, second,
            "zwei Kinder derselben Rolle dürfen nicht identisch gerendert werden"
        );
        assert!(first.ends_with("· 0 tokens"), "war: {first:?}");
        assert!(
            first.contains("orer-1]"),
            "das unterscheidende Ende muss sichtbar bleiben, war: {first:?}"
        );
    }

    /// `truncate_id_tail` behält das Ende und schneidet nie in ein Zeichen.
    #[test]
    fn test_truncate_id_tail_keeps_the_distinguishing_end() {
        assert_eq!(truncate_id_tail("kurz", 12), "kurz");
        assert_eq!(truncate_id_tail("child-explorer-1", 12), "…-explorer-1");
        assert_eq!(truncate_id_tail("child-explorer-2", 12), "…-explorer-2");
        // Mehrbyte-Zeichen an der Schnittstelle: die Zählung läuft über `char`,
        // nicht über Bytes — sonst entstünde ungültiges UTF-8. "aaaaaaaaaaüber"
        // sind 14 Zeichen (aber 15 Bytes); bei `max = 6` bleiben die letzten 5.
        assert_eq!(truncate_id_tail("aaaaaaaaaaüber", 6), "…aüber");
        assert_eq!(truncate_id_tail("egal", 0), "");
    }

    /// Prüft, dass ein fehlender Auftrag als Platzhaltertext gerendert wird.
    #[test]
    fn test_subagent_cell_no_question_shows_placeholder() {
        let cell = SubAgentCell {
            language: crate::i18n::current_language(),
            child_id: "child-2".to_owned(),
            role: "worker".to_owned(),
            question: None,
            tool_calls: 0,
            tokens: 0,
            status: SubAgentStatus::Running,
        };
        let lines = cell.display_lines(120, style::Theme::Dark);
        let rendered = lines_to_strings(&lines);
        assert!(
            rendered[0].contains("(no task supplied)"),
            "war: {:?}",
            rendered[0]
        );
    }

    /// Prüft, dass `apply_progress` Tool-Aufruf-Zahl und Token aktualisiert
    /// und die Änderung im Render sichtbar wird.
    #[test]
    fn test_subagent_cell_apply_progress_updates_counts() {
        let mut cell = SubAgentCell {
            language: crate::i18n::current_language(),
            child_id: "child-3".to_owned(),
            role: "explorer".to_owned(),
            question: None,
            tool_calls: 0,
            tokens: 0,
            status: SubAgentStatus::Running,
        };
        cell.apply_progress(5, 999);
        assert_eq!(cell.tool_calls, 5);
        assert_eq!(cell.tokens, 999);
        let lines = cell.display_lines(120, style::Theme::Dark);
        let rendered = lines_to_strings(&lines);
        assert!(
            rendered[0].contains("5 tools · 999 tokens"),
            "war: {:?}",
            rendered[0]
        );
    }

    /// Prüft, dass `apply_completion` bei Erfolg (`outcome == "completed"`)
    /// den Erfolgstext `"fertig"` mit grünem Präfix rendert.
    #[test]
    fn test_subagent_cell_apply_completion_success_shows_fertig() {
        let mut cell = SubAgentCell {
            language: crate::i18n::current_language(),
            child_id: "child-4".to_owned(),
            role: "explorer".to_owned(),
            question: None,
            tool_calls: 2,
            tokens: 64,
            status: SubAgentStatus::Running,
        };
        cell.apply_completion("completed", 512);
        assert_eq!(
            cell.status,
            SubAgentStatus::Done {
                outcome: "completed".to_owned(),
                duration_ms: 512
            }
        );
        let lines = cell.display_lines(120, style::Theme::Dark);
        let rendered = lines_to_strings(&lines);
        assert!(
            rendered[0].starts_with("✓ ") && rendered[0].contains("done (512ms)"),
            "war: {:?}",
            rendered[0]
        );
    }

    /// Prüft, dass `apply_completion` bei Fehlschlag (`outcome != "completed"`)
    /// den Fehlschlagstext `"gescheitert"` inklusive Outcome rendert.
    #[test]
    fn test_subagent_cell_apply_completion_failure_shows_gescheitert() {
        let mut cell = SubAgentCell {
            language: crate::i18n::current_language(),
            child_id: "child-5".to_owned(),
            role: "explorer".to_owned(),
            question: None,
            tool_calls: 1,
            tokens: 10,
            status: SubAgentStatus::Running,
        };
        cell.apply_completion("budget_exceeded", 900);
        let lines = cell.display_lines(120, style::Theme::Dark);
        let rendered = lines_to_strings(&lines);
        assert!(
            rendered[0].starts_with("✗ ")
                && rendered[0].contains("failed: budget_exceeded (900ms)"),
            "war: {:?}",
            rendered[0]
        );
    }

    // ── PlanGraphCell ───────────────────────────────────────────────────

    /// Prüft, dass `PlanGraphCell::display_lines` ID, Art, Status, Welle und
    /// gekürztes Ziel je Knoten enthält.
    #[test]
    fn test_plan_graph_cell_renders_node_fields() {
        let node = make_plan_node(
            "t-1",
            PlanNodeStatus::Ready,
            Some(2),
            "Auth-Modul refactorn",
        );
        let plan = make_plan(vec![node]);
        let cell = PlanGraphCell::full(plan);
        let lines = cell.display_lines(120, style::Theme::Dark);
        let rendered = lines_to_strings(&lines);
        let joined = rendered.join("\n");
        assert!(joined.contains("t-1"), "war: {joined:?}");
        assert!(joined.contains("Coding"), "war: {joined:?}");
        assert!(joined.contains("Ready"), "war: {joined:?}");
        assert!(joined.contains("Wave 2"), "war: {joined:?}");
        assert!(joined.contains("Auth-Modul refactorn"), "war: {joined:?}");
    }

    /// Prüft, dass `PlanGraphCell` bei mehr als `PLAN_GRAPH_MAX_NODES`
    /// Knoten kürzt und die Zahl der ausgelassenen Knoten in einer eigenen
    /// Sammelzeile nennt.
    #[test]
    fn test_plan_graph_cell_truncates_and_reports_elided_count() {
        let total_nodes = PLAN_GRAPH_MAX_NODES + 5;
        let nodes: Vec<PlanNode> = (0..total_nodes)
            .map(|i| make_plan_node(&format!("t-{i}"), PlanNodeStatus::Draft, None, "Ziel"))
            .collect();
        let plan = make_plan(nodes);
        let cell = PlanGraphCell::full(plan);
        let lines = cell.display_lines(120, style::Theme::Dark);

        assert_eq!(
            lines.len(),
            PLAN_GRAPH_MAX_NODES + 1,
            "erwartet {} Knotenzeilen + 1 Sammelzeile, erhalten {}",
            PLAN_GRAPH_MAX_NODES,
            lines.len()
        );

        let rendered = lines_to_strings(&lines);
        let last_content = &rendered[rendered.len() - 1];
        assert_eq!(
            last_content,
            &format!("… 5 more nodes hidden ({total_nodes} total)"),
            "war: {last_content:?}"
        );
    }

    /// Prüft, dass ein Plan ohne Knoten eine einzelne Platzhalterzeile
    /// rendert statt einer leeren Zeilenliste.
    #[test]
    fn test_plan_graph_cell_empty_plan_shows_placeholder() {
        let plan = make_plan(vec![]);
        let cell = PlanGraphCell::full(plan);
        let lines = cell.display_lines(80, style::Theme::Dark);
        let rendered = lines_to_strings(&lines);
        assert_eq!(rendered, vec!["(no nodes in plan)".to_owned()]);
    }

    /// TUI-03: ein weiterer Stand desselben Plans zeigt eingeklappt nur
    /// Fortschritt und den geänderten Knoten; ausgeklappt alle Knoten.
    #[test]
    fn test_plan_graph_cell_delta_shows_only_changed_node() {
        let total_nodes = 95;
        let before: Vec<PlanNode> = (0..total_nodes)
            .map(|i| make_plan_node(&format!("t-{i}"), PlanNodeStatus::Ready, None, "Ziel"))
            .collect();
        let mut after = before.clone();
        after[3].status = PlanNodeStatus::Completed;
        after[3].objective = "Schritt drei erledigt".to_owned();
        let previous = make_plan(before);
        let mut cell = PlanGraphCell::delta(&previous, make_plan(after));
        assert_eq!(
            cell.changed.as_ref().map(Vec::len),
            Some(1),
            "genau ein Knoten geändert"
        );

        let collapsed = lines_to_strings(&cell.display_lines(120, style::Theme::Dark));
        assert_eq!(
            collapsed.len(),
            3,
            "Fortschritt + Knoten + Hinweis: {collapsed:?}"
        );
        assert!(
            collapsed[0].contains("1/95 done (1 %)"),
            "war: {collapsed:?}"
        );
        assert!(
            collapsed[1].starts_with("● t-3 ·") && collapsed[1].contains("Schritt drei erledigt"),
            "war: {collapsed:?}"
        );
        assert_eq!(
            collapsed[2], "… 95 nodes · ctrl+o to expand",
            "war: {collapsed:?}"
        );
        assert!(
            !collapsed.iter().any(|l| l.contains("more nodes hidden")),
            "war: {collapsed:?}"
        );

        cell.set_expanded(true);
        let expanded = lines_to_strings(&cell.display_lines(120, style::Theme::Dark));
        assert_eq!(expanded.len(), total_nodes + 1, "Fortschritt + alle Knoten");
        assert!(expanded[0].contains("1/95 done"), "war: {expanded:?}");
    }

    /// Delta ohne Knotenänderung und mit entfernten Knoten nennt beides; ein
    /// anderer Plan ergibt ein Vollbild.
    #[test]
    fn test_plan_graph_cell_delta_notes_and_plan_switch() {
        let previous = make_plan(vec![
            make_plan_node("t-1", PlanNodeStatus::Ready, None, "a"),
            make_plan_node("t-2", PlanNodeStatus::Ready, None, "b"),
        ]);
        let same = make_plan(vec![make_plan_node(
            "t-1",
            PlanNodeStatus::Ready,
            None,
            "a",
        )]);
        let cell = PlanGraphCell::delta(&previous, same);
        let rendered = lines_to_strings(&cell.display_lines(120, style::Theme::Dark));
        assert_eq!(
            rendered.last().map(String::as_str),
            Some("… no node changes · 1 nodes removed · 1 nodes · ctrl+o to expand"),
            "war: {rendered:?}"
        );

        let mut other = make_plan(vec![make_plan_node(
            "x-1",
            PlanNodeStatus::Ready,
            None,
            "c",
        )]);
        other.id = PlanId::new("p-anders");
        let switched = PlanGraphCell::delta(&previous, other);
        assert!(switched.changed.is_none(), "anderer Plan → Vollbild");
    }

    // ── Sanitisierung aller Zelltypen (W1-08) ───────────────────────────

    /// Nutzlast mit ESC-Sequenz, OSC 52, C1, Bidi und Zero-Width.
    const HOSTILE: &str = "a\u{1b}[2J\u{1b}]52;c;ZXZpbA==\u{07}\u{9b}\u{202e}\u{200b}z";

    /// Prüft, dass keine Zeile ein Steuer- oder unsichtbares Formatzeichen trägt.
    fn assert_lines_terminal_safe(lines: &[Line<'static>]) {
        for row in lines_to_strings(lines) {
            for c in row.chars() {
                assert!(
                    !c.is_control() && !crate::sanitize::is_invisible_format_char(c),
                    "unsicheres Zeichen U+{:04X} in {row:?}",
                    u32::from(c)
                );
            }
        }
    }

    #[test]
    fn test_all_cell_types_render_hostile_text_safely() {
        let theme = style::Theme::Dark;
        let plan_node = make_plan_node(HOSTILE, PlanNodeStatus::Ready, Some(1), HOSTILE);
        let cells: Vec<Box<dyn HistoryCell>> = vec![
            Box::new(PlainHistoryCell {
                lines: vec![Line::from(HOSTILE)],
            }),
            Box::new(UserHistoryCell {
                text: HOSTILE.to_owned(),
            }),
            Box::new(AssistantHistoryCell {
                source: format!("{HOSTILE}\n{HOSTILE}"),
            }),
            Box::new(ReasoningHistoryCell::new(HOSTILE)),
            Box::new(ReasoningHistoryCell {
                language: crate::i18n::current_language(),
                expanded: true,
                ..ReasoningHistoryCell::new(format!("{HOSTILE}\n{HOSTILE}")).with_origin(HOSTILE)
            }),
            Box::new(SubAgentCell {
                language: crate::i18n::current_language(),
                child_id: HOSTILE.to_owned(),
                role: HOSTILE.to_owned(),
                question: Some(HOSTILE.to_owned()),
                tool_calls: 0,
                tokens: 0,
                status: SubAgentStatus::Done {
                    outcome: HOSTILE.to_owned(),
                    duration_ms: 1,
                },
            }),
            Box::new(PlanGraphCell::full(make_plan(vec![plan_node]))),
            Box::new(GoalCell {
                language: crate::i18n::current_language(),
                statement: HOSTILE.to_owned(),
                report: GoalReport {
                    criteria_met: vec![],
                    criteria_open: vec![],
                    invariants_violated: vec![HOSTILE.to_owned()],
                    coverage: 1.0,
                    blocking_nodes: vec![],
                    next_actions: vec![],
                },
            }),
        ];
        for cell in &cells {
            for width in [8_u16, 40, 120] {
                let lines = cell.display_lines(width, theme);
                assert!(!lines.is_empty(), "{cell:?}");
                assert_lines_terminal_safe(&lines);
            }
        }
        // `ToolCell`/`ToolGroupCell` (Werkzeugaufruf-Lebenszyklus) und die
        // Freigabefrage (`approval_dialog::ApprovalDialog`) haben eigene
        // Sanitisierungs-Tests (siehe `test_tool_cell_sanitizes_hostile_stdout`
        // unten bzw. `approval_dialog::tests::test_hostile_argument_text_is_sanitized`).
    }

    /// Plain-Zellen behalten Stil, verlieren aber die ESC-Sequenz.
    #[test]
    fn test_plain_cell_keeps_style_and_strips_escape() {
        let styled = style::warning_style(style::Theme::Dark);
        let cell = PlainHistoryCell {
            lines: vec![Line::from(Span::styled("\u{1b}[31mdiff\tzeile", styled))],
        };
        let lines = cell.display_lines(80, style::Theme::Dark);
        assert_eq!(lines[0].spans[0].style, styled);
        assert_eq!(
            lines_to_strings(&lines),
            vec!["⟨ESC⟩diff    zeile".to_owned()]
        );
    }

    /// Assistenten-Text: sichtbarer Text bleibt, OSC-52-Nutzlast verschwindet.
    #[test]
    fn test_assistant_cell_strips_osc52_payload() {
        let cell = AssistantHistoryCell {
            source: "Hallo \u{1b}]52;c;ZXZpbA==\u{07}Welt".to_owned(),
        };
        let rendered = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert_eq!(rendered, vec!["» Hallo ⟨ESC⟩Welt".to_owned()]);
    }

    // ── GoalCell ────────────────────────────────────────────────────────

    /// Prüft, dass `GoalCell` Ziel-Statement, Coverage, Einzelkriterien
    /// (1-basiert) und verletzte Invarianten rendert.
    #[test]
    fn test_goal_cell_renders_statement_and_criteria() {
        let report = GoalReport {
            criteria_met: vec![0],
            criteria_open: vec![1],
            invariants_violated: vec!["inv-1".to_owned()],
            coverage: 0.5,
            blocking_nodes: vec![],
            next_actions: vec![],
        };
        let cell = GoalCell {
            language: crate::i18n::current_language(),
            statement: "Testziel".to_owned(),
            report,
        };
        let lines = cell.display_lines(120, style::Theme::Dark);
        let joined = lines_to_strings(&lines).join("\n");

        assert!(joined.contains("◎ Goal: Testziel"), "war: {joined:?}");
        assert!(
            joined.contains("Criteria: 1 of 2 met (50 %)"),
            "war: {joined:?}"
        );
        assert!(joined.contains("Criterion 1: met"), "war: {joined:?}");
        assert!(joined.contains("Criterion 2: open"), "war: {joined:?}");
        assert!(
            joined.contains("Invariant 'inv-1' not evidenced"),
            "war: {joined:?}"
        );
    }

    /// Pflichtfall: 0 von 3 erfüllten Kriterien zeigt `0 %`, niemals `NaN`.
    #[test]
    fn test_goal_cell_zero_of_three_shows_zero_percent_not_nan() {
        let report = GoalReport {
            criteria_met: vec![],
            criteria_open: vec![0, 1, 2],
            invariants_violated: vec![],
            coverage: 0.0,
            blocking_nodes: vec![],
            next_actions: vec![],
        };
        let cell = GoalCell {
            language: crate::i18n::current_language(),
            statement: "Ziel".to_owned(),
            report,
        };
        let lines = cell.display_lines(120, style::Theme::Dark);
        let joined = lines_to_strings(&lines).join("\n");
        assert!(
            joined.contains("Criteria: 0 of 3 met (0 %)"),
            "war: {joined:?}"
        );
        assert!(
            !joined.contains("NaN"),
            "darf niemals NaN anzeigen: {joined:?}"
        );
    }

    /// Pflichtfall: eine leere Kriterienliste (Division durch null bei
    /// `criteria_met.len() / acceptance_criteria.len()` in `evaluate_goal`)
    /// zeigt `100 %` (per `evaluate_goal`-Konvention), niemals `NaN`.
    #[test]
    fn test_goal_cell_empty_criteria_list_shows_hundred_percent_not_nan() {
        let report = GoalReport {
            criteria_met: vec![],
            criteria_open: vec![],
            invariants_violated: vec![],
            coverage: 1.0,
            blocking_nodes: vec![],
            next_actions: vec![],
        };
        let cell = GoalCell {
            language: crate::i18n::current_language(),
            statement: "Ziel".to_owned(),
            report,
        };
        let lines = cell.display_lines(120, style::Theme::Dark);
        let joined = lines_to_strings(&lines).join("\n");
        assert!(
            joined.contains("Criteria: 0 of 0 met (100 %)"),
            "war: {joined:?}"
        );
        assert!(
            !joined.contains("NaN"),
            "darf niemals NaN anzeigen: {joined:?}"
        );
    }

    /// Verteidigungstest unabhängig von `evaluate_goal`: selbst eine
    /// pathologische `NaN`-Coverage darf `GoalCell` nie als `"NaN"`
    /// rendern — der sättigende `as u32`-Cast (seit Rust 1.45) muss auf
    /// `0 %` abbilden.
    #[test]
    fn test_goal_cell_nan_coverage_saturates_to_zero_percent() {
        let report = GoalReport {
            criteria_met: vec![],
            criteria_open: vec![],
            invariants_violated: vec![],
            coverage: f32::NAN,
            blocking_nodes: vec![],
            next_actions: vec![],
        };
        let cell = GoalCell {
            language: crate::i18n::current_language(),
            statement: "Ziel".to_owned(),
            report,
        };
        let lines = cell.display_lines(120, style::Theme::Dark);
        let joined = lines_to_strings(&lines).join("\n");
        assert!(
            joined.contains("(0 %)"),
            "NaN-Coverage muss auf 0 % sättigen: {joined:?}"
        );
        assert!(
            !joined.contains("NaN"),
            "darf niemals NaN anzeigen: {joined:?}"
        );
    }

    // ── truncate_chars ─────────────────────────────────────────────────

    /// Prüft, dass `truncate_chars` einen Text innerhalb des Limits
    /// unverändert zurückgibt.
    #[test]
    fn test_truncate_chars_returns_unchanged_when_within_limit() {
        assert_eq!(truncate_chars("Hallo", 10), "Hallo");
    }

    /// Pflichtfall: Kürzung an einem mehrbyte-Zeichen (hier: Emoji) panikt
    /// nicht und schneidet nicht mitten im Zeichen.
    #[test]
    fn test_truncate_chars_does_not_split_multibyte_emoji() {
        let text = "🎉🎉🎉🎉🎉";
        let truncated = truncate_chars(text, 3);
        assert_eq!(truncated, "🎉🎉…");
        assert_eq!(truncated.chars().count(), 3);
    }

    /// Pflichtfall: Kürzung eines Texts mit deutschen Umlauten (mehrbyte in
    /// UTF-8) panikt nicht und liefert eine gültige, exakt begrenzte Kürzung.
    #[test]
    fn test_truncate_chars_umlaut_source_text_stays_valid_utf8() {
        let text = "Ziel: Änderung prüfen und abschließen";
        let truncated = truncate_chars(text, 12);
        assert_eq!(truncated.chars().count(), 12);
        assert!(truncated.ends_with('…'), "war: {truncated:?}");
    }

    // ── ToolCell (Plan Schritt 2 / Contract A5) ──────────────────────────

    /// Baut einen `ToolCall` mit zufälliger ID für die Tests unten.
    fn make_tool_call(tool: &str, arguments: harw_tools::serde_json::Value) -> ToolCall {
        ToolCall {
            id: harw_types::ToolCallId::new(),
            name: harw_extension_api::ToolName::new(tool),
            arguments,
        }
    }

    /// TUI-02: `shell.exec` wird zu `Shell(<erste Zeile>)` (läuft unter
    /// `/bin/sh`, nicht bash), nicht zu rohem JSON.
    #[test]
    fn test_tool_label_shell_exec_is_shell_first_line() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "git status --short\necho done" }),
        );
        assert_eq!(tool_label(&call), "Shell(git status --short)");
    }

    /// `shell.exec` kürzt die erste Zeile auf 120 Zeichen.
    #[test]
    fn test_tool_label_shell_exec_truncates_long_first_line() {
        let long_command = "x".repeat(200);
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": long_command }),
        );
        let label = tool_label(&call);
        assert!(label.starts_with("Shell("), "war: {label:?}");
        // "Shell(" + 120 Zeichen (119 'x' + Ellipse) + ")".
        assert_eq!(label.chars().count(), "Shell(".len() + 120 + 1);
    }

    /// TUI-04: ein Heredoc-Rumpf wird im Label zu `… heredoc N Zeilen`
    /// eingeklappt; nur die öffnende Zeile bleibt sichtbar.
    #[test]
    fn test_tool_label_shell_exec_collapses_heredoc_body() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({
                "command": "cd crate && python3 - <<'EOF'\nimport sys\nprint(1)\nprint(2)\nEOF\necho fertig"
            }),
        );
        assert_eq!(
            tool_label(&call),
            "Shell(cd crate && python3 - <<'EOF' … heredoc 3 lines)"
        );

        // `<<-"END"` mit eingerücktem Trenner; danach ohne Trenner: alle übrigen Zeilen.
        let dashed = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "cat <<-\"END\" > f\n\ta\n\tEND" }),
        );
        assert_eq!(
            tool_label(&dashed),
            "Shell(cat <<-\"END\" > f … heredoc 1 lines)"
        );
        let unterminated = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "cat <<EOF\na\nb" }),
        );
        assert_eq!(
            tool_label(&unterminated),
            "Shell(cat <<EOF … heredoc 2 lines)"
        );

        // Ein Here-String ist kein Heredoc.
        let here_string = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "grep x <<< \"$v\"\nzwei" }),
        );
        assert_eq!(tool_label(&here_string), "Shell(grep x <<< \"$v\")");
    }

    /// TUI-04: die Werkzeugzelle zeigt den Heredoc-Rumpf nicht, auch nicht
    /// ausgeklappt in der Kopfzeile.
    #[test]
    fn test_tool_cell_shell_heredoc_body_not_rendered() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({
                "command": "python3 - <<'EOF'\ngeheimer_rumpf = 1\nEOF"
            }),
        );
        let mut cell = ToolCell::started(&call);
        cell.complete(
            &harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
                "exit_code": 0, "stdout": "ok", "stderr": ""
            })),
            7,
        );
        cell.set_expanded(true);
        let lines = lines_to_strings(&cell.display_lines(120, style::Theme::Dark));
        assert!(
            lines[0].starts_with("● Shell(python3 - <<'EOF' … heredoc 1 lines) · 7ms"),
            "war: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("geheimer_rumpf")),
            "war: {lines:?}"
        );
    }

    /// `job.*` erhalten eigene Label; der Befehl steht nicht im Label.
    #[test]
    fn test_tool_label_job_tools() {
        let start = make_tool_call(
            "job.start",
            harw_tools::serde_json::json!({ "name": "ladybird build", "command": "cmake --build out" }),
        );
        assert_eq!(tool_label(&start), "Job(ladybird build)");
        let unnamed = make_tool_call(
            "job.start",
            harw_tools::serde_json::json!({ "command": "make" }),
        );
        assert_eq!(tool_label(&unnamed), "Job(unnamed)");
        let status = make_tool_call(
            "job.status",
            harw_tools::serde_json::json!({ "job_id": "job-1" }),
        );
        assert_eq!(tool_label(&status), "job.status(job-1)");
        let logs = make_tool_call(
            "job.logs",
            harw_tools::serde_json::json!({ "job_id": "job-1", "tail": 50 }),
        );
        assert_eq!(tool_label(&logs), "job.logs(job-1)");
        let stop = make_tool_call(
            "job.stop",
            harw_tools::serde_json::json!({ "job_id": "job-1", "signal": "KILL" }),
        );
        assert_eq!(tool_label(&stop), "job.stop(job-1, KILL)");
        let list = make_tool_call(
            "job.list",
            harw_tools::serde_json::json!({ "kind": "process" }),
        );
        assert_eq!(tool_label(&list), "job.list(process)");
    }

    /// `job.start`: eingeklappt Job-ID/Zustand und Ort, der Befehl erst
    /// ausgeklappt; der Ort kommt ersatzweise aus `executed_on`.
    #[test]
    fn test_tool_cell_job_start_hides_command_until_expanded() {
        let call = make_tool_call(
            "job.start",
            harw_tools::serde_json::json!({ "name": "build", "command": "cargo build --release" }),
        );
        let mut cell = ToolCell::started(&call);
        cell.complete(
            &harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
                "job_id": "job-7",
                "state": "running",
                "command": "cargo build --release",
                "executed_on": "sandbox",
            })),
            3,
        );
        assert_eq!(cell.placement, Some(ToolPlacement::Sandbox));
        let collapsed = lines_to_strings(&cell.display_lines(120, style::Theme::Dark));
        assert!(
            collapsed[0].starts_with("● Job(build) · 3ms · sandbox"),
            "war: {collapsed:?}"
        );
        assert!(
            collapsed.iter().any(|l| l.contains("job-7 · running")),
            "war: {collapsed:?}"
        );
        assert!(
            !collapsed.iter().any(|l| l.contains("cargo build")),
            "Befehl darf eingeklappt nicht erscheinen: {collapsed:?}"
        );
        cell.set_expanded(true);
        let expanded = lines_to_strings(&cell.display_lines(120, style::Theme::Dark));
        assert!(
            expanded
                .iter()
                .any(|l| l.contains("Command: cargo build --release")),
            "war: {expanded:?}"
        );
    }

    /// TUI-01: der Ort aus dem Ereignis erscheint in der Kopfzeile und hat
    /// Vorrang vor `executed_on`; ohne beides erscheint kein Ort.
    #[test]
    fn test_tool_cell_placement_badge() {
        let call = make_tool_call(
            "fs.write",
            harw_tools::serde_json::json!({ "path": "a.txt" }),
        );
        let ok = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "executed_on": "host"
        }));

        let mut gateway = ToolCell::started(&call);
        gateway.complete_at(
            &ok,
            12,
            Some(&ToolPlacement::Gateway {
                node: Some("gw-1".to_owned()),
            }),
        );
        let lines = lines_to_strings(&gateway.display_lines(80, style::Theme::Dark));
        assert!(
            lines[0].starts_with("● Write(a.txt) · 12ms · gateway gw-1"),
            "war: {lines:?}"
        );

        let mut sandbox = ToolCell::started(&call);
        sandbox.complete_at(&ok, 12, Some(&ToolPlacement::Sandbox));
        let lines = lines_to_strings(&sandbox.display_lines(80, style::Theme::Dark));
        assert!(lines[0].contains("· sandbox"), "war: {lines:?}");
        assert!(!lines[0].contains("host"), "war: {lines:?}");

        let mut none = ToolCell::started(&call);
        none.complete_at(
            &harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
                "ok": true
            })),
            12,
            None,
        );
        assert_eq!(none.placement, None);
        let lines = lines_to_strings(&none.display_lines(80, style::Theme::Dark));
        for badge in ["host", "sandbox", "gateway", "unknown"] {
            assert!(!lines[0].contains(badge), "war: {lines:?}");
        }

        let mut unknown = ToolCell::started(&call);
        unknown.complete_at(&ok, 12, Some(&ToolPlacement::Unknown));
        let lines = lines_to_strings(&unknown.display_lines(80, style::Theme::Dark));
        assert!(lines[0].ends_with("· unknown"), "war: {lines:?}");
    }

    /// `plan {action: step}` erhält ein kompaktes Label mit Knoten und Zustand.
    #[test]
    fn test_tool_label_plan_step() {
        let call = make_tool_call(
            "plan",
            harw_tools::serde_json::json!({
                "action": "step", "id": "t-12", "state": "done", "evidence": "cargo_test:cargo test"
            }),
        );
        assert_eq!(tool_label(&call), "plan(step t-12 → done)");
        let inspect = make_tool_call(
            "plan",
            harw_tools::serde_json::json!({ "action": "inspect" }),
        );
        assert_eq!(tool_label(&inspect), "plan(inspect)");
    }

    /// `fs.read`, `fs.write`, `fs.list`/`fs.glob` und `fs.search`/`fs.grep`
    /// ergeben die vorgesehenen Klartext-Label, niemals rohes JSON.
    #[test]
    fn test_tool_label_fs_tools() {
        let read = make_tool_call(
            "fs.read",
            harw_tools::serde_json::json!({ "path": "src/app.rs" }),
        );
        assert_eq!(tool_label(&read), "Read(src/app.rs)");

        let write = make_tool_call(
            "fs.write",
            harw_tools::serde_json::json!({ "path": "src/app.rs", "content": "x" }),
        );
        assert_eq!(tool_label(&write), "Write(src/app.rs)");

        let list = make_tool_call("fs.list", harw_tools::serde_json::json!({ "path": "src" }));
        assert_eq!(tool_label(&list), "List(src)");

        let glob = make_tool_call("fs.glob", harw_tools::serde_json::json!({ "path": "." }));
        assert_eq!(tool_label(&glob), "List(.)");

        let search = make_tool_call(
            "fs.search",
            harw_tools::serde_json::json!({ "pattern": "TODO", "path": "src" }),
        );
        assert_eq!(tool_label(&search), "Search(\"TODO\" in src)");

        let grep = make_tool_call(
            "fs.grep",
            harw_tools::serde_json::json!({ "pattern": "TODO" }),
        );
        assert_eq!(tool_label(&grep), "Search(\"TODO\" in .)");
    }

    /// `doc.read_pdf` ergibt `ReadPdf(<Pfad>)` ohne `pages`-Argument bzw.
    /// `ReadPdf(<Pfad>, Seiten <Bereich>)` mit gesetztem `pages`-Argument —
    /// dieselbe Darstellungsform wie `fs.read`, ergänzt um den Seitenbereich.
    #[test]
    fn test_tool_label_doc_read_pdf() {
        let without_pages = make_tool_call(
            "doc.read_pdf",
            harw_tools::serde_json::json!({ "path": "docs/report.pdf" }),
        );
        assert_eq!(tool_label(&without_pages), "ReadPdf(docs/report.pdf)");

        let with_pages = make_tool_call(
            "doc.read_pdf",
            harw_tools::serde_json::json!({ "path": "docs/report.pdf", "pages": "2-5" }),
        );
        assert_eq!(
            tool_label(&with_pages),
            "ReadPdf(docs/report.pdf, pages 2-5)"
        );
    }

    /// Geht die Datei an einen Remote-OCR-Dienst, nennt das Label den Host.
    #[test]
    fn test_read_pdf_label_names_remote_ocr_host() {
        assert_eq!(
            read_pdf_label("a.pdf", Some("1-2"), Some("api.mistral.ai")),
            "ReadPdf(a.pdf, pages 1-2) → remote OCR (api.mistral.ai)"
        );
        assert_eq!(read_pdf_label("a.pdf", None, None), "ReadPdf(a.pdf)");
    }

    /// `transfer_to_<rolle>` ergibt `Agent(<rolle>)`.
    #[test]
    fn test_tool_label_transfer_to_role_is_agent() {
        let call = make_tool_call("transfer_to_explorer", harw_tools::serde_json::json!({}));
        assert_eq!(tool_label(&call), "Agent(explorer)");
        // Plan R9, Teil C: `agents.delegate` zeigt denselben Handoff.
        let call = make_tool_call(
            "agents.delegate",
            harw_tools::serde_json::json!({ "agent": "evidence-critic", "task": "prüfe" }),
        );
        assert_eq!(tool_label(&call), "Agent(evidence-critic)");
        // Ohne (nicht leeren) Namen wählt der Kern.
        for arguments in [
            harw_tools::serde_json::json!({ "task": "prüfe" }),
            harw_tools::serde_json::json!({ "agent": "  ", "task": "prüfe" }),
        ] {
            let call = make_tool_call("agents.delegate", arguments);
            assert_eq!(tool_label(&call), "Agent(automatic choice)");
        }
    }

    /// Ein `agents.delegate` ohne Namen zeigt nach dem Start den gewählten
    /// Agenten; Fehler und andere Ergebnisse ändern das Label nicht, und nur
    /// `agents.delegate` wird umbenannt.
    #[test]
    fn test_delegate_cell_shows_the_agent_from_the_start_result() {
        let completed = |tool: &str, result: ToolCallResult| {
            let call = make_tool_call(tool, harw_tools::serde_json::json!({ "task": "prüfe" }));
            let mut cell = ToolCell::started(&call);
            cell.complete(&result, 5);
            cell.label
        };
        let started = ToolCallResult::success(harw_tools::serde_json::json!({
            "child_id": "child-1",
            "role": "worker",
            "status": "started",
            "selection": { "agent": "explorer" },
        }));
        assert_eq!(
            completed("agents.delegate", started.clone()),
            "Agent(explorer)"
        );
        let running = ToolCallResult::success(harw_tools::serde_json::json!({
            "child_id": "child-1",
            "role": "explorer",
            "status": "running",
        }));
        assert_eq!(completed("agents.delegate", running), "Agent(explorer)");

        let without_child = ToolCallResult::success(harw_tools::serde_json::json!({
            "role": "explorer",
            "status": "started",
        }));
        for result in [ToolCallResult::error("kein Agent passt"), without_child] {
            assert_eq!(
                completed("agents.delegate", result),
                "Agent(automatic choice)"
            );
        }
        assert_eq!(completed("transfer_to_x", started), "Agent(x)");
    }

    /// Unbekannte Werkzeuge zeigen niemals eine rohe JSON-Klammer — auch
    /// nicht, wenn ein Argument selbst ein verschachteltes Objekt ist.
    #[test]
    fn test_tool_label_unknown_tool_never_contains_json_braces() {
        let call = make_tool_call(
            "custom.frobnicate",
            harw_tools::serde_json::json!({
                "target": "widget",
                "count": 3,
                "nested": { "a": 1 },
            }),
        );
        let label = tool_label(&call);
        assert!(!label.contains('{'), "war: {label:?}");
        assert!(!label.contains('}'), "war: {label:?}");
        assert!(label.starts_with("custom.frobnicate("), "war: {label:?}");
        assert!(label.contains("target: \"widget\""), "war: {label:?}");
        assert!(label.contains("count: 3"), "war: {label:?}");
    }

    /// Unbekannte Werkzeuge ohne Argumentobjekt ergeben `name()`.
    #[test]
    fn test_tool_label_unknown_tool_without_object_arguments() {
        let call = make_tool_call("custom.ping", harw_tools::serde_json::json!("raw"));
        assert_eq!(tool_label(&call), "custom.ping()");
    }

    /// `shell.exec`-Erfolg mit `exit_code == 0`: `Succeeded`, keine
    /// Zusammenfassung, höchstens drei Vorschauzeilen, Rest gezählt.
    #[test]
    fn test_tool_cell_complete_shell_success_previews_three_lines() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "ls" }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "exit_code": 0,
            "stdout": "a.txt\nb.txt\nc.txt\nd.txt\n",
            "stderr": "",
        }));
        cell.complete(&result, 42);

        assert_eq!(cell.state, ToolState::Succeeded);
        assert_eq!(cell.summary, None);
        assert_eq!(cell.preview, vec!["a.txt", "b.txt", "c.txt"]);
        assert_eq!(cell.hidden_lines, 1);

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(lines[0].starts_with("● Shell(ls) · 42ms"), "war: {lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("+1 lines (ctrl+o to expand)")),
            "war: {lines:?}"
        );
    }

    /// `shell.exec` mit `exit_code != 0`: `Failed` und `"exit N"`-Zusammenfassung.
    #[test]
    fn test_tool_cell_complete_shell_failure_sets_failed_state_and_exit_summary() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "false" }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "exit_code": 1,
            "stdout": "",
            "stderr": "boom",
        }));
        cell.complete(&result, 5);

        assert_eq!(cell.state, ToolState::Failed);
        assert_eq!(cell.summary.as_deref(), Some("exit 1"));

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(lines[0].contains("Shell(false)"), "war: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("exit 1")), "war: {lines:?}");
    }

    /// `ToolCallResult::Error` markiert die Zelle als `Failed`; die
    /// Vorschau ist genau die erste Zeile der Fehlermeldung.
    #[test]
    fn test_tool_cell_complete_error_result_previews_first_line() {
        let call = make_tool_call("fs.read", harw_tools::serde_json::json!({ "path": "x" }));
        let mut cell = ToolCell::started(&call);
        let result =
            harw_protocol::items::ToolCallResult::error("Datei nicht gefunden\nDetails: ENOENT");
        cell.complete(&result, 3);

        assert_eq!(cell.state, ToolState::Failed);
        assert_eq!(cell.preview, vec!["Datei nicht gefunden".to_owned()]);

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(lines[0].starts_with("● Read(x)"), "war: {lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("Datei nicht gefunden")),
            "war: {lines:?}"
        );
    }

    /// Ausgeklappt zeigt die Zelle die vollständige Ausgabe statt nur der
    /// Vorschau — kein „ausgeblendet“-Hinweis mehr.
    #[test]
    fn test_tool_cell_expanded_shows_all_output_lines() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "ls" }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "exit_code": 0,
            "stdout": "eins\nzwei\ndrei\nvier\nfuenf\n",
            "stderr": "",
        }));
        cell.complete(&result, 9);
        cell.set_expanded(true);

        let joined = lines_to_strings(&cell.display_lines(80, style::Theme::Dark)).join("\n");
        for line in ["eins", "zwei", "drei", "vier", "fuenf"] {
            assert!(joined.contains(line), "Zeile {line} fehlt: {joined}");
        }
        assert!(!joined.contains("ausgeblendet"), "war: {joined}");
        assert!(!joined.contains("ctrl+o"), "war: {joined}");
    }

    /// `fs.read`-Erfolg zählt die Zeilen im Feld `content` und zeigt keine
    /// Vorschauzeilen (nur die Zusammenfassung).
    #[test]
    fn test_tool_cell_complete_fs_read_counts_lines() {
        let call = make_tool_call(
            "fs.read",
            harw_tools::serde_json::json!({ "path": "a.txt" }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "content": "zeile1\nzeile2\nzeile3",
        }));
        cell.complete(&result, 1);

        assert_eq!(cell.summary.as_deref(), Some("3 lines"));
        assert!(cell.preview.is_empty());
    }

    /// `latex.build` mit `status = not_installed`: Zusammenfassung nennt die
    /// fehlenden Programme, der Hinweis für die Nutzerin steht vollständig
    /// und aufgeklappt in der Zelle.
    #[test]
    fn test_tool_cell_latex_build_not_installed_shows_user_message() {
        let call = make_tool_call(
            "latex.build",
            harw_tools::serde_json::json!({ "file": "main.tex" }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "status": "not_installed",
            "missing": ["latexmk", "xelatex"],
            "user_message": "LaTeX fehlt: latexmk, xelatex. · Debian/Ubuntu: sudo apt install latexmk",
        }));
        cell.complete(&result, 1);

        assert_eq!(
            cell.summary.as_deref(),
            Some("LaTeX not installed: latexmk, xelatex")
        );
        assert!(cell.expanded, "Hinweis darf nicht eingeklappt sein");
        assert_eq!(
            cell.full_output,
            vec![
                "LaTeX fehlt: latexmk, xelatex.".to_owned(),
                "Debian/Ubuntu: sudo apt install latexmk".to_owned(),
            ]
        );
    }

    /// `fs.edit`-Erfolg: Zusammenfassung „N Ersetzung(en) in <pfad>“, die
    /// Vorschau zeigt die `-`/`+`-Zeilen des Diff-Ausschnitts.
    #[test]
    fn test_tool_cell_complete_fs_edit_summarizes_replacements() {
        let call = make_tool_call(
            "fs.edit",
            harw_tools::serde_json::json!({
                "path": "src/main.rs",
                "old_string": "a",
                "new_string": "b",
            }),
        );
        assert_eq!(tool_label(&call), "Edit(src/main.rs)");
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "path": "src/main.rs",
            "replacements": 1,
            "diff_excerpt": "@@ Zeile 2 @@\n-    let x = 1;\n+    let x = 2;",
        }));
        cell.complete(&result, 1);

        assert_eq!(
            cell.summary.as_deref(),
            Some("1 replacement in src/main.rs")
        );
        assert_eq!(
            cell.preview,
            vec!["-    let x = 1;".to_owned(), "+    let x = 2;".to_owned()]
        );
        assert_eq!(cell.hidden_lines, 0);
        assert_eq!(cell.full_output.len(), 3);

        let mut many = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "path": "a.txt",
            "replacements": 3,
            "diff_excerpt": "@@ Zeile 1 @@\n-foo\n+bar\n@@ Zeile 2 @@\n-foo\n+bar",
        }));
        many.complete(&result, 1);
        assert_eq!(many.summary.as_deref(), Some("3 replacements in a.txt"));
        assert_eq!(many.preview.len(), TOOL_CELL_COLLAPSED_LINES);
        assert_eq!(many.hidden_lines, 1);
    }

    /// `fs.search`-Erfolg zählt die Treffer im Feld `matches`.
    #[test]
    fn test_tool_cell_complete_fs_search_counts_matches() {
        let call = make_tool_call(
            "fs.search",
            harw_tools::serde_json::json!({ "pattern": "TODO" }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "matches": ["a", "b"],
        }));
        cell.complete(&result, 1);

        assert_eq!(cell.summary.as_deref(), Some("2 hits"));
    }

    /// Setzt eine Freigabe-Notiz; sie erscheint gedimmt in der Kopfzeile.
    #[test]
    fn test_tool_cell_set_approval_note_appears_in_header() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "ls" }),
        );
        let mut cell = ToolCell::started(&call);
        cell.set_approval_note("✓ freigegeben");

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(lines[0].contains("✓ freigegeben"), "war: {lines:?}");
    }

    /// Ein ANSI-Escape in `stdout` erreicht nie den gerenderten Buffer.
    #[test]
    fn test_tool_cell_sanitizes_hostile_stdout() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "ls" }),
        );
        let mut cell = ToolCell::started(&call);
        let hostile = "\u{1b}[31mROT\u{1b}[0m";
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "exit_code": 0,
            "stdout": hostile,
            "stderr": "",
        }));
        cell.complete(&result, 1);

        let joined = lines_to_strings(&cell.display_lines(80, style::Theme::Dark)).join("\n");
        assert!(!joined.contains('\u{1b}'), "war: {joined:?}");
        assert!(joined.contains("⟨ESC⟩ROT⟨ESC⟩"), "war: {joined:?}");
    }

    /// Läuft der Aufruf noch (`Running`), zeigt die Zelle keine Dauer an.
    #[test]
    fn test_tool_cell_running_state_has_no_duration() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "ls" }),
        );
        let cell = ToolCell::started(&call);
        assert_eq!(cell.state, ToolState::Running);
        assert_eq!(cell.duration_ms, None);

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(!lines[0].contains("ms"), "war: {lines:?}");
    }

    /// `ToolVerbosity::Verbose` verhält sich wie ausgeklappt und zeigt
    /// zusätzlich die rohen Aufrufargumente unter dem Label.
    #[test]
    fn test_tool_cell_verbose_shows_raw_arguments() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "ls", "timeout_secs": 30 }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "exit_code": 0,
            "stdout": "eins\nzwei\ndrei\nvier\n",
            "stderr": "",
        }));
        cell.complete(&result, 2);

        let compact = lines_to_strings(&cell.display_lines_with(
            80,
            style::Theme::Dark,
            ToolVerbosity::Compact,
        ));
        let verbose = lines_to_strings(&cell.display_lines_with(
            80,
            style::Theme::Dark,
            ToolVerbosity::Verbose,
        ));

        assert!(
            !compact.join("\n").contains("timeout_secs"),
            "war: {compact:?}"
        );
        assert!(
            verbose.join("\n").contains("timeout_secs"),
            "war: {verbose:?}"
        );
        assert!(verbose.join("\n").contains("30"), "war: {verbose:?}");
        // Verbose verhält sich wie ausgeklappt: alle vier Ausgabezeilen da.
        for line in ["eins", "zwei", "drei", "vier"] {
            assert!(
                verbose.iter().any(|l| l.contains(line)),
                "Zeile {line} fehlt: {verbose:?}"
            );
        }
    }

    /// Eine einzelne sehr lange Zeile (generischer Fallback) bleibt bei
    /// Breite 80 eingeklappt auf Kopfzeile + 3 Zeilen + Hinweis begrenzt;
    /// der Hinweis zählt die versteckten Bildschirmzeilen.
    #[test]
    fn test_tool_cell_long_single_line_collapses_to_three_rows() -> TestResult {
        let call = make_tool_call("custom.tool", harw_tools::serde_json::json!({}));
        let mut cell = ToolCell::started(&call);
        let long = "wort ".repeat(4000);
        let result = harw_protocol::items::ToolCallResult::success(
            harw_tools::serde_json::Value::String(long.clone()),
        );
        cell.complete(&result, 1);
        assert!(cell.preview.iter().all(|l| l.chars().count() <= 500));

        let collapsed = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(collapsed.len() <= 1 + 3 + 1, "war: {collapsed:?}");
        let hint = collapsed.last().ok_or(TestError::Missing("letzte Zeile"))?;
        assert!(hint.contains("ctrl+o to expand"), "war: {collapsed:?}");
        assert!(collapsed[3].trim_end().ends_with('…'), "war: {collapsed:?}");
        // Versteckt: Rest der gekappten Vorschauzeile (500 Zeichen ≈ 7
        // Bildschirmzeilen, davon 3 gezeigt).
        assert!(!hint.contains("+0 "), "war: {hint}");

        cell.set_expanded(true);
        let expanded = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(expanded.len() > collapsed.len(), "war: {expanded:?}");
        assert!(expanded.len() <= 1 + TOOL_CELL_EXPANDED_LINES + 1);
        assert!(
            expanded.join(" ").contains("wort wort"),
            "war: {expanded:?}"
        );
        assert!(!expanded.join("\n").contains("ctrl+o"));
        Ok(())
    }

    /// Ausgeklappt gilt das Limit in Bildschirmzeilen: eine einzige Zeile,
    /// die umgebrochen weit über [`TOOL_CELL_EXPANDED_LINES`] Zeilen hätte,
    /// wird gekappt und der Rest gezählt.
    #[test]
    fn test_tool_cell_expanded_caps_wrapped_rows() -> TestResult {
        let call = make_tool_call("custom.tool", harw_tools::serde_json::json!({}));
        let mut cell = ToolCell::started(&call);
        let long = "x".repeat(64 * 1024);
        let result = harw_protocol::items::ToolCallResult::success(
            harw_tools::serde_json::Value::String(long),
        );
        cell.complete(&result, 1);
        cell.set_expanded(true);

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert_eq!(
            lines.len(),
            1 + TOOL_CELL_EXPANDED_LINES + 1,
            "{}",
            lines.len()
        );
        let last = lines.last().ok_or(TestError::Missing("letzte Zeile"))?;
        assert!(
            last.contains("lines") && last.contains("… +"),
            "war: {last}"
        );
        Ok(())
    }

    /// `explore.projects`: Zusammenfassung „N Projekte“, je Projekt eine
    /// Vorschauzeile `root (kind)`, ausgeklappt formatiertes JSON.
    #[test]
    fn test_tool_cell_explore_projects_previews_one_line_per_project() -> TestResult {
        let call = make_tool_call("explore.projects", harw_tools::serde_json::json!({}));
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "projects": [
                { "root": ".", "kind": "cargo-workspace", "name": "ws", "manifest": "Cargo.toml", "members": ["a", "b"] },
                { "root": "a", "kind": "cargo-crate", "name": "a", "manifest": "a/Cargo.toml", "members": [] },
            ],
            "total": 2,
            "summary": "13 Einträge (dir 5) · 2 Projekte",
            "truncated": false,
        }));
        cell.complete(&result, 1);

        assert_eq!(cell.summary.as_deref(), Some("2 projects"));
        assert_eq!(cell.preview, vec![". (cargo-workspace)", "a (cargo-crate)"]);
        assert_eq!(cell.hidden_lines, 0);

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert_eq!(lines.len(), 1 + 1 + 2, "war: {lines:?}");
        assert!(lines[2].contains(". (cargo-workspace)"), "war: {lines:?}");
        assert!(lines[3].contains("a (cargo-crate)"), "war: {lines:?}");

        cell.set_expanded(true);
        let expanded = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert!(
            expanded.iter().any(|l| l.trim() == "\"members\": ["),
            "war: {expanded:?}"
        );
        Ok(())
    }

    /// Mehr Projekte als das Budget: drei Zeilen, der Rest im Hinweis.
    #[test]
    fn test_tool_cell_explore_projects_many_projects_hint_counts_rest() -> TestResult {
        let call = make_tool_call("explore.projects", harw_tools::serde_json::json!({}));
        let mut cell = ToolCell::started(&call);
        let projects: Vec<_> = (0..10)
            .map(|i| harw_tools::serde_json::json!({ "root": format!("p{i}"), "kind": "git" }))
            .collect();
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "projects": projects,
            "total": 10,
            "truncated": false,
        }));
        cell.complete(&result, 1);

        let lines = lines_to_strings(&cell.display_lines(80, style::Theme::Dark));
        assert_eq!(lines.len(), 1 + 1 + 3 + 1, "war: {lines:?}");
        let hint = lines.last().ok_or(TestError::Missing("letzte Zeile"))?;
        assert!(hint.contains("+7 lines (ctrl+o to expand)"), "war: {hint}");
        Ok(())
    }

    /// `explore.find` und `explore.relations`: je Eintrag eine Zeile.
    #[test]
    fn test_tool_cell_explore_find_and_relations_preview() {
        let call = make_tool_call(
            "explore.find",
            harw_tools::serde_json::json!({ "query": "lib" }),
        );
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "count": 1,
            "matches": [{ "path": "src/lib.rs", "kind": "rust", "size": 10 }],
            "truncated": false,
        }));
        cell.complete(&result, 1);
        assert_eq!(cell.summary.as_deref(), Some("1 hits"));
        assert_eq!(cell.preview, vec!["src/lib.rs (rust)"]);

        let call = make_tool_call("explore.relations", harw_tools::serde_json::json!({}));
        let mut cell = ToolCell::started(&call);
        let result = harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
            "relations": [{ "from": ".", "to": "a", "kind": "member", "label": null }],
            "total": 1,
            "truncated": true,
        }));
        cell.complete(&result, 1);
        assert_eq!(cell.summary.as_deref(), Some("1 relations (truncated)"));
        assert_eq!(cell.preview, vec![". → a (member)"]);
    }

    /// `ToolGroupCell::accepts` grenzt lesende `fs.*`-Aufrufe von
    /// Seiteneffekt-Aufrufen (`shell.exec`, `fs.write`) und unbekannten
    /// Werkzeugen ab.
    #[test]
    fn test_tool_group_cell_accepts_only_read_only_fs_tools() {
        for tool in ["fs.read", "fs.search", "fs.grep", "fs.list", "fs.glob"] {
            assert!(ToolGroupCell::accepts(tool), "sollte akzeptieren: {tool}");
        }
        for tool in ["shell.exec", "fs.write", "transfer_to_explorer", "custom.x"] {
            assert!(!ToolGroupCell::accepts(tool), "sollte ablehnen: {tool}");
        }
    }

    /// Die eingeklappte Gruppen-Sammelzeile nennt die Zahl je Kategorie.
    #[test]
    fn test_tool_group_cell_collapsed_summary_counts_categories() -> TestResult {
        let mut group = ToolGroupCell::new();

        let read_call = make_tool_call("fs.read", harw_tools::serde_json::json!({ "path": "a" }));
        let read_cell = Arc::new(Mutex::new(ToolCell::started(&read_call)));
        read_cell.lock().map_err(ctx("Mutex vergiftet"))?.complete(
            &harw_protocol::items::ToolCallResult::success(
                harw_tools::serde_json::json!({ "content": "x" }),
            ),
            1,
        );
        group.push(Arc::clone(&read_cell));

        let read_call_2 = make_tool_call("fs.read", harw_tools::serde_json::json!({ "path": "b" }));
        let read_cell_2 = Arc::new(Mutex::new(ToolCell::started(&read_call_2)));
        read_cell_2
            .lock()
            .map_err(ctx("Mutex vergiftet"))?
            .complete(
                &harw_protocol::items::ToolCallResult::success(
                    harw_tools::serde_json::json!({ "content": "y" }),
                ),
                1,
            );
        group.push(Arc::clone(&read_cell_2));

        let search_call = make_tool_call(
            "fs.search",
            harw_tools::serde_json::json!({ "pattern": "TODO" }),
        );
        let search_cell = Arc::new(Mutex::new(ToolCell::started(&search_call)));
        search_cell
            .lock()
            .map_err(ctx("Mutex vergiftet"))?
            .complete(
                &harw_protocol::items::ToolCallResult::success(
                    harw_tools::serde_json::json!({ "matches": [] }),
                ),
                1,
            );
        group.push(search_cell);

        let lines = lines_to_strings(&group.display_lines(80, style::Theme::Dark));
        assert!(
            lines[0].contains("2 files read") && lines[0].contains("1 patterns searched"),
            "war: {lines:?}"
        );

        // Ausklappen läuft in Produktionscode über den direkten Feldzugriff
        // (`app.rs::ToolCellHandle::set_expanded`), nicht über eine eigene
        // `toggle_expanded`-Methode dieser Zelle — dieselbe Zuweisung hier.
        group.expanded = true;
        let expanded = lines_to_strings(&group.display_lines(80, style::Theme::Dark)).join("\n");
        assert!(expanded.contains("Read(a)"), "war: {expanded:?}");
        assert!(expanded.contains("Read(b)"), "war: {expanded:?}");
        assert!(
            expanded.contains("Search(\"TODO\" in .)"),
            "war: {expanded:?}"
        );
        Ok(())
    }

    /// Ist eine der gruppierten Zellen fehlgeschlagen, färbt sich der
    /// Statuspunkt rot und die Sammelzeile nennt die Fehlerzahl.
    #[test]
    fn test_tool_group_cell_reports_failure_count() -> TestResult {
        let mut group = ToolGroupCell::new();
        let ok_call = make_tool_call("fs.read", harw_tools::serde_json::json!({ "path": "a" }));
        let ok_cell = Arc::new(Mutex::new(ToolCell::started(&ok_call)));
        ok_cell.lock().map_err(ctx("Mutex vergiftet"))?.complete(
            &harw_protocol::items::ToolCallResult::success(
                harw_tools::serde_json::json!({ "content": "x" }),
            ),
            1,
        );
        group.push(ok_cell);

        let bad_call = make_tool_call("fs.read", harw_tools::serde_json::json!({ "path": "b" }));
        let bad_cell = Arc::new(Mutex::new(ToolCell::started(&bad_call)));
        bad_cell.lock().map_err(ctx("Mutex vergiftet"))?.complete(
            &harw_protocol::items::ToolCallResult::error("nicht gefunden"),
            1,
        );
        group.push(bad_cell);

        let joined = lines_to_strings(&group.display_lines(80, style::Theme::Dark)).join("\n");
        assert!(joined.contains("1 failed"), "war: {joined:?}");
        Ok(())
    }

    /// PL-97 M3: `accepts` entscheidet über den Aktivitätsdeskriptor;
    /// `doc.read_pdf` (handgeschrieben, beobachtet `path`) gehört dazu.
    #[test]
    fn test_tool_group_cell_accepts_follows_the_descriptor() {
        assert!(ToolGroupCell::accepts("doc.read_pdf"));
        for tool in ["fs.edit", "job.status", "job.start", "process.list"] {
            assert!(!ToolGroupCell::accepts(tool), "sollte ablehnen: {tool}");
        }
    }

    /// Hilfe: abgeschlossene Zelle eines Werkzeugs.
    fn finished_cell(
        tool: &str,
        arguments: harw_tools::serde_json::Value,
        result: harw_protocol::items::ToolCallResult,
    ) -> Result<SharedToolCell, TestError> {
        let cell = Arc::new(Mutex::new(ToolCell::started(&make_tool_call(
            tool, arguments,
        ))));
        cell.lock()
            .map_err(ctx("Mutex vergiftet"))?
            .complete(&result, 1);
        Ok(cell)
    }

    /// Hilfe: Reducer-Stand von `fs.edit(A)` (Ausgang `edit_failed`) und
    /// `reads` beobachtenden Aufrufen auf `A`.
    fn edit_read_loop(reads: u64, edit_failed: bool) -> Result<PatternInstance, TestError> {
        use harw_activity::{
            ActivityDescriptor, ActivityEvent, ActivityKey, ActivityOwner, Lifecycle, Outcome,
            Reducer,
        };
        let edit = ActivityDescriptor::new("filesystem", "edit", Some("path"), Effect::Mutate);
        let read = ActivityDescriptor::new("filesystem", "read", Some("path"), Effect::Observe);
        let event = |seq: u64, descriptor: &ActivityDescriptor, lifecycle: Lifecycle| {
            ActivityEvent::new(
                seq,
                ActivityOwner::session("root")
                    .with_turn(1)
                    .with_call(format!("c{}", seq.div_ceil(2))),
                descriptor.clone(),
                lifecycle,
            )
            .with_resource(ActivityKey::Path("A".into()))
        };
        let mut reducer = Reducer::new();
        reducer.apply(&event(1, &edit, Lifecycle::Started));
        let outcome = if edit_failed {
            Outcome::failed("error")
        } else {
            Outcome::Succeeded
        };
        let mut last = reducer.apply(&event(2, &edit, Lifecycle::Finished).with_outcome(outcome));
        for index in 0..reads {
            let seq = 3 + 2 * index;
            reducer.apply(&event(seq, &read, Lifecycle::Started));
            last = reducer.apply(&event(seq + 1, &read, Lifecycle::Finished));
        }
        last.pop()
            .map(|update| update.instance)
            .ok_or(TestError::Missing("projection update"))
    }

    /// PL-97 M3: `fs.edit(A)` und dreimal `fs.read(A)` werden eine Zeile
    /// `A · Edit ×1 · Read ×3`; ausgeklappt folgen die einzelnen Aufrufe.
    #[test]
    fn test_activity_group_renders_the_edit_read_loop() -> TestResult {
        let instance = edit_read_loop(3, false)?;
        assert_eq!(instance.pattern, PatternId::FILE_EDIT_READ_LOOP);
        let mut group = ToolGroupCell::for_projection("A".to_owned(), instance);
        group.push(finished_cell(
            "fs.edit",
            harw_tools::serde_json::json!({ "path": "A" }),
            harw_protocol::items::ToolCallResult::success(
                harw_tools::serde_json::json!({ "replacements": 1, "path": "A" }),
            ),
        )?);
        // Mit einer Zelle sieht die Gruppe genau wie diese Zelle aus.
        let single = lines_to_strings(&group.display_lines(80, style::Theme::Dark));
        let alone = group
            .cells
            .first()
            .ok_or(TestError::Missing("Zelle"))?
            .lock()
            .map_err(ctx("Mutex vergiftet"))?
            .display_lines(80, style::Theme::Dark);
        assert_eq!(single, lines_to_strings(&alone));

        for _ in 0..3 {
            group.push(finished_cell(
                "fs.read",
                harw_tools::serde_json::json!({ "path": "A" }),
                harw_protocol::items::ToolCallResult::success(
                    harw_tools::serde_json::json!({ "content": "x" }),
                ),
            )?);
        }
        let lines = lines_to_strings(&group.display_lines(80, style::Theme::Dark));
        assert_eq!(lines, vec!["● A · Edit ×1 · Read ×3"]);
        let activity = lines_to_strings(&group.display_lines_with(
            80,
            style::Theme::Dark,
            ToolVerbosity::Activity,
        ));
        assert_eq!(activity, lines);

        group.expanded = true;
        let expanded = lines_to_strings(&group.display_lines(80, style::Theme::Dark));
        assert_eq!(
            expanded.first().map(String::as_str),
            Some("● A · Edit ×1 · Read ×3")
        );
        assert_eq!(
            expanded
                .iter()
                .filter(|line| line.contains("Read(A)"))
                .count(),
            3
        );
        assert!(expanded.iter().any(|line| line.contains("Edit(A)")));
        Ok(())
    }

    /// PL-97 M3: ein fehlgeschlagener verändernder Aufruf bleibt als ✗ am
    /// Verb und als Fehlerzahl sichtbar; ein veralteter Stand wird verworfen.
    #[test]
    fn test_activity_group_keeps_a_failed_edit_visible() -> TestResult {
        let instance = edit_read_loop(1, true)?;
        let mut group = ToolGroupCell::for_projection("A".to_owned(), edit_read_loop(0, true)?);
        assert!(group.update_projection(&instance));
        assert!(!group.update_projection(&instance), "gleiche Revision");
        group.push(finished_cell(
            "fs.edit",
            harw_tools::serde_json::json!({ "path": "A" }),
            harw_protocol::items::ToolCallResult::error("old string not found"),
        )?);
        group.push(finished_cell(
            "fs.read",
            harw_tools::serde_json::json!({ "path": "A" }),
            harw_protocol::items::ToolCallResult::success(
                harw_tools::serde_json::json!({ "content": "x" }),
            ),
        )?);
        let lines = lines_to_strings(&group.display_lines(80, style::Theme::Dark));
        assert_eq!(lines, vec!["✗ A · Edit ×1 ✗1 · Read ×1", "  ⎿  1 failed"]);
        // Eine Lese-Gruppe nimmt keinen Reducer-Stand an.
        assert!(!ToolGroupCell::new().update_projection(&instance));
        Ok(())
    }

    /// PL-97 M3 (aus PR #76 B11a): `ToolVerbosity::Activity` rendert genau
    /// eine Zeile — Statuspunkt, Label, Zusammenfassung und Dauer; weder rohe
    /// Argumente noch Ergebnistext.
    #[test]
    fn test_tool_cell_activity_is_single_line() {
        let call = make_tool_call(
            "shell.exec",
            harw_tools::serde_json::json!({ "command": "ls", "timeout_secs": 30 }),
        );
        let mut cell = ToolCell::started(&call);
        cell.complete(
            &harw_protocol::items::ToolCallResult::success(harw_tools::serde_json::json!({
                "exit_code": 2,
                "stdout": "eins\nzwei\n",
                "stderr": "",
            })),
            2,
        );
        let activity = lines_to_strings(&cell.display_lines_with(
            80,
            style::Theme::Dark,
            ToolVerbosity::Activity,
        ));
        assert_eq!(activity, vec!["✗ Shell(ls) · exit 2 · 2ms"]);

        // Ausgeklappt zeigt `Activity` die Details wie `Compact`, ohne rohe
        // Argumente (die bleiben `Verbose` vorbehalten).
        cell.set_expanded(true);
        let expanded = lines_to_strings(&cell.display_lines_with(
            80,
            style::Theme::Dark,
            ToolVerbosity::Activity,
        ));
        assert!(
            expanded.iter().any(|line| line.contains("eins")),
            "{expanded:?}"
        );
        assert!(
            !expanded.join("\n").contains("timeout_secs"),
            "{expanded:?}"
        );
    }

    /// PL-97 M3 (aus PR #76 B11a): in der Lese-Gruppe zeigt `Activity` die
    /// Sammelzeile, ausgeklappt die einzelnen Aufrufe.
    #[test]
    fn test_tool_group_cell_activity_summarizes_and_expands() -> TestResult {
        let mut group = ToolGroupCell::new();
        for path in ["a", "b"] {
            group.push(finished_cell(
                "fs.read",
                harw_tools::serde_json::json!({ "path": path }),
                harw_protocol::items::ToolCallResult::success(
                    harw_tools::serde_json::json!({ "content": "x" }),
                ),
            )?);
        }
        let activity = lines_to_strings(&group.display_lines_with(
            80,
            style::Theme::Dark,
            ToolVerbosity::Activity,
        ));
        assert_eq!(activity, vec!["● 2 files read"]);
        group.expanded = true;
        let expanded = lines_to_strings(&group.display_lines_with(
            80,
            style::Theme::Dark,
            ToolVerbosity::Activity,
        ))
        .join("\n");
        assert!(expanded.contains("Read(a)") && expanded.contains("Read(b)"));
        Ok(())
    }

    /// PL-97 M3 (aus PR #76 B14): keine Zeile breiter als `width`, auch bei
    /// CJK (zwei Spalten je Zeichen).
    #[test]
    fn test_wrap_plain_cjk_never_exceeds_width() {
        use unicode_width::UnicodeWidthStr;
        let text = "你好世界 これは 日本語の テキストです longer_ascii_word_here";
        let lines = lines_to_strings(&wrap_plain(text, 10));
        assert!(lines.len() >= 2, "war: {lines:?}");
        for line in &lines {
            let width = UnicodeWidthStr::width(line.as_str());
            assert!(width <= 10, "Zeile '{line}' ist {width} Spalten breit");
        }
        // Kein Zeichen geht verloren.
        let joined: String = lines
            .concat()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let original: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(joined, original);
    }

    /// PL-97 M3 (aus PR #76 B14): überlange Pfade brechen an weichen
    /// Trennpunkten (`/`, `·`, `_`), der Trenner bleibt am Segmentende.
    #[test]
    fn test_wrap_plain_breaks_paths_at_soft_break_points() {
        let lines = lines_to_strings(&wrap_plain("crates/harw-tui/src/history_cell.rs und", 12));
        assert_eq!(
            lines,
            vec!["crates/", "harw-tui/", "src/history_", "cell.rs", "und"]
        );
        // Ohne Trennpunkt bleibt es bei der harten Trennung wie bisher.
        assert_eq!(
            lines_to_strings(&wrap_plain("abcdefghij xy", 4)),
            vec!["abcd", "efgh", "ij", "xy"]
        );
    }

    /// Runde 5, Teil M: ein Turn-Ende nennt seinen echten Grund; nur der
    /// Resume-Pfad sagt „Resume-Abbruch".
    #[test]
    fn test_incomplete_label_names_the_real_reason() {
        let call = make_tool_call(
            "transfer_to_root-orchestrator",
            harw_tools::serde_json::json!({ "task": "Umsetzen" }),
        );
        let mut cell = ToolCell::started(&call);
        cell.mark_incomplete_with("unvollständig (abgebrochen)");
        assert_eq!(cell.state, ToolState::Failed);
        assert_eq!(cell.summary.as_deref(), Some("unvollständig (abgebrochen)"));

        let mut resumed = ToolCell::started(&call);
        resumed.mark_incomplete();
        assert_eq!(
            resumed.summary.as_deref(),
            Some("incomplete (resume interrupted)")
        );
    }

    /// Runde 5, Teil M: der Endbericht eines Kind-Agenten erscheint als
    /// echter Grund in der Werkzeugzelle.
    #[test]
    fn test_child_end_report_shows_the_real_reason() {
        let call = make_tool_call(
            "transfer_to_root-orchestrator",
            harw_tools::serde_json::json!({ "task": "Umsetzen" }),
        );
        let mut cell = ToolCell::started(&call);
        cell.complete(
            &harw_protocol::items::ToolCallResult::error(
                "[child_end status=timeout handoff=yes] Zeitbudget 15 min erreicht\nKind-Agent …",
            ),
            1_224_814,
        );
        assert_eq!(cell.state, ToolState::Failed);
        assert_eq!(
            cell.summary.as_deref(),
            Some("cancelled: Zeitbudget 15 min erreicht · handoff available")
        );
        // Ein gewöhnlicher Fehler bleibt ohne Zusammenfassung.
        let mut plain = ToolCell::started(&call);
        plain.complete(&harw_protocol::items::ToolCallResult::error("kaputt"), 1);
        assert_eq!(plain.summary, None);
    }
}

#[cfg(test)]
#[path = "history_cell_localization_tests.rs"]
mod localization_tests;

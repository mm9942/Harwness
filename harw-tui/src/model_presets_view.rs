//! Zusammenstellungen der Modellrollen (`/models manage`, Taste `p`).
//!
//! Plan: `docs/planning/model-management/README.md`, Abschnitte 3.2, 5 und 6
//! (Paket 11).
//!
//! # Verantwortung
//! Listet die gespeicherten Zusammenstellungen, markiert die aktive und zeigt
//! für die ausgewählte die Wirkung je Rolle. Die Ansicht schreibt keine Datei
//! und führt keine Operation aus. Tasten liefern eine [`ModelPresetsAction`];
//! jede Änderung wird vom Aufrufer erst geplant. Als [`OverlayView`] merkt sie
//! sich die Aktion, bis [`ModelPresetsView::take_action`] sie abholt.
//!
//! Ob ein Modell abgeschaltet ist, prüft erst die Vorschau.
//!
//! # Nebenläufigkeit
//! Keine; der Aufrufer hält die Ansicht exklusiv.
//!
//! # Fehlertypen
//! Keine — eine abgelehnte oder defekte Zusammenstellung wird mit Grund
//! angezeigt und lässt sich nicht anwenden.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent};
use harw_config::{
    PresetError, PresetProblem, PresetProblemKind, ResolvedConfig, RoleEffect, RoleLayers,
    RoleModelRow, RolePreset, capture_preset, plan_preset,
};
use harw_ops::model_admin::ModelChange;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::i18n::{tr, tr_args};
use crate::model_roles_view::role_label;
use crate::overlay_view::{
    OverlayOutcome, OverlayView, content_height, is_down, is_up, plain, render_panel,
    scroll_offset_for,
};
use crate::sanitize::sanitize_reveal_inline;
use crate::style::{self, Theme};

/// Höchstzahl gleichzeitig sichtbarer Listenzeilen.
const LIST_ROWS: usize = 5;

/// Obergrenze für Name und Bezeichnung in Bytes, wie in `model-prefs.toml`.
const MAX_INPUT_BYTES: usize = 512;

/// Ergebnis eines Tastendrucks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ModelPresetsAction {
    Stay,
    Close,
    /// Änderung, die noch geplant werden muss.
    Change(ModelChange),
}

/// Warum eine Zusammenstellung nicht angewendet werden kann, oder ihre
/// Wirkung.
#[derive(Debug, Clone)]
enum PresetState {
    Usable {
        effects: Vec<RoleEffect>,
        overridden_by_project: Vec<String>,
    },
    /// Die Datei setzt Schlüssel, die diese Version nicht erlaubt.
    Refused(Vec<String>),
    /// Mindestens ein Verweis wäre nicht nutzbar.
    Problems(Vec<PresetProblem>),
    /// Eine Ebene oder die Zusammenstellung ist ungültig.
    Invalid(String),
}

/// Eine Zeile der Liste.
#[derive(Debug, Clone)]
struct Entry {
    name: String,
    label: Option<String>,
    /// Anwenden würde die gespeicherten Rollen nicht ändern.
    active: bool,
    state: PresetState,
}

/// Eingabefeld beim Speichern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Label,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Browse,
    ConfirmDelete(String),
    Save {
        name: String,
        label: String,
        /// `None`: kein Feld hat den Fokus.
        focus: Option<Field>,
    },
}

/// Hinweis unter der Überschrift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notice {
    CannotUse,
    NameMissing,
    NameRefused,
}

/// Ansicht „Zusammenstellungen“ (implementiert [`OverlayView`]).
#[derive(Debug, Clone)]
pub(crate) struct ModelPresetsView {
    entries: Vec<Entry>,
    selected: usize,
    mode: Mode,
    notice: Option<Notice>,
    /// Nicht lesbare `model-prefs.toml`: Pfad und Grund. Nicht leer: nichts
    /// lässt sich anwenden, speichern oder löschen.
    broken: Vec<String>,
    /// Erste sichtbare Zeile der Einzelheiten.
    scroll: usize,
    /// Größter sinnvoller Wert von `scroll`, beim Zeichnen bestimmt.
    max_scroll: Cell<usize>,
    /// Höhe der Einzelheiten, beim Zeichnen bestimmt.
    page: Cell<usize>,
    pending: Option<ModelPresetsAction>,
}

impl ModelPresetsView {
    /// Baut die Ansicht. `layers` sind die `config.toml`-Texte, auf die ein
    /// Umschalten wirken würde.
    #[must_use]
    pub(crate) fn new(config: &ResolvedConfig, layers: RoleLayers<'_>) -> Self {
        let prefs = &config.model_prefs;
        let current = capture_values(layers, "current");
        let home_only = capture_values(
            RoleLayers {
                home: layers.home,
                profile: "",
                project: None,
            },
            "current",
        );
        let mut entries: Vec<Entry> = prefs
            .presets
            .iter()
            .filter(|preset| {
                !prefs
                    .refused_presets
                    .iter()
                    .any(|refused| refused.name == preset.name)
            })
            .map(|preset| Entry {
                name: preset.name.clone(),
                label: preset.label.clone(),
                active: is_active(current.as_ref(), home_only.as_ref(), preset),
                state: preset_state(config, layers, preset),
            })
            .collect();
        entries.extend(prefs.refused_presets.iter().map(|refused| Entry {
            name: refused.name.clone(),
            label: None,
            active: false,
            state: PresetState::Refused(refused.keys.clone()),
        }));
        let broken = config
            .model_prefs_broken
            .iter()
            .map(|broken| format!("{}: {}", broken.path.display(), broken.reason))
            .collect();
        Self {
            entries,
            selected: 0,
            mode: Mode::Browse,
            notice: None,
            broken,
            scroll: 0,
            max_scroll: Cell::new(0),
            page: Cell::new(1),
            pending: None,
        }
    }

    /// Holt die über [`OverlayView::on_key`] gemerkte Aktion ab.
    pub(crate) fn take_action(&mut self) -> Option<ModelPresetsAction> {
        self.pending.take()
    }

    /// Verarbeitet einen Tastendruck.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ModelPresetsAction {
        match self.mode {
            Mode::Browse => self.on_browse_key(key),
            Mode::ConfirmDelete(_) => self.on_confirm_key(key),
            Mode::Save { .. } => self.on_save_key(key),
        }
    }

    fn on_browse_key(&mut self, key: KeyEvent) -> ModelPresetsAction {
        if is_down(&key) {
            self.select((self.selected + 1).min(self.entries.len().saturating_sub(1)));
            return ModelPresetsAction::Stay;
        }
        if is_up(&key) {
            self.select(self.selected.saturating_sub(1));
            return ModelPresetsAction::Stay;
        }
        match key.code {
            KeyCode::Esc => return ModelPresetsAction::Close,
            KeyCode::Char('q') if plain(&key) => return ModelPresetsAction::Close,
            KeyCode::PageDown => {
                self.scroll = self
                    .scroll
                    .saturating_add(self.page.get())
                    .min(self.max_scroll.get());
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.page.get()),
            KeyCode::Enter => return self.use_selected(),
            KeyCode::Char('u') if plain(&key) => return self.use_selected(),
            KeyCode::Char('s') if plain(&key) && self.broken.is_empty() => {
                self.notice = None;
                self.mode = Mode::Save {
                    name: String::new(),
                    label: String::new(),
                    focus: Some(Field::Name),
                };
            }
            KeyCode::Delete => self.ask_delete(),
            KeyCode::Char('d') if plain(&key) => self.ask_delete(),
            _ => {}
        }
        ModelPresetsAction::Stay
    }

    fn select(&mut self, index: usize) {
        if index != self.selected {
            self.selected = index;
            self.scroll = 0;
            self.notice = None;
        }
    }

    fn use_selected(&mut self) -> ModelPresetsAction {
        let Some(entry) = self.entries.get(self.selected) else {
            return ModelPresetsAction::Stay;
        };
        if !self.broken.is_empty() || !matches!(entry.state, PresetState::Usable { .. }) {
            self.notice = Some(Notice::CannotUse);
            return ModelPresetsAction::Stay;
        }
        ModelPresetsAction::Change(ModelChange::UsePreset {
            name: entry.name.clone(),
        })
    }

    fn ask_delete(&mut self) {
        if !self.broken.is_empty() {
            return;
        }
        if let Some(entry) = self.entries.get(self.selected) {
            self.notice = None;
            self.mode = Mode::ConfirmDelete(entry.name.clone());
        }
    }

    fn on_confirm_key(&mut self, key: KeyEvent) -> ModelPresetsAction {
        let Mode::ConfirmDelete(name) = &self.mode else {
            return ModelPresetsAction::Stay;
        };
        match key.code {
            KeyCode::Char('y') if plain(&key) => {
                let name = name.clone();
                self.mode = Mode::Browse;
                ModelPresetsAction::Change(ModelChange::DeletePreset { name })
            }
            KeyCode::Char('n') if plain(&key) => {
                self.mode = Mode::Browse;
                ModelPresetsAction::Stay
            }
            KeyCode::Esc => {
                self.mode = Mode::Browse;
                ModelPresetsAction::Stay
            }
            _ => ModelPresetsAction::Stay,
        }
    }

    fn on_save_key(&mut self, key: KeyEvent) -> ModelPresetsAction {
        let Mode::Save { name, label, focus } = &mut self.mode else {
            return ModelPresetsAction::Stay;
        };
        match key.code {
            KeyCode::Esc => {
                if focus.take().is_none() {
                    self.mode = Mode::Browse;
                    self.notice = None;
                }
            }
            KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up => {
                *focus = Some(match (*focus, key.code) {
                    (Some(Field::Name), _) => Field::Label,
                    (None, KeyCode::Up | KeyCode::BackTab) => Field::Label,
                    _ => Field::Name,
                });
            }
            KeyCode::Backspace => {
                let input = match focus {
                    Some(Field::Name) => Some(name),
                    Some(Field::Label) => Some(label),
                    None => None,
                };
                if let Some(input) = input {
                    input.pop();
                }
            }
            KeyCode::Char(c) if plain(&key) => {
                let input = match focus {
                    Some(Field::Name) => Some(name),
                    Some(Field::Label) => Some(label),
                    None => None,
                };
                if let Some(input) = input
                    && input.len() + c.len_utf8() <= MAX_INPUT_BYTES
                {
                    input.push(c);
                }
            }
            KeyCode::Enter => {
                let name = name.trim().to_owned();
                let label = Some(label.trim().to_owned()).filter(|label| !label.is_empty());
                let refused = self.entries.iter().any(|entry| {
                    entry.name == name && matches!(entry.state, PresetState::Refused(_))
                });
                if name.is_empty() {
                    self.notice = Some(Notice::NameMissing);
                } else if refused {
                    self.notice = Some(Notice::NameRefused);
                } else {
                    self.mode = Mode::Browse;
                    self.notice = None;
                    return ModelPresetsAction::Change(ModelChange::SavePreset { name, label });
                }
            }
            _ => {}
        }
        ModelPresetsAction::Stay
    }

    /// Fehler und Hinweis, die in jedem Modus oben stehen.
    fn head_lines(&self, width: usize, theme: Theme) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for broken in &self.broken {
            let text = tr_args(
                "model_admin.preset_broken",
                "Error: saved presets cannot be read: {reason}",
                &[("reason", &sanitize_reveal_inline(broken))],
            );
            push_wrapped(&mut lines, &text, width, style::error_style(theme));
        }
        if let Some(notice) = self.notice {
            let text = match notice {
                Notice::CannotUse => tr(
                    "model_admin.preset_cannot_use",
                    "This preset cannot be used; see the reason below.",
                ),
                Notice::NameMissing => tr("model_admin.preset_name_missing", "Enter a name first."),
                Notice::NameRefused => tr(
                    "model_admin.preset_name_refused",
                    "A preset with this name is not understood and cannot be replaced.",
                ),
            };
            push_wrapped(&mut lines, text, width, style::warning_style(theme));
        }
        lines
    }

    fn list_line(&self, index: usize, entry: &Entry, theme: Theme) -> Line<'static> {
        let selected = index == self.selected;
        let marker = if selected { "❯" } else { " " };
        let (sign, state) = match (&entry.state, entry.active) {
            (PresetState::Usable { .. }, true) => ("*", tr("model_admin.preset_active", "active")),
            (PresetState::Usable { .. }, false) => (" ", ""),
            (_, _) => ("!", tr("model_admin.preset_unusable", "cannot be used")),
        };
        let state = if sign == "!" && entry.active {
            format!("{}, {state}", tr("model_admin.preset_active", "active"))
        } else {
            state.to_owned()
        };
        let mut text = format!("{marker} {sign} ");
        // Der Zustand steht vor dem Namen, damit ein langer Name ihn nicht
        // abschneidet; der volle Name steht in den Einzelheiten.
        if !state.is_empty() {
            text.push_str(&format!("[{state}] "));
        }
        text.push_str(&sanitize_reveal_inline(&entry.name));
        if let Some(label) = &entry.label {
            text.push_str(" — ");
            text.push_str(&sanitize_reveal_inline(label));
        }
        let style = if selected {
            style::selected_style(theme)
        } else {
            Style::default()
        };
        Line::styled(text, style)
    }

    fn detail_lines(&self, entry: &Entry, width: usize, theme: Theme) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let plain_style = Style::default();
        push_wrapped(
            &mut lines,
            &sanitize_reveal_inline(&entry.name),
            width,
            bold,
        );
        if let Some(label) = &entry.label {
            let text = tr_args(
                "model_admin.preset_label",
                "Label: {label}",
                &[("label", &sanitize_reveal_inline(label))],
            );
            push_wrapped(&mut lines, &text, width, plain_style);
        }
        let not_switched = tr(
            "model_admin.preset_not_switched",
            "Not switched: DoD triage, agents, personal assistants.",
        );
        push_wrapped(&mut lines, not_switched, width, style::dim_style(theme));
        match &entry.state {
            PresetState::Usable {
                effects,
                overridden_by_project,
            } => {
                if !overridden_by_project.is_empty() {
                    let text = tr_args(
                        "model_admin.preset_overridden",
                        "The current project overrides: {keys}",
                        &[(
                            "keys",
                            &sanitize_reveal_inline(&overridden_by_project.join(", ")),
                        )],
                    );
                    push_wrapped(&mut lines, &text, width, style::warning_style(theme));
                }
                let heading = tr(
                    "model_admin.preset_effect",
                    "Effect per role, from the next session:",
                );
                push_wrapped(&mut lines, heading, width, bold);
                let mut unchanged = Vec::new();
                let mut changed = false;
                for effect in effects {
                    let role = effect
                        .worker
                        .unwrap_or_else(|| role_label(effect.after.role));
                    if same_model(&effect.before, &effect.after) {
                        unchanged.push(role);
                        continue;
                    }
                    changed = true;
                    let text = format!(
                        "  {role}: {} -> {}",
                        describe(&effect.before),
                        describe(&effect.after)
                    );
                    push_wrapped(&mut lines, &text, width, plain_style);
                }
                if !changed {
                    let text = tr("model_admin.preset_no_change", "No role changes.");
                    push_wrapped(&mut lines, text, width, plain_style);
                }
                if !unchanged.is_empty() {
                    let text = tr_args(
                        "model_admin.preset_unchanged",
                        "Unchanged: {roles}",
                        &[("roles", &unchanged.join(", "))],
                    );
                    push_wrapped(&mut lines, &text, width, style::dim_style(theme));
                }
            }
            PresetState::Refused(keys) => {
                let text = tr_args(
                    "model_admin.preset_refused",
                    "Cannot be used: it sets keys this version does not allow: {keys}",
                    &[("keys", &sanitize_reveal_inline(&keys.join(", ")))],
                );
                push_wrapped(&mut lines, &text, width, style::error_style(theme));
            }
            PresetState::Problems(problems) => {
                let heading = tr("model_admin.preset_problems", "Cannot be used:");
                push_wrapped(&mut lines, heading, width, style::error_style(theme));
                for problem in problems {
                    let reference = format!(
                        "{}/{}",
                        problem.provider.as_deref().unwrap_or("?"),
                        problem.model.as_deref().unwrap_or("?")
                    );
                    let text = format!(
                        "  {}: {} ({})",
                        sanitize_reveal_inline(&problem.key),
                        problem_text(problem.kind),
                        sanitize_reveal_inline(&reference)
                    );
                    push_wrapped(&mut lines, &text, width, style::error_style(theme));
                }
            }
            PresetState::Invalid(reason) => {
                let text = tr_args(
                    "model_admin.preset_invalid",
                    "Cannot be used: {reason}",
                    &[("reason", &sanitize_reveal_inline(reason))],
                );
                push_wrapped(&mut lines, &text, width, style::error_style(theme));
            }
        }
        lines
    }

    fn browse_lines(&self, width: usize, height: usize, theme: Theme) -> Vec<Line<'static>> {
        let mut lines = self.head_lines(width, theme);
        let Some(entry) = self.entries.get(self.selected) else {
            // Bei defekter Datei ist unbekannt, ob es Zusammenstellungen gibt.
            if self.broken.is_empty() {
                let text = tr(
                    "model_admin.preset_empty",
                    "No saved presets. Press s to save the current roles.",
                );
                push_wrapped(&mut lines, text, width, style::dim_style(theme));
            }
            return lines;
        };
        let rows = LIST_ROWS.min(height / 3).max(1);
        let start = scroll_offset_for(self.selected, rows);
        lines.extend(
            self.entries
                .iter()
                .enumerate()
                .skip(start)
                .take(rows)
                .map(|(index, entry)| self.list_line(index, entry, theme)),
        );
        lines.push(Line::styled("─".repeat(width), style::dim_style(theme)));

        let detail = self.detail_lines(entry, width, theme);
        let room = height.saturating_sub(lines.len());
        let overflow = detail.len() > room;
        // Eine Zeile sagt, dass noch mehr folgt.
        let page = if overflow {
            room.saturating_sub(1)
        } else {
            room
        };
        let max = detail.len().saturating_sub(page);
        self.max_scroll.set(max);
        self.page.set(page.max(1));
        let start = self.scroll.min(max);
        lines.extend(detail.into_iter().skip(start).take(page));
        if overflow && room > 0 {
            let more = if start < max {
                tr("model_admin.preset_more", "▼ more (PgDn)")
            } else {
                tr("model_admin.preset_top", "▲ back (PgUp)")
            };
            lines.push(Line::styled(more, style::warning_style(theme)));
        }
        lines
    }

    fn confirm_lines(&self, name: &str, width: usize, theme: Theme) -> Vec<Line<'static>> {
        let mut lines = self.head_lines(width, theme);
        let text = tr_args(
            "model_admin.preset_delete_ask",
            "Delete the preset '{name}'?",
            &[("name", &sanitize_reveal_inline(name))],
        );
        push_wrapped(&mut lines, &text, width, style::warning_style(theme));
        lines
    }

    fn save_lines(
        &self,
        name: &str,
        label: &str,
        focus: Option<Field>,
        width: usize,
        theme: Theme,
    ) -> Vec<Line<'static>> {
        let mut lines = self.head_lines(width, theme);
        let heading = tr("model_admin.preset_save_title", "Save the current roles as");
        push_wrapped(&mut lines, heading, width, Style::default());
        for (field, caption, value) in [
            (
                Field::Name,
                tr("model_admin.preset_field_name", "Name"),
                name,
            ),
            (
                Field::Label,
                tr("model_admin.preset_field_label", "Label (optional)"),
                label,
            ),
        ] {
            let focused = focus == Some(field);
            let marker = if focused { "❯" } else { " " };
            let cursor = if focused { "_" } else { "" };
            let text = format!(
                "{marker} {caption}: {}{cursor}",
                sanitize_reveal_inline(value)
            );
            let style = if focused {
                style::selected_style(theme)
            } else {
                Style::default()
            };
            push_wrapped(&mut lines, &text, width, style);
        }
        if self.entries.iter().any(|entry| entry.name == name.trim()) {
            let text = tr(
                "model_admin.preset_replaces",
                "A preset with this name exists and will be replaced.",
            );
            push_wrapped(&mut lines, text, width, style::warning_style(theme));
        }
        lines
    }
}

impl OverlayView for ModelPresetsView {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: Theme) {
        let width = usize::from(area.width.saturating_sub(2));
        let height = content_height(area, false);
        let (lines, footer) = match &self.mode {
            Mode::Browse => (
                self.browse_lines(width, height, theme),
                tr(
                    "model_admin.preset_keys",
                    "↑↓ select · Enter use · s save · Del delete · PgUp/PgDn scroll · Esc close",
                ),
            ),
            Mode::ConfirmDelete(name) => (
                self.confirm_lines(name, width, theme),
                tr("model_admin.preset_keys_delete", "y delete · n/Esc keep"),
            ),
            Mode::Save { name, label, focus } => (
                self.save_lines(name, label, *focus, width, theme),
                tr(
                    "model_admin.preset_keys_save",
                    "Tab field · Enter save · Esc leave field, again to cancel",
                ),
            ),
        };
        render_panel(
            area,
            buf,
            theme,
            tr("model_admin.preset_title", "Role presets"),
            None,
            &lines,
            0,
            footer,
        );
    }

    fn on_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        match self.handle_key(key) {
            ModelPresetsAction::Stay => OverlayOutcome::Stay,
            ModelPresetsAction::Close => OverlayOutcome::Close,
            action @ ModelPresetsAction::Change(_) => {
                self.pending = Some(action);
                OverlayOutcome::Stay
            }
        }
    }
}

/// Die wirksamen Rollenwerte aus `layers`; `None`, wenn sie nicht bestimmbar
/// sind.
fn capture_values(layers: RoleLayers<'_>, name: &str) -> Option<RolePreset> {
    capture_preset(layers, name, None).ok()
}

/// Ob das Profil nach dem Umschalten denselben Stand hätte wie jetzt. Ein
/// unbestimmbarer Stand ist nie aktiv.
fn is_active(
    current: Option<&RolePreset>,
    home_only: Option<&RolePreset>,
    preset: &RolePreset,
) -> bool {
    let (Some(current), Some(home_only)) = (current, home_only) else {
        return false;
    };
    let mut after = home_only.values.clone();
    after.extend(preset.values.clone());
    after == current.values
}

fn preset_state(
    config: &ResolvedConfig,
    layers: RoleLayers<'_>,
    preset: &RolePreset,
) -> PresetState {
    match plan_preset(config, layers, preset) {
        Ok(plan) => PresetState::Usable {
            effects: plan.effects,
            overridden_by_project: plan.overridden_by_project,
        },
        Err(PresetError::Refused(problems)) => PresetState::Problems(problems),
        Err(PresetError::Config(error)) => PresetState::Invalid(error.to_string()),
    }
}

fn same_model(before: &RoleModelRow, after: &RoleModelRow) -> bool {
    before.provider == after.provider
        && before.model == after.model
        && before.reasoning_effort == after.reasoning_effort
}

/// `anbieter/modell`, bei Bedarf mit Denkstufe.
fn describe(row: &RoleModelRow) -> String {
    let Some(model) = &row.model else {
        return tr("model_admin.preset_not_set", "not set").to_owned();
    };
    let mut text = match &row.provider {
        Some(provider) => format!("{provider}/{model}"),
        None => model.clone(),
    };
    if let Some(effort) = &row.reasoning_effort {
        text.push_str(&format!(" ({effort})"));
    }
    sanitize_reveal_inline(&text)
}

fn problem_text(kind: PresetProblemKind) -> &'static str {
    match kind {
        PresetProblemKind::ProviderMissing => {
            tr("model_admin.preset_provider_missing", "provider is missing")
        }
        PresetProblemKind::ProviderDisabled => tr(
            "model_admin.preset_provider_disabled",
            "provider is disabled",
        ),
        PresetProblemKind::ProviderNotLoggedIn => tr(
            "model_admin.preset_not_logged_in",
            "provider is not logged in",
        ),
        PresetProblemKind::ModelMissing => {
            tr("model_admin.preset_model_missing", "model is missing")
        }
        PresetProblemKind::ModelAmbiguous => tr(
            "model_admin.preset_model_ambiguous",
            "several providers offer this model",
        ),
    }
}

/// Bricht `text` auf `width` Zellen um, möglichst an Leerzeichen. Nichts wird
/// abgeschnitten.
fn push_wrapped(lines: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    let width = width.max(1);
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_inclusive(' ') {
        let cells = UnicodeWidthStr::width(word.trim_end());
        if used > 0 && used + cells > width && cells <= width {
            lines.push(Line::styled(std::mem::take(&mut line), style));
            used = 0;
        }
        for grapheme in word.graphemes(true) {
            let cells = UnicodeWidthStr::width(grapheme);
            if used > 0 && used + cells > width {
                lines.push(Line::styled(std::mem::take(&mut line), style));
                used = 0;
                if grapheme == " " {
                    continue;
                }
            }
            line.push_str(grapheme);
            used += cells;
        }
    }
    if !line.is_empty() {
        lines.push(Line::styled(line, style));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crossterm::event::KeyModifiers;
    use harw_config::{PresetValue, ProviderToml, RefusedPreset};

    use super::*;
    use crate::test_support::display_buffer_text;

    const PROFILE: &str = "default_provider = \"a\"\ndefault_model = \"big\"\n";

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn preset(name: &str, model: &str) -> RolePreset {
        RolePreset {
            name: name.to_owned(),
            label: None,
            values: BTreeMap::from([
                (
                    "default_provider".to_owned(),
                    PresetValue::Text("a".to_owned()),
                ),
                (
                    "default_model".to_owned(),
                    PresetValue::Text(model.to_owned()),
                ),
            ]),
        }
    }

    fn config(presets: Vec<RolePreset>) -> ResolvedConfig {
        let mut config = ResolvedConfig::default();
        let provider: ProviderToml = toml::from_str(
            "name = \"a\"\napi = \"openai-chat\"\nbase_url = \"https://example.invalid/v1\"\n\
             auth = \"env:TEST_API_KEY\"\nmodels = [\"big\", \"small\"]\n",
        )
        .expect("provider fixture");
        config.providers.insert("a".to_owned(), provider);
        // Wie `PROFILE`: die Zeilen „vorher“ kommen aus der Konfiguration.
        config.harness.default_provider = Some("a".to_owned());
        config.harness.default_model = Some("big".to_owned());
        config.model_prefs.presets = presets;
        config
    }

    fn view(config: &ResolvedConfig) -> ModelPresetsView {
        ModelPresetsView::new(
            config,
            RoleLayers {
                home: "",
                profile: PROFILE,
                project: None,
            },
        )
    }

    fn screen(view: &ModelPresetsView, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        view.render(area, &mut buf, Theme::Dark);
        display_buffer_text(&buf)
    }

    #[test]
    fn no_presets_says_so_and_has_nothing_to_use_or_delete() {
        let mut view = view(&config(Vec::new()));
        assert!(screen(&view, 80, 24).contains("No saved presets"));
        assert_eq!(
            view.handle_key(key(KeyCode::Enter)),
            ModelPresetsAction::Stay
        );
        assert_eq!(
            view.handle_key(key(KeyCode::Delete)),
            ModelPresetsAction::Stay
        );
        assert_eq!(view.mode, Mode::Browse);
        assert_eq!(
            view.handle_key(key(KeyCode::Esc)),
            ModelPresetsAction::Close
        );
    }

    #[test]
    fn refused_preset_shows_its_reason_and_cannot_be_used() {
        let mut config = config(Vec::new());
        config.model_prefs.refused_presets = vec![RefusedPreset {
            name: "odd".to_owned(),
            keys: vec!["permissions.mode".to_owned()],
        }];
        let mut view = view(&config);
        assert!(screen(&view, 80, 24).contains("permissions.mode"));
        assert_eq!(
            view.handle_key(key(KeyCode::Enter)),
            ModelPresetsAction::Stay
        );
        assert!(screen(&view, 80, 24).contains("cannot be used"));
    }

    #[test]
    fn preset_with_a_missing_model_cannot_be_used() {
        let mut view = view(&config(vec![preset("gone", "absent")]));
        assert!(screen(&view, 80, 24).contains("model is missing"));
        assert_eq!(
            view.handle_key(key(KeyCode::Enter)),
            ModelPresetsAction::Stay
        );
    }

    #[test]
    fn active_preset_is_marked_and_other_shows_the_change() {
        let mut view = view(&config(vec![
            preset("same", "big"),
            preset("other", "small"),
        ]));
        assert!(view.entries[0].active);
        assert!(!view.entries[1].active);
        assert!(screen(&view, 120, 40).contains("* [active] same"));
        view.handle_key(key(KeyCode::Down));
        assert!(screen(&view, 120, 40).contains("a/big"));
        assert!(screen(&view, 120, 40).contains("a/small"));
        assert_eq!(view.on_key(key(KeyCode::Enter)), OverlayOutcome::Stay);
        assert_eq!(
            view.take_action(),
            Some(ModelPresetsAction::Change(ModelChange::UsePreset {
                name: "other".to_owned()
            }))
        );
    }

    #[test]
    fn delete_asks_first() {
        let mut view = view(&config(vec![preset("same", "big")]));
        assert_eq!(
            view.handle_key(key(KeyCode::Delete)),
            ModelPresetsAction::Stay
        );
        assert!(screen(&view, 80, 24).contains("Delete the preset 'same'?"));
        assert_eq!(
            view.handle_key(key(KeyCode::Enter)),
            ModelPresetsAction::Stay
        );
        assert_eq!(view.handle_key(key(KeyCode::Esc)), ModelPresetsAction::Stay);
        assert_eq!(view.mode, Mode::Browse);
        view.handle_key(key(KeyCode::Delete));
        assert_eq!(
            view.handle_key(key(KeyCode::Char('y'))),
            ModelPresetsAction::Change(ModelChange::DeletePreset {
                name: "same".to_owned()
            })
        );
    }

    #[test]
    fn letters_stay_text_and_escape_first_leaves_the_field() {
        let mut view = view(&config(Vec::new()));
        view.handle_key(key(KeyCode::Char('s')));
        for c in "qsd".chars() {
            assert_eq!(
                view.handle_key(key(KeyCode::Char(c))),
                ModelPresetsAction::Stay
            );
        }
        view.handle_key(key(KeyCode::Tab));
        view.handle_key(key(KeyCode::Char('u')));
        assert_eq!(view.handle_key(key(KeyCode::Esc)), ModelPresetsAction::Stay);
        assert!(matches!(view.mode, Mode::Save { focus: None, .. }));
        assert_eq!(
            view.handle_key(key(KeyCode::Enter)),
            ModelPresetsAction::Change(ModelChange::SavePreset {
                name: "qsd".to_owned(),
                label: Some("u".to_owned()),
            })
        );
    }

    #[test]
    fn unreadable_prefs_are_an_error_and_block_changes() {
        let mut config = config(vec![preset("same", "big")]);
        config.model_prefs_broken = vec![harw_config::BrokenModelPrefs {
            path: "model-prefs.toml".into(),
            line: None,
            reason: "bad".to_owned(),
        }];
        let mut view = view(&config);
        assert!(screen(&view, 80, 24).contains("cannot be read"));
        assert_eq!(
            view.handle_key(key(KeyCode::Enter)),
            ModelPresetsAction::Stay
        );
        view.handle_key(key(KeyCode::Char('s')));
        view.handle_key(key(KeyCode::Delete));
        assert_eq!(view.mode, Mode::Browse);
    }

    #[test]
    fn tiny_areas_do_not_panic() {
        let mut view = view(&config(vec![preset("other", "small")]));
        for step in [None, Some(KeyCode::Delete), Some(KeyCode::Char('s'))] {
            view.mode = Mode::Browse;
            if let Some(code) = step {
                view.handle_key(key(code));
            }
            for width in [0, 1, 2, 3, 10] {
                for height in [0, 1, 2, 3, 6] {
                    screen(&view, width, height);
                }
            }
        }
    }
}

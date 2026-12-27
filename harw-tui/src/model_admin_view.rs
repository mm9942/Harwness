//! Listenansicht der Modellverwaltung (`/models manage`).
//!
//! Plan: `docs/planning/model-management/README.md`, Abschnitte 5 und 6
//! (Paket 11).
//!
//! # Verantwortung
//! Zeigt eine [`ModelsView`] (erzeugt mit `all = true`): schmal mit einem
//! Anbieter, ab [`WIDE_WIDTH`] Spalten mit Anbieterspalte und Einzelheiten.
//! Die Ansicht schreibt keine Datei und führt keine Operation aus. Tasten
//! liefern eine [`ModelAdminAction`]; jede Änderung wird vom Aufrufer erst
//! geplant. Als [`OverlayView`] merkt sie sich die Aktion, bis
//! [`ModelAdminView::take_action`] sie abholt.
//!
//! # Nebenläufigkeit
//! Keine; der Aufrufer hält die Ansicht exklusiv.
//!
//! # Fehlertypen
//! Keine — Fehler kommen als Hinweiszeile an.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use harw_config::{ModelRef, ModelVisibility};
use harw_ops::model_admin::{ModelChange, ModelView, ModelsView, ProviderView, VisibilityRule};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Widget},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::i18n::{tr, tr_args};
use crate::overlay_view::{OverlayOutcome, OverlayView, plain, scroll_offset_for};
use crate::sanitize::sanitize_inline;
use crate::style::{self, Theme};

/// Ab dieser Breite erscheinen Anbieterspalte und Einzelheiten.
const WIDE_WIDTH: u16 = 120;
/// Breite der Anbieterspalte.
const PROVIDER_WIDTH: u16 = 22;
/// Breite der Einzelheiten.
const DETAIL_WIDTH: u16 = 40;
/// Schrittweite der Bildtasten, bevor zum ersten Mal gezeichnet wurde.
const DEFAULT_PAGE: usize = 10;

/// Was das Formular braucht.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelFormRequest {
    /// Neues Modell dieses Anbieters.
    New { provider: String },
    /// Vorhandenes Modell mit seinem angezeigten Stand.
    Edit { model: Box<ModelView> },
}

/// Ergebnis eines Tastendrucks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ModelAdminAction {
    Stay,
    Close,
    /// Übersicht neu laden.
    Reload,
    /// Änderung, die noch geplant werden muss. `direct`: nach einer nicht
    /// blockierten Vorschau ohne Rückfrage anwendbar.
    Change {
        change: ModelChange,
        direct: bool,
    },
    OpenForm(ModelFormRequest),
    /// Modell testen.
    Test(ModelRef),
    /// Zusammenstellungen öffnen.
    OpenPresets,
}

/// Spalte mit dem Fokus (nur in der breiten Ansicht wählbar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Providers,
    Models,
}

/// Gruppe eines Anbieters; die Reihenfolge ist die Anzeigereihenfolge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Ready,
    NotLoggedIn,
    Disabled,
}

fn group(provider: &ProviderView) -> Group {
    if !provider.enabled {
        Group::Disabled
    } else if !provider.logged_in {
        Group::NotLoggedIn
    } else {
        Group::Ready
    }
}

/// Die Ansicht.
#[derive(Debug, Clone)]
pub(crate) struct ModelAdminView {
    data: ModelsView,
    /// Index in `data.providers` (nach Gruppen sortiert).
    provider: usize,
    /// Index in der gefilterten Modelliste.
    selected: usize,
    query: String,
    searching: bool,
    focus: Focus,
    /// Modell, dessen Verwendungen statt einer Löschfrage gezeigt werden.
    uses_of: Option<ModelRef>,
    uses_scroll: usize,
    notice: Option<String>,
    pending: Option<ModelAdminAction>,
    /// Stand des letzten Zeichnens, für `Tab` und die Bildtasten.
    wide: Cell<bool>,
    page: Cell<usize>,
}

impl ModelAdminView {
    /// Baut die Ansicht. `data` muss auch ausgeblendete Modelle enthalten.
    #[must_use]
    pub(crate) fn new(mut data: ModelsView) -> Self {
        data.providers.sort_by_key(group);
        Self {
            data,
            provider: 0,
            selected: 0,
            query: String::new(),
            searching: false,
            focus: Focus::Models,
            uses_of: None,
            uses_scroll: 0,
            notice: None,
            pending: None,
            wide: Cell::new(false),
            page: Cell::new(DEFAULT_PAGE),
        }
    }

    /// Übernimmt einen neuen Stand; Anbieter und Modell bleiben gewählt.
    pub(crate) fn set_data(&mut self, mut data: ModelsView) {
        let provider = self.current_provider().map(|p| p.name.clone());
        let model = self.current_model().map(|m| m.target.clone());
        data.providers.sort_by_key(group);
        self.data = data;
        let found =
            provider.and_then(|name| self.data.providers.iter().position(|p| p.name == name));
        self.provider = found.unwrap_or(0);
        let shown = self.shown();
        self.selected = model
            .and_then(|target| shown.iter().position(|m| m.target == target))
            .unwrap_or_else(|| self.selected.min(shown.len().saturating_sub(1)));
        self.uses_of = None;
        self.notice = None;
    }

    /// Hinweiszeile, etwa eine abgelehnte Änderung.
    pub(crate) fn set_notice(&mut self, text: &str) {
        self.notice = Some(text.to_owned());
    }

    /// Holt die über [`OverlayView::on_key`] gemerkte Aktion ab.
    pub(crate) fn take_action(&mut self) -> Option<ModelAdminAction> {
        self.pending.take()
    }

    fn current_provider(&self) -> Option<&ProviderView> {
        self.data.providers.get(self.provider)
    }

    /// Modelle des Anbieters, die zur Suche passen.
    fn shown(&self) -> Vec<&ModelView> {
        let needle = self.query.to_lowercase();
        let matches = |text: &str| text.to_lowercase().contains(&needle);
        self.current_provider()
            .map(|provider| {
                provider
                    .models
                    .iter()
                    .filter(|model| {
                        needle.is_empty()
                            || matches(&model.target.id)
                            || model.name.as_deref().is_some_and(matches)
                            || model.aliases.iter().any(|alias| matches(alias))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn current_model(&self) -> Option<&ModelView> {
        self.shown().get(self.selected).copied()
    }

    fn switch_provider(&mut self, forward: bool, wrap: bool) {
        let count = self.data.providers.len();
        if count == 0 {
            return;
        }
        let next = match (forward, wrap) {
            (true, true) => (self.provider + 1) % count,
            (false, true) => (self.provider + count - 1) % count,
            (true, false) => (self.provider + 1).min(count - 1),
            (false, false) => self.provider.saturating_sub(1),
        };
        if next != self.provider {
            self.provider = next;
            self.selected = 0;
        }
    }

    fn move_selection(&mut self, forward: bool, step: usize) {
        if self.wide.get() && self.focus == Focus::Providers {
            for _ in 0..step.min(self.data.providers.len()) {
                self.switch_provider(forward, false);
            }
            return;
        }
        let last = self.shown().len().saturating_sub(1);
        self.selected = if forward {
            self.selected.saturating_add(step).min(last)
        } else {
            self.selected.saturating_sub(step)
        };
    }

    /// Verschiebt das gewählte Modell innerhalb seiner Gruppe.
    fn reorder(&self, down: bool) -> ModelAdminAction {
        let (Some(provider), Some(model)) = (self.current_provider(), self.current_model()) else {
            return ModelAdminAction::Stay;
        };
        let peers: Vec<&ModelView> = provider
            .models
            .iter()
            .filter(|peer| peer.favorite == model.favorite)
            .collect();
        let Some(at) = peers.iter().position(|peer| peer.target == model.target) else {
            return ModelAdminAction::Stay;
        };
        let position = if down {
            (at + 1 < peers.len()).then_some(at + 1)
        } else {
            at.checked_sub(1)
        };
        position.map_or(ModelAdminAction::Stay, |position| {
            direct(ModelChange::Move {
                target: model.target.clone(),
                position,
            })
        })
    }

    /// Nächste Listenregel. `All` und `Only`/`Except` lassen dabei dieselben
    /// Modelle sichtbar.
    fn next_rule(&self) -> ModelAdminAction {
        let Some(provider) = self.current_provider() else {
            return ModelAdminAction::Stay;
        };
        if provider.models.is_empty() {
            return ModelAdminAction::Stay;
        }
        let ids = provider.models.iter().map(|model| &model.target.id);
        let rule = match provider.rule {
            ModelVisibility::All => VisibilityRule::Only(ids.cloned().collect()),
            ModelVisibility::Only => VisibilityRule::Except(
                ids.filter(|id| !provider.rule_models.contains(id))
                    .cloned()
                    .collect(),
            ),
            ModelVisibility::Except => VisibilityRule::All,
        };
        preview(ModelChange::SetRule {
            provider: provider.name.clone(),
            rule,
        })
    }

    fn remove(&mut self) -> ModelAdminAction {
        let Some(model) = self.current_model() else {
            return ModelAdminAction::Stay;
        };
        let target = model.target.clone();
        if model.stored_uses.is_empty() {
            return preview(ModelChange::Remove {
                target,
                replacement: None,
            });
        }
        self.uses_of = Some(target);
        self.uses_scroll = 0;
        ModelAdminAction::Stay
    }

    /// Verarbeitet einen Tastendruck.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ModelAdminAction {
        if self.uses_of.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => self.uses_of = None,
                KeyCode::Up => self.uses_scroll = self.uses_scroll.saturating_sub(1),
                KeyCode::Down => {
                    let count = self.current_model().map_or(0, |m| m.stored_uses.len());
                    self.uses_scroll = (self.uses_scroll + 1).min(count.saturating_sub(1));
                }
                _ => {}
            }
            return ModelAdminAction::Stay;
        }
        self.notice = None;
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc => {
                if !self.searching && self.query.is_empty() {
                    return ModelAdminAction::Close;
                }
                self.searching = false;
                self.query.clear();
                self.selected = 0;
            }
            KeyCode::Up if shift && plain(&key) => return self.reorder(false),
            KeyCode::Down if shift && plain(&key) => return self.reorder(true),
            KeyCode::Up => self.move_selection(false, 1),
            KeyCode::Down => self.move_selection(true, 1),
            KeyCode::PageUp => self.move_selection(false, self.page.get().max(1)),
            KeyCode::PageDown => self.move_selection(true, self.page.get().max(1)),
            KeyCode::Home => self.move_selection(false, usize::MAX),
            KeyCode::End => self.move_selection(true, usize::MAX),
            KeyCode::Left => self.switch_provider(false, true),
            KeyCode::Right => self.switch_provider(true, true),
            KeyCode::Tab if self.wide.get() => {
                self.focus = match self.focus {
                    Focus::Providers => Focus::Models,
                    Focus::Models => Focus::Providers,
                };
            }
            KeyCode::Backspace if self.searching => {
                self.query.pop();
                self.selected = 0;
            }
            KeyCode::Enter if self.searching => self.searching = false,
            KeyCode::Char(c) if self.searching => {
                if plain(&key) && !c.is_control() {
                    self.query.push(c);
                    self.selected = 0;
                }
            }
            _ if self.searching => {}
            KeyCode::F(5) => return ModelAdminAction::Reload,
            KeyCode::Enter => {
                if let Some(model) = self.current_model() {
                    return ModelAdminAction::OpenForm(ModelFormRequest::Edit {
                        model: Box::new(model.clone()),
                    });
                }
            }
            KeyCode::Delete => return self.remove(),
            KeyCode::Char(c) if plain(&key) => return self.command(c),
            _ => {}
        }
        ModelAdminAction::Stay
    }

    /// Buchstabenbefehle außerhalb der Suche.
    fn command(&mut self, c: char) -> ModelAdminAction {
        match c {
            '/' => {
                self.searching = true;
                self.focus = Focus::Models;
            }
            'k' => self.move_selection(false, 1),
            'j' => self.move_selection(true, 1),
            'v' => return self.next_rule(),
            'p' => return ModelAdminAction::OpenPresets,
            'n' => {
                if let Some(provider) = self.current_provider() {
                    return ModelAdminAction::OpenForm(ModelFormRequest::New {
                        provider: provider.name.clone(),
                    });
                }
            }
            'g' => {
                if let Some(provider) = self.current_provider().filter(|p| p.new > 0) {
                    return direct(ModelChange::MarkSeen {
                        provider: provider.name.clone(),
                        models: Vec::new(),
                    });
                }
            }
            ' ' | 'f' | 't' | 'T' => {
                let Some(model) = self.current_model() else {
                    return ModelAdminAction::Stay;
                };
                let target = model.target.clone();
                return match c {
                    't' => ModelAdminAction::Test(target),
                    'T' => preview(ModelChange::SetTestModel { target }),
                    'f' => direct(ModelChange::Favorite {
                        on: !model.favorite,
                        target,
                    }),
                    _ if model.hidden_by_rule => direct(ModelChange::Show {
                        provider: target.provider,
                        models: vec![target.id],
                    }),
                    _ => direct(ModelChange::Hide {
                        provider: target.provider,
                        models: vec![target.id],
                        replacement: None,
                    }),
                };
            }
            _ => {}
        }
        ModelAdminAction::Stay
    }

    fn search_text(&self) -> String {
        let cursor = if self.searching { "_" } else { "" };
        format!(
            "{} {}{cursor}",
            tr("pickers.model_admin_search", "Search:"),
            sanitize_inline(&self.query)
        )
    }

    /// Kopf der Modellliste.
    fn column_line(width: u16, theme: Theme) -> Line<'static> {
        let name = name_width(width);
        Line::styled(
            format!(
                "     {} {:>6}  {}  {}",
                fit(tr("pickers.model_admin_col_model", "Model"), name),
                fit(tr("pickers.model_admin_col_context", "Ctx"), 6).trim_end(),
                tr("pickers.model_admin_col_caps", "IRT"),
                tr("pickers.model_admin_col_note", "Note"),
            ),
            Style::default()
                .fg(style::accent_color(theme))
                .add_modifier(Modifier::BOLD),
        )
    }

    /// Sichtbarer Ausschnitt der Modellliste.
    fn list_lines(&self, width: u16, height: usize, theme: Theme) -> Vec<Line<'static>> {
        let shown = self.shown();
        if shown.is_empty() {
            let text = if self.current_provider().is_none() {
                tr(
                    "pickers.model_admin_no_providers",
                    "No providers configured.",
                )
            } else if self.query.is_empty() {
                tr(
                    "pickers.model_admin_no_models",
                    "No models for this provider. n adds one.",
                )
            } else {
                tr(
                    "pickers.model_admin_no_match",
                    "No model matches the search.",
                )
            };
            return vec![Line::styled(format!("  {text}"), style::dim_style(theme))];
        }
        let name = name_width(width);
        let selected = self.selected.min(shown.len() - 1);
        shown
            .iter()
            .enumerate()
            .skip(scroll_offset_for(selected, height))
            .take(height)
            .map(|(index, model)| {
                let cursor = if index == selected { "> " } else { "  " };
                let favorite = if model.favorite { '*' } else { ' ' };
                let hidden = if model.visible() { ' ' } else { '-' };
                let context = model
                    .context_window
                    .map_or_else(|| "?".to_owned(), size_text);
                let text = format!(
                    "{cursor}{favorite}{hidden} {} {context:>6}  {}{}{}  {}",
                    fit(&model.target.id, name),
                    sign(model.image_input),
                    sign(model.reasoning),
                    sign(model.tool_calling),
                    note(model),
                );
                let row = if index == selected {
                    style::selected_style(theme)
                } else {
                    Style::default()
                };
                Line::styled(text, row)
            })
            .collect()
    }

    /// Anbieterspalte samt Gruppenüberschriften.
    fn provider_lines(&self, height: usize, theme: Theme) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let mut focus_line = 0;
        let mut last = Group::Ready;
        for (index, provider) in self.data.providers.iter().enumerate() {
            let now = group(provider);
            if now != last {
                let count = self
                    .data
                    .providers
                    .iter()
                    .filter(|p| group(p) == now)
                    .count();
                lines.push(Line::from(""));
                lines.push(Line::styled(
                    format!("{} ({count})", group_label(now)),
                    style::dim_style(theme),
                ));
                last = now;
            }
            let selected = index == self.provider;
            let marker = match (selected, self.focus) {
                (true, Focus::Providers) => ">>",
                (true, Focus::Models) => "> ",
                (false, _) => "  ",
            };
            let count = format!("{}/{}", provider.visible, provider.total);
            let name = usize::from(PROVIDER_WIDTH).saturating_sub(count.len() + 3);
            if selected {
                focus_line = lines.len();
            }
            let row = if selected {
                style::selected_style(theme)
            } else {
                Style::default()
            };
            lines.push(Line::styled(
                format!("{marker}{} {count}", fit(&provider.name, name)),
                row,
            ));
        }
        let skip = scroll_offset_for(focus_line, height);
        lines.into_iter().skip(skip).take(height).collect()
    }

    /// Einzelheiten der breiten Ansicht.
    fn detail_lines(&self, theme: Theme) -> Vec<Line<'static>> {
        let Some(model) = self.current_model() else {
            return Vec::new();
        };
        let row = |label: &str, value: String, field: Option<harw_config::ModelField>| {
            let own = if field.is_some_and(|f| model.own_fields.contains(&f)) {
                format!("  ({})", tr("pickers.model_admin_own", "own"))
            } else {
                String::new()
            };
            Line::from(format!(
                "{} {}{own}",
                fit(label, 12),
                sanitize_inline(&value)
            ))
        };
        let unknown = || "?".to_owned();
        let mut lines = vec![
            row(
                tr("pickers.model_admin_name", "Name"),
                model.name.clone().unwrap_or_else(unknown),
                Some(harw_config::ModelField::Name),
            ),
            row(
                tr("pickers.model_admin_alias", "Alias"),
                alias_text(model),
                Some(harw_config::ModelField::Aliases),
            ),
            row(
                tr("pickers.model_admin_context", "Context"),
                model.context_window.map_or_else(unknown, size_text),
                Some(harw_config::ModelField::ContextWindow),
            ),
            row(
                tr("pickers.model_admin_output", "Output"),
                model.max_tokens.map_or_else(unknown, size_text),
                Some(harw_config::ModelField::MaxTokens),
            ),
            row(
                tr("pickers.model_admin_image", "Image"),
                word(model.image_input).to_owned(),
                Some(harw_config::ModelField::ImageInput),
            ),
            row(
                tr("pickers.model_admin_thinking", "Thinking"),
                word(model.reasoning).to_owned(),
                Some(harw_config::ModelField::Reasoning),
            ),
            row(
                tr("pickers.model_admin_tools", "Tools"),
                word(model.tool_calling).to_owned(),
                Some(harw_config::ModelField::ToolCalling),
            ),
            row(
                tr("pickers.model_admin_status", "Status"),
                lifecycle_word(model.lifecycle).to_owned(),
                None,
            ),
        ];
        for (label, uses) in [
            (
                tr("pickers.model_admin_used_by", "Used by"),
                &model.stored_uses,
            ),
            (
                tr("pickers.model_admin_implied", "Implied by"),
                &model.implied_uses,
            ),
        ] {
            if uses.is_empty() {
                continue;
            }
            lines.push(Line::styled(label.to_owned(), style::dim_style(theme)));
            lines.extend(
                uses.iter()
                    .map(|usage| Line::from(format!("  {}", sanitize_inline(usage.usage.name())))),
            );
        }
        lines
    }

    fn header_text(&self) -> String {
        let Some(provider) = self.current_provider() else {
            return format!("{} —", tr("pickers.model_admin_provider", "Provider:"));
        };
        let state = match group(provider) {
            Group::Ready => tr("pickers.model_admin_logged_in", "logged in"),
            other => group_label(other),
        };
        format!(
            "{} < {} >  {state}  {}",
            tr("pickers.model_admin_provider", "Provider:"),
            fit(
                &provider.name,
                UnicodeWidthStr::width(provider.name.as_str()).min(20)
            ),
            rule_text(provider),
        )
    }

    /// Hinweis, sonst Warnung zu unvollständigen Verwendungen.
    fn warning(&self) -> Option<String> {
        if let Some(notice) = &self.notice {
            return Some(sanitize_inline(notice));
        }
        (!self.data.unreadable.is_empty()).then(|| {
            tr_args(
                "pickers.model_admin_unreadable",
                "Uses are incomplete: {count} sources are unreadable",
                &[("count", &self.data.unreadable.len().to_string())],
            )
        })
    }

    fn render_uses(&self, inner: Rect, buf: &mut Buffer, theme: Theme, target: &ModelRef) {
        let model = self.current_model().filter(|model| model.target == *target);
        let head = [
            Line::from(sanitize_inline(&format!(
                "{}/{}",
                target.provider, target.id
            ))),
            Line::from(tr(
                "pickers.model_admin_in_use",
                "In use and therefore not removable. Used by:",
            )),
        ];
        put_lines(buf, inner, &head);
        let body: Vec<Line<'static>> = model
            .map(|model| {
                model
                    .stored_uses
                    .iter()
                    .skip(self.uses_scroll)
                    .map(|usage| {
                        Line::from(sanitize_inline(&format!(
                            "  - {} ({})",
                            usage.usage.name(),
                            usage.place
                        )))
                    })
                    .collect()
            })
            .unwrap_or_default();
        put_lines(buf, rows(inner, 3, inner.height.saturating_sub(4)), &body);
        put_lines(
            buf,
            rows(inner, inner.height.saturating_sub(1), 1),
            &[Line::styled(
                tr("pickers.model_admin_uses_keys", "Up/Down scroll  Esc back"),
                style::dim_style(theme),
            )],
        );
    }

    fn render_narrow(&self, inner: Rect, buf: &mut Buffer, theme: Theme) {
        let dim = style::dim_style(theme);
        let rule = || Line::styled("-".repeat(usize::from(inner.width)), dim);
        let new = self.current_provider().map_or(0, |p| p.new);
        let mut header = self.header_text();
        if new > 0 {
            header.push_str("  ");
            header.push_str(&new_count(new));
        }
        put_lines(
            buf,
            inner,
            &[
                Line::from(header),
                Line::from(self.search_text()),
                rule(),
                Self::column_line(inner.width, theme),
            ],
        );

        let mut bottom = Vec::new();
        // Niedrige Fenster lassen Einzelheiten und Legende weg.
        if inner.height >= 18 {
            bottom.push(rule());
            match self.current_model() {
                Some(model) => {
                    let output = model.max_tokens.map_or_else(|| "?".to_owned(), size_text);
                    bottom.push(Line::from(sanitize_inline(&format!(
                        "{}  {}: {}  {}: {output}",
                        model.name.as_deref().unwrap_or(&model.target.id),
                        tr("pickers.model_admin_alias", "Alias"),
                        alias_text(model),
                        tr("pickers.model_admin_output", "Output"),
                    ))));
                    bottom.push(Line::styled(own_text(model), dim));
                }
                None => bottom.extend([Line::from(""), Line::from("")]),
            }
            bottom.push(rule());
            bottom.push(match self.warning() {
                Some(text) => Line::styled(text, style::warning_style(theme)),
                None => Line::styled(
                    tr(
                        "pickers.model_admin_legend",
                        "* favorite - hidden  I image R reasoning T tools  + yes x no ? unknown",
                    ),
                    dim,
                ),
            });
        } else if let Some(text) = self.warning() {
            bottom.push(Line::styled(text, style::warning_style(theme)));
        }
        for keys in [
            tr(
                "pickers.model_admin_keys_edit",
                "Space show/hide  Enter edit  n new  Del remove  t test  T test model",
            ),
            tr(
                "pickers.model_admin_keys_list",
                "f favorite  Shift+arrows order  g seen  v rule  p presets",
            ),
            tr(
                "pickers.model_admin_keys_nav",
                "Left/Right provider  / search  F5 reload  Esc back",
            ),
        ] {
            bottom.push(Line::styled(keys, dim));
        }

        let below = u16::try_from(bottom.len()).unwrap_or(u16::MAX);
        let height = inner.height.saturating_sub(below.saturating_add(4));
        self.page.set(usize::from(height));
        put_lines(
            buf,
            rows(inner, 4, height),
            &self.list_lines(inner.width, usize::from(height), theme),
        );
        put_lines(
            buf,
            rows(inner, inner.height.saturating_sub(below), below),
            &bottom,
        );
    }

    fn render_wide(&self, inner: Rect, buf: &mut Buffer, theme: Theme) {
        let dim = style::dim_style(theme);
        let list_width = inner
            .width
            .saturating_sub(PROVIDER_WIDTH + DETAIL_WIDTH + 2);
        let body = inner.height.saturating_sub(3);
        let left = Rect::new(inner.x, inner.y, PROVIDER_WIDTH, body);
        let list = Rect::new(left.right() + 1, inner.y, list_width, body);
        let detail = Rect::new(list.right() + 1, inner.y, DETAIL_WIDTH, body);
        for y in inner.y..inner.y.saturating_add(body) {
            for x in [left.right(), list.right()] {
                put_lines(buf, Rect::new(x, y, 1, 1), &[Line::styled("|", dim)]);
            }
        }

        let provider = self.current_provider();
        let mut search = self.search_text();
        if let Some(provider) = provider {
            search.push_str("   ");
            search.push_str(&rule_text(provider));
            if provider.new > 0 {
                search.push_str("  ");
                search.push_str(&new_count(provider.new));
            }
        }
        let dashes = |width: u16| Line::styled("-".repeat(usize::from(width)), dim);
        put_lines(
            buf,
            left,
            &[
                Line::from(tr("pickers.model_admin_providers", "Provider")),
                dashes(left.width),
            ],
        );
        put_lines(
            buf,
            list,
            &[Line::from(search), Self::column_line(list.width, theme)],
        );
        let title = self.current_model().map_or_else(String::new, |model| {
            sanitize_inline(&format!("{}/{}", model.target.provider, model.target.id))
        });
        let title = fit(&title, usize::from(DETAIL_WIDTH));
        put_lines(buf, detail, &[Line::from(title), dashes(detail.width)]);

        let height = body.saturating_sub(2);
        self.page.set(usize::from(height));
        put_lines(
            buf,
            rows(left, 2, height),
            &self.provider_lines(usize::from(height), theme),
        );
        put_lines(
            buf,
            rows(list, 2, height),
            &self.list_lines(list.width, usize::from(height), theme),
        );
        put_lines(buf, rows(detail, 2, height), &self.detail_lines(theme));

        let first = Line::styled(
            tr(
                "pickers.model_admin_keys_wide",
                "Tab column  Space show/hide  Enter edit  n new  Del remove  t test  p presets  / search  Esc back",
            ),
            dim,
        );
        let second = match self.warning() {
            Some(text) => Line::styled(text, style::warning_style(theme)),
            None => Line::styled(
                tr(
                    "pickers.model_admin_keys_wide_more",
                    "f favorite  Shift+arrows order  g seen  v rule  T test model  F5 reload",
                ),
                dim,
            ),
        };
        put_lines(
            buf,
            rows(inner, body, 3),
            &[dashes(inner.width), first, second],
        );
    }
}

impl OverlayView for ModelAdminView {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: Theme) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(style::border_color(theme)))
            .title(tr("pickers.model_admin_title", "Manage models"));
        let inner = block.inner(area);
        Widget::render(block, area, buf);
        let wide = area.width >= WIDE_WIDTH;
        self.wide.set(wide);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if let Some(target) = &self.uses_of {
            self.render_uses(inner, buf, theme, target);
        } else if wide {
            self.render_wide(inner, buf, theme);
        } else {
            self.render_narrow(inner, buf, theme);
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        match self.handle_key(key) {
            ModelAdminAction::Stay => OverlayOutcome::Stay,
            ModelAdminAction::Close => OverlayOutcome::Close,
            action => {
                self.pending = Some(action);
                OverlayOutcome::Stay
            }
        }
    }

    fn apply_error(&mut self, text: &str) {
        self.set_notice(text);
    }
}

/// Änderung, die nach der Vorschau ohne Rückfrage gelten darf.
fn direct(change: ModelChange) -> ModelAdminAction {
    ModelAdminAction::Change {
        change,
        direct: true,
    }
}

/// Änderung, deren Vorschau bestätigt werden muss.
fn preview(change: ModelChange) -> ModelAdminAction {
    ModelAdminAction::Change {
        change,
        direct: false,
    }
}

/// Zeilen `from..from + height` von `area`, auf `area` begrenzt.
fn rows(area: Rect, from: u16, height: u16) -> Rect {
    let from = from.min(area.height);
    Rect::new(
        area.x,
        area.y.saturating_add(from),
        area.width,
        height.min(area.height - from),
    )
}

/// Zeichnet je eine Zeile; was nicht passt, entfällt.
fn put_lines(buf: &mut Buffer, area: Rect, lines: &[Line<'_>]) {
    for (y, line) in (area.top()..area.bottom()).zip(lines) {
        let row = Rect::new(area.x, y, area.width, 1);
        Widget::render(line.clone(), row, buf);
    }
}

/// Bereinigt und kürzt (mit `…`) oder füllt `text` auf genau `width` Spalten.
fn fit(text: &str, width: usize) -> String {
    let clean = sanitize_inline(text);
    let count = UnicodeWidthStr::width(clean.as_str());
    if count <= width {
        return format!("{clean}{}", " ".repeat(width - count));
    }
    let mut short = String::new();
    let mut used = 0;
    for grapheme in clean.graphemes(true) {
        let cells = UnicodeWidthStr::width(grapheme);
        if used + cells > width.saturating_sub(1) {
            break;
        }
        short.push_str(grapheme);
        used += cells;
    }
    if width > 0 {
        short.push('…');
        used += 1;
    }
    short.push_str(&" ".repeat(width - used.min(width)));
    short
}

/// Breite der ID-Spalte in einer `width` Spalten breiten Liste.
fn name_width(width: u16) -> usize {
    usize::from(width).saturating_sub(25).clamp(8, 30)
}

fn size_text(value: u64) -> String {
    if value >= 1_000_000 && value % 1_000_000 == 0 {
        format!("{}M", value / 1_000_000)
    } else if value >= 1_000 {
        format!("{}k", value / 1_000)
    } else {
        value.to_string()
    }
}

/// Fähigkeit als Zeichen; unbekannt ist nie „nein“.
fn sign(value: Option<bool>) -> char {
    match value {
        Some(true) => '+',
        Some(false) => 'x',
        None => '?',
    }
}

fn word(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => tr("pickers.model_admin_yes", "yes"),
        Some(false) => tr("pickers.model_admin_no", "no"),
        None => tr("pickers.model_admin_unknown", "unknown"),
    }
}

fn lifecycle_word(lifecycle: &str) -> &'static str {
    match lifecycle {
        "active" => tr("pickers.model_admin_current", "current"),
        "deprecated" => tr("pickers.model_admin_deprecated", "deprecated"),
        "retirement_window" => tr("pickers.model_admin_retiring", "retiring"),
        "retired" => tr("pickers.model_admin_retired", "retired"),
        _ => tr("pickers.model_admin_unknown", "unknown"),
    }
}

/// Vermerke einer Zeile in Worten.
fn note(model: &ModelView) -> String {
    let mut parts: Vec<String> = Vec::new();
    if matches!(
        model.lifecycle,
        "deprecated" | "retirement_window" | "retired"
    ) {
        parts.push(lifecycle_word(model.lifecycle).to_owned());
    }
    if model.new {
        parts.push(tr("pickers.model_admin_new", "new").to_owned());
    }
    if !model.visible() {
        parts.push(tr("pickers.model_admin_hidden", "hidden").to_owned());
    }
    if model.active {
        parts.push(tr("pickers.model_admin_active", "active").to_owned());
    }
    if model.test_model {
        parts.push(tr("pickers.model_admin_test_model", "test model").to_owned());
    }
    if let Some(usage) = model.stored_uses.first() {
        parts.push(tr_args(
            "pickers.model_admin_used",
            "used: {name}",
            &[("name", &sanitize_inline(usage.usage.name()))],
        ));
    }
    parts.join(", ")
}

fn alias_text(model: &ModelView) -> String {
    if model.aliases.is_empty() {
        "—".to_owned()
    } else {
        sanitize_inline(&model.aliases.join(", "))
    }
}

/// Selbst festgelegte Felder eines Modells.
fn own_text(model: &ModelView) -> String {
    if model.own_fields.is_empty() {
        return String::new();
    }
    let names: Vec<&str> = model
        .own_fields
        .iter()
        .map(|field| {
            use harw_config::ModelField;
            match field {
                ModelField::Name => tr("pickers.model_admin_name", "Name"),
                ModelField::Aliases => tr("pickers.model_admin_alias", "Alias"),
                ModelField::ContextWindow => tr("pickers.model_admin_context", "Context"),
                ModelField::MaxTokens => tr("pickers.model_admin_output", "Output"),
                ModelField::ImageInput => tr("pickers.model_admin_image", "Image"),
                ModelField::ToolCalling => tr("pickers.model_admin_tools", "Tools"),
                ModelField::Reasoning => tr("pickers.model_admin_thinking", "Thinking"),
                ModelField::DefaultReasoningEffort => tr("pickers.model_admin_effort", "Effort"),
            }
        })
        .collect();
    tr_args(
        "pickers.model_admin_own_values",
        "Own values: {fields}",
        &[("fields", &names.join(", "))],
    )
}

fn group_label(group: Group) -> &'static str {
    match group {
        Group::Ready => tr("pickers.model_admin_logged_in", "logged in"),
        Group::NotLoggedIn => tr("pickers.model_admin_not_logged_in", "Not logged in"),
        Group::Disabled => tr("pickers.model_admin_disabled", "Switched off"),
    }
}

fn rule_text(provider: &ProviderView) -> String {
    let count = provider.rule_models.len().to_string();
    match provider.rule {
        ModelVisibility::All => tr("pickers.model_admin_rule_all", "Rule: all").to_owned(),
        ModelVisibility::Only => tr_args(
            "pickers.model_admin_rule_only",
            "Rule: only {count}",
            &[("count", &count)],
        ),
        ModelVisibility::Except => tr_args(
            "pickers.model_admin_rule_except",
            "Rule: all except {count}",
            &[("count", &count)],
        ),
    }
}

fn new_count(count: usize) -> String {
    tr_args(
        "pickers.model_admin_new_count",
        "{count} new",
        &[("count", &count.to_string())],
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use harw_config::{ModelRole, ModelUsage, ModelUse};
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::test_support::display_buffer_text;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn model(provider: &str, id: &str) -> ModelView {
        ModelView {
            target: ModelRef::new(provider, id),
            name: None,
            aliases: Vec::new(),
            context_window: None,
            max_tokens: None,
            image_input: None,
            reasoning: Some(true),
            tool_calling: Some(false),
            own_fields: BTreeSet::new(),
            stored_uses: Vec::new(),
            implied_uses: Vec::new(),
            lifecycle: "unknown",
            files: Vec::new(),
            favorite: false,
            new: false,
            test_model: false,
            active: false,
            hidden_by_rule: false,
            visible_because_used: false,
        }
    }

    fn provider(name: &str, models: Vec<ModelView>) -> ProviderView {
        ProviderView {
            name: name.to_owned(),
            enabled: true,
            logged_in: true,
            rule: ModelVisibility::All,
            rule_models: Vec::new(),
            total: models.len(),
            visible: models.len(),
            new: 0,
            models,
        }
    }

    fn view(providers: Vec<ProviderView>) -> ModelAdminView {
        ModelAdminView::new(ModelsView {
            providers,
            unreadable: Vec::new(),
        })
    }

    fn draw(view: &ModelAdminView, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| view.render(frame.area(), frame.buffer_mut(), Theme::Dark))
            .expect("draw");
        display_buffer_text(terminal.backend().buffer())
    }

    const LONG: &str = "vendor/an-extremely-long-model-identifier-2025-09-29-preview-thinking";

    #[test]
    fn long_ids_fit_both_layouts() {
        let view = view(vec![provider("alpha", vec![model("alpha", LONG)])]);
        let narrow = draw(&view, 80, 24);
        assert!(narrow.contains("Manage models"));
        assert!(narrow.contains("vendor/an-extremely-long-mode…"));
        assert!(narrow.contains("?++") || narrow.contains("?+x"));
        assert!(narrow.contains("Esc back"));
        let wide = draw(&view, 120, 30);
        assert!(wide.contains("alpha"));
        assert!(wide.contains('…'));
        assert!(wide.contains("unknown"));
        assert_eq!(UnicodeWidthStr::width(fit("日本語日本語", 6).as_str()), 6);
    }

    #[test]
    fn search_takes_letters_as_text_and_esc_clears_first() {
        let mut view = view(vec![provider(
            "alpha",
            vec![model("alpha", "one"), model("alpha", "fnq")],
        )]);
        view.handle_key(key(KeyCode::Char('/')));
        for c in "fnq".chars() {
            assert_eq!(
                view.handle_key(key(KeyCode::Char(c))),
                ModelAdminAction::Stay
            );
        }
        assert_eq!(view.query, "fnq");
        assert_eq!(view.shown().len(), 1);
        assert_eq!(view.handle_key(key(KeyCode::Esc)), ModelAdminAction::Stay);
        assert!(view.query.is_empty());
        assert_eq!(view.handle_key(key(KeyCode::Esc)), ModelAdminAction::Close);
    }

    #[test]
    fn same_id_at_two_providers_names_the_selected_one() {
        let mut view = view(vec![
            provider("alpha", vec![model("alpha", "same")]),
            provider("beta", vec![model("beta", "same")]),
        ]);
        view.handle_key(key(KeyCode::Right));
        assert_eq!(
            view.handle_key(key(KeyCode::Char('f'))),
            direct(ModelChange::Favorite {
                target: ModelRef::new("beta", "same"),
                on: true,
            })
        );
        assert_eq!(
            view.handle_key(key(KeyCode::Delete)),
            preview(ModelChange::Remove {
                target: ModelRef::new("beta", "same"),
                replacement: None,
            })
        );
    }

    #[test]
    fn used_model_shows_uses_and_yields_no_removal() {
        let mut used = model("alpha", "used");
        used.stored_uses.push(ModelUsage {
            usage: ModelUse::Role(ModelRole::Orchestrator),
            place: "internal_models.orchestrator".to_owned(),
            layer: None,
            implied: false,
            targets: BTreeSet::from([ModelRef::new("alpha", "used")]),
            providers: BTreeSet::from(["alpha".to_owned()]),
        });
        let mut view = view(vec![provider("alpha", vec![used])]);
        assert_eq!(
            view.handle_key(key(KeyCode::Delete)),
            ModelAdminAction::Stay
        );
        let text = draw(&view, 80, 24);
        assert!(text.contains("not removable"));
        assert!(text.contains("internal_models.orchestrator"));
        assert_eq!(
            view.handle_key(key(KeyCode::Delete)),
            ModelAdminAction::Stay
        );
        assert_eq!(view.handle_key(key(KeyCode::Esc)), ModelAdminAction::Stay);
        assert!(view.uses_of.is_none());
    }

    #[test]
    fn scrolling_keeps_the_selection_visible() {
        let models = (0..60)
            .map(|index| model("alpha", &format!("model-{index:02}")))
            .collect();
        let mut view = view(vec![provider("alpha", models)]);
        for width in [80, 120] {
            view.handle_key(key(KeyCode::Home));
            draw(&view, width, 24);
            view.handle_key(key(KeyCode::PageDown));
            view.handle_key(key(KeyCode::PageDown));
            view.handle_key(key(KeyCode::Down));
            let selected = view.current_model().expect("model").target.id.clone();
            assert!(draw(&view, width, 24).contains(&format!(">    {selected}")));
            view.handle_key(key(KeyCode::End));
            assert!(draw(&view, width, 24).contains("> "));
            assert!(draw(&view, width, 24).contains("model-59"));
        }
    }

    #[test]
    fn empty_data_and_empty_provider_do_not_panic() {
        for providers in [Vec::new(), vec![provider("alpha", Vec::new())]] {
            let mut view = view(providers);
            for code in [
                KeyCode::Down,
                KeyCode::PageDown,
                KeyCode::End,
                KeyCode::Right,
                KeyCode::Left,
                KeyCode::Delete,
                KeyCode::Enter,
                KeyCode::Char(' '),
                KeyCode::Char('f'),
                KeyCode::Char('v'),
                KeyCode::Char('g'),
            ] {
                assert_eq!(view.handle_key(key(code)), ModelAdminAction::Stay);
            }
            for (width, height) in [(80, 24), (120, 30), (10, 3), (1, 1)] {
                draw(&view, width, height);
            }
        }
    }
}

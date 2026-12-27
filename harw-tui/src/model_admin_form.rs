//! Formular, um ein Modell von Hand anzulegen oder zu bearbeiten.
//!
//! # Verantwortung
//! [`ModelForm`] hält nur die Eingaben und baut daraus eine
//! [`ModelChange::Add`] oder [`ModelChange::Edit`]. Es schreibt keine Datei
//! und führt keine Operation aus. Geprüft werden hier nur Dinge, die direkt am
//! Feld auffallen (Zahlen, leere oder doppelte Aliase, fehlende ID); die
//! verbindliche Prüfung bleibt bei `harw-ops`.
//!
//! # Regeln
//! - Ein unverändertes Feld wird nicht abgeschickt.
//! - Ein geleertes Feld und „automatisch“ setzen den eigenen Wert zurück.
//! - Buchstaben sind immer Text, nie Befehle.
//!
//! # Herkunft
//! [`ModelView`] nennt nur die eigenen Felder. Bei allen anderen lässt sich
//! „Anbieter“ und „Katalog“ nicht immer trennen. Die Denkstufe nennt die Sicht
//! gar nicht; ein eigener Wert bleibt deshalb „unverändert“, bis man ihn
//! ändert.

// Die Ansicht, die das Formular öffnet, entsteht getrennt.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use harw_config::{ModelField, ModelRef};
use harw_ops::model_admin::{ModelChange, ModelView, OwnValues};
use harw_types::ReasoningEffort;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Widget},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::dialog_frame::{BodyScroll, DialogContent, PinnedRow, render_dialog, wrapped_rows};
use crate::i18n::{tr, tr_args};
use crate::input_editor::InputEditor;
use crate::sanitize::sanitize_inline;
use crate::style;

const EFFORTS: [ReasoningEffort; 6] = [
    ReasoningEffort::Minimal,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::Xhigh,
    ReasoningEffort::Max,
];

/// Ergebnis eines Tastendrucks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ModelFormAction {
    /// Das Formular bleibt offen.
    Continue,
    /// Schließen ohne Änderung.
    Cancel,
    /// Die Eingaben sind gültig; der Aufrufer plant und bestätigt sie.
    Submit(ModelChange),
}

/// Ein Feld, in Anzeigereihenfolge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Id,
    Name,
    Aliases,
    Context,
    Output,
    Image,
    Tools,
    Reasoning,
    Effort,
}

impl Field {
    fn model_field(self) -> Option<ModelField> {
        match self {
            Self::Id => None,
            Self::Name => Some(ModelField::Name),
            Self::Aliases => Some(ModelField::Aliases),
            Self::Context => Some(ModelField::ContextWindow),
            Self::Output => Some(ModelField::MaxTokens),
            Self::Image => Some(ModelField::ImageInput),
            Self::Tools => Some(ModelField::ToolCalling),
            Self::Reasoning => Some(ModelField::Reasoning),
            Self::Effort => Some(ModelField::DefaultReasoningEffort),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Id => tr("model_admin_form.id", "Model ID"),
            Self::Name => tr("model_admin_form.name", "Name"),
            Self::Aliases => tr("model_admin_form.aliases", "Aliases"),
            Self::Context => tr("model_admin_form.context", "Context window"),
            Self::Output => tr("model_admin_form.output", "Output limit"),
            Self::Image => tr("model_admin_form.image", "Image"),
            Self::Tools => tr("model_admin_form.tools", "Tools"),
            Self::Reasoning => tr("model_admin_form.reasoning", "Reasoning"),
            Self::Effort => tr("model_admin_form.effort", "Effort"),
        }
    }
}

/// Woher der angezeigte Wert stammt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Own,
    Provider,
    Catalog,
    /// Ohne eigenen Wert, aber mit Modelldatei: die Sicht trennt nicht.
    ProviderOrCatalog,
    Unknown,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::Own => tr("model_admin_form.source_own", "own value"),
            Self::Provider => tr("model_admin_form.source_provider", "provider"),
            Self::Catalog => tr("model_admin_form.source_catalog", "catalog"),
            Self::ProviderOrCatalog => {
                tr("model_admin_form.source_reported", "provider or catalog")
            }
            Self::Unknown => tr("model_admin_form.source_unknown", "unknown"),
        }
    }
}

/// Ein Textfeld mit seinem Stand beim Öffnen.
#[derive(Debug)]
struct TextField {
    editor: InputEditor,
    initial: String,
}

impl TextField {
    fn new(value: &str) -> Self {
        let initial = sanitize_inline(value);
        let mut editor = InputEditor::new();
        editor.insert_str(&initial);
        Self { editor, initial }
    }

    /// Der neue Text; `None`, wenn sich nichts geändert hat.
    fn changed(&self) -> Option<&str> {
        let text = self.editor.text().trim();
        (text != self.initial.trim()).then_some(text)
    }
}

/// Ja, nein oder automatisch (`None`).
#[derive(Debug, Clone, Copy)]
struct Toggle {
    value: Option<bool>,
    initial: Option<bool>,
    /// Wirksamer Wert beim Öffnen; `None` heißt unbekannt.
    current: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effort {
    /// Den eigenen Wert lassen, den die Sicht nicht nennt.
    Keep,
    Automatic,
    Level(ReasoningEffort),
}

/// Zustand des Formulars.
#[derive(Debug)]
pub(crate) struct ModelForm {
    provider: String,
    /// `None`: ein neues Modell.
    target: Option<ModelRef>,
    sources: BTreeMap<Field, Source>,
    id: TextField,
    name: TextField,
    aliases: TextField,
    context: TextField,
    output: TextField,
    image: Toggle,
    tools: Toggle,
    reasoning: Toggle,
    effort: Effort,
    effort_initial: Effort,
    focus: Field,
    errors: BTreeMap<Field, String>,
    /// „Nichts geändert“, bis zur nächsten Taste.
    unchanged: bool,
    scroll: BodyScroll,
}

impl ModelForm {
    /// Ohne `model` legt das Formular ein neues Modell bei `provider` an,
    /// sonst bearbeitet es genau das genannte.
    #[must_use]
    pub(crate) fn new(provider: &str, model: Option<&ModelView>) -> Self {
        let own = |field: ModelField| model.is_some_and(|model| model.own_fields.contains(&field));
        let toggle = |field: ModelField, current: Option<bool>| {
            let value = if own(field) { current } else { None };
            Toggle {
                value,
                initial: value,
                current,
            }
        };
        let number = |value: Option<u64>| {
            TextField::new(&value.map(|value| value.to_string()).unwrap_or_default())
        };
        let effort = if own(ModelField::DefaultReasoningEffort) {
            Effort::Keep
        } else {
            Effort::Automatic
        };
        Self {
            provider: model.map_or_else(|| provider.to_owned(), |m| m.target.provider.clone()),
            target: model.map(|model| model.target.clone()),
            sources: model.map(sources).unwrap_or_default(),
            id: TextField::new(""),
            name: TextField::new(model.and_then(|m| m.name.as_deref()).unwrap_or("")),
            aliases: TextField::new(&model.map(|m| m.aliases.join(", ")).unwrap_or_default()),
            context: number(model.and_then(|m| m.context_window)),
            output: number(model.and_then(|m| m.max_tokens)),
            image: toggle(ModelField::ImageInput, model.and_then(|m| m.image_input)),
            tools: toggle(ModelField::ToolCalling, model.and_then(|m| m.tool_calling)),
            reasoning: toggle(ModelField::Reasoning, model.and_then(|m| m.reasoning)),
            effort,
            effort_initial: effort,
            focus: if model.is_some() {
                Field::Name
            } else {
                Field::Id
            },
            errors: BTreeMap::new(),
            unchanged: false,
            scroll: BodyScroll::default(),
        }
    }

    fn fields(&self) -> &'static [Field] {
        const ALL: [Field; 9] = [
            Field::Id,
            Field::Name,
            Field::Aliases,
            Field::Context,
            Field::Output,
            Field::Image,
            Field::Tools,
            Field::Reasoning,
            Field::Effort,
        ];
        if self.target.is_some() {
            &ALL[1..]
        } else {
            &ALL
        }
    }

    fn text_field(&self, field: Field) -> Option<&TextField> {
        match field {
            Field::Id => Some(&self.id),
            Field::Name => Some(&self.name),
            Field::Aliases => Some(&self.aliases),
            Field::Context => Some(&self.context),
            Field::Output => Some(&self.output),
            Field::Image | Field::Tools | Field::Reasoning | Field::Effort => None,
        }
    }

    fn text_field_mut(&mut self, field: Field) -> Option<&mut TextField> {
        match field {
            Field::Id => Some(&mut self.id),
            Field::Name => Some(&mut self.name),
            Field::Aliases => Some(&mut self.aliases),
            Field::Context => Some(&mut self.context),
            Field::Output => Some(&mut self.output),
            Field::Image | Field::Tools | Field::Reasoning | Field::Effort => None,
        }
    }

    fn move_focus(&mut self, down: bool) {
        let fields = self.fields();
        let index = fields
            .iter()
            .position(|field| *field == self.focus)
            .unwrap_or(0);
        let next = if down {
            (index + 1).min(fields.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        self.focus = fields[next];
    }

    fn cycle(&mut self, forward: bool) {
        let toggle = match self.focus {
            Field::Image => &mut self.image,
            Field::Tools => &mut self.tools,
            Field::Reasoning => &mut self.reasoning,
            Field::Effort => {
                let mut choices = Vec::with_capacity(EFFORTS.len() + 2);
                if self.effort_initial == Effort::Keep {
                    choices.push(Effort::Keep);
                }
                choices.push(Effort::Automatic);
                choices.extend(EFFORTS.map(Effort::Level));
                let index = choices
                    .iter()
                    .position(|choice| *choice == self.effort)
                    .unwrap_or(0);
                let step = if forward { 1 } else { choices.len() - 1 };
                self.effort = choices[(index + step) % choices.len()];
                return;
            }
            Field::Id | Field::Name | Field::Aliases | Field::Context | Field::Output => return,
        };
        toggle.value = match (toggle.value, forward) {
            (None, true) | (Some(false), false) => Some(true),
            (Some(true), true) | (None, false) => Some(false),
            (Some(false), true) | (Some(true), false) => None,
        };
    }

    /// Eingefügter Text; Steuerzeichen fallen weg.
    pub(crate) fn handle_paste(&mut self, text: &str) {
        let focus = self.focus;
        if let Some(field) = self.text_field_mut(focus) {
            let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
            field.editor.insert_str(&clean);
            self.errors.remove(&focus);
            self.unchanged = false;
        }
    }

    /// Verarbeitet einen Tastendruck.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ModelFormAction {
        if key.kind == KeyEventKind::Release {
            return ModelFormAction::Continue;
        }
        self.unchanged = false;
        // Strg+Alt ist AltGr und damit Text.
        let command = key.modifiers.contains(KeyModifiers::CONTROL)
            != key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => return ModelFormAction::Cancel,
            KeyCode::Enter => return self.submit(),
            KeyCode::Up | KeyCode::BackTab => self.move_focus(false),
            KeyCode::Down | KeyCode::Tab => self.move_focus(true),
            code => {
                let focus = self.focus;
                let Some(field) = self.text_field_mut(focus) else {
                    match code {
                        KeyCode::Left => self.cycle(false),
                        KeyCode::Right | KeyCode::Char(' ') => self.cycle(true),
                        _ => {}
                    }
                    return ModelFormAction::Continue;
                };
                let edited = match code {
                    KeyCode::Char(ch) if !command && !ch.is_control() => {
                        field.editor.insert_char(ch);
                        true
                    }
                    KeyCode::Backspace => {
                        field.editor.backspace();
                        true
                    }
                    KeyCode::Delete => {
                        field.editor.delete();
                        true
                    }
                    KeyCode::Left => {
                        field.editor.move_left();
                        false
                    }
                    KeyCode::Right => {
                        field.editor.move_right();
                        false
                    }
                    KeyCode::Home => {
                        field.editor.move_home();
                        false
                    }
                    KeyCode::End => {
                        field.editor.move_end();
                        false
                    }
                    _ => false,
                };
                if edited {
                    self.errors.remove(&focus);
                }
            }
        }
        ModelFormAction::Continue
    }

    fn submit(&mut self) -> ModelFormAction {
        let mut errors = BTreeMap::new();
        let mut values = OwnValues::default();
        let mut reset = BTreeSet::new();

        if let Some(name) = self.name.changed() {
            if name.is_empty() {
                reset.insert(ModelField::Name);
            } else {
                values.name = Some(name.to_owned());
            }
        }
        if let Some(text) = self.aliases.changed() {
            if text.is_empty() {
                reset.insert(ModelField::Aliases);
            } else {
                match parse_aliases(text) {
                    Ok(aliases) => values.aliases = Some(aliases),
                    Err(message) => {
                        errors.insert(Field::Aliases, message);
                    }
                }
            }
        }
        for (field, input, model_field, value) in [
            (
                Field::Context,
                &self.context,
                ModelField::ContextWindow,
                &mut values.context_window,
            ),
            (
                Field::Output,
                &self.output,
                ModelField::MaxTokens,
                &mut values.max_tokens,
            ),
        ] {
            let Some(text) = input.changed() else {
                continue;
            };
            if text.is_empty() {
                reset.insert(model_field);
            } else if let Some(number) = parse_number(text) {
                *value = Some(number);
            } else {
                errors.insert(
                    field,
                    tr(
                        "model_admin_form.error_number",
                        "Enter a whole number above 0, or leave empty",
                    )
                    .to_owned(),
                );
            }
        }
        for (toggle, model_field, value) in [
            (self.image, ModelField::ImageInput, &mut values.image_input),
            (
                self.tools,
                ModelField::ToolCalling,
                &mut values.tool_calling,
            ),
            (self.reasoning, ModelField::Reasoning, &mut values.reasoning),
        ] {
            if toggle.value == toggle.initial {
                continue;
            }
            match toggle.value {
                Some(chosen) => *value = Some(chosen),
                None => {
                    reset.insert(model_field);
                }
            }
        }
        if self.effort != self.effort_initial {
            match self.effort {
                Effort::Level(level) => values.default_reasoning_effort = Some(level),
                Effort::Automatic => {
                    reset.insert(ModelField::DefaultReasoningEffort);
                }
                Effort::Keep => {}
            }
        }

        let id = self.id.editor.text().trim().to_owned();
        if self.target.is_none() && id.is_empty() {
            errors.insert(
                Field::Id,
                tr("model_admin_form.error_id", "A model ID is required").to_owned(),
            );
        }

        self.errors = errors;
        if let Some(first) = self.errors.keys().next() {
            self.focus = *first;
            return ModelFormAction::Continue;
        }
        match &self.target {
            // Ein neues Modell hat nichts zurückzusetzen.
            None => ModelFormAction::Submit(ModelChange::Add {
                target: ModelRef::new(self.provider.as_str(), id),
                values,
            }),
            Some(_) if values == OwnValues::default() && reset.is_empty() => {
                self.unchanged = true;
                ModelFormAction::Continue
            }
            Some(target) => ModelFormAction::Submit(ModelChange::Edit {
                target: target.clone(),
                values,
                reset,
            }),
        }
    }

    /// Die Zeile eines Feldes; `cursor` begrenzt sie für die Scroll-Rechnung.
    fn field_line(&self, field: Field, label_width: usize, theme: style::Theme) -> Line<'static> {
        let focused = field == self.focus;
        let label = field.label();
        let pad = " ".repeat(label_width.saturating_sub(UnicodeWidthStr::width(label)));
        let marker = if focused { "❯ " } else { "  " };
        let label_style = if focused {
            style::selected_style(theme)
        } else {
            Style::default()
        };
        let mut spans = vec![Span::styled(format!("{marker}{label}:{pad} "), label_style)];
        if let Some(input) = self.text_field(field) {
            let text = input.editor.text();
            if focused {
                let (before, at, after) = split_at_cursor(&input.editor);
                let at = if at.is_empty() {
                    " ".to_owned()
                } else {
                    sanitize_inline(at)
                };
                spans.push(Span::raw(sanitize_inline(before)));
                spans.push(Span::styled(
                    at,
                    Style::default().add_modifier(Modifier::REVERSED),
                ));
                spans.push(Span::raw(sanitize_inline(after)));
            } else {
                spans.push(Span::raw(sanitize_inline(text)));
            }
        } else {
            let value = self.choice_text(field);
            spans.push(Span::raw(if focused {
                format!("< {value} >")
            } else {
                value
            }));
        }
        if let Some(source) = self.sources.get(&field) {
            spans.push(Span::styled(
                format!("  [{}]", source.label()),
                style::dim_style(theme),
            ));
        }
        Line::from(spans)
    }

    fn choice_text(&self, field: Field) -> String {
        let toggle = match field {
            Field::Image => self.image,
            Field::Tools => self.tools,
            Field::Reasoning => self.reasoning,
            _ => {
                return match self.effort {
                    Effort::Keep => tr("model_admin_form.keep", "unchanged").to_owned(),
                    Effort::Automatic => tr("model_admin_form.automatic", "automatic").to_owned(),
                    Effort::Level(level) => level.to_string(),
                };
            }
        };
        match (toggle.value, toggle.current) {
            (Some(value), _) => yes_no(value).to_owned(),
            // Der wirksame Wert unter „automatisch“; nach einem eigenen Wert
            // ist er erst nach dem Speichern bekannt.
            (None, Some(current)) if toggle.initial.is_none() => format!(
                "{} ({})",
                tr("model_admin_form.automatic", "automatic"),
                yes_no(current)
            ),
            (None, _) => tr("model_admin_form.automatic", "automatic").to_owned(),
        }
    }

    /// Zeichnet das Formular; das gewählte Feld bleibt sichtbar.
    pub(crate) fn render(&self, area: Rect, buf: &mut Buffer, theme: style::Theme) {
        let area = area.intersection(buf.area);
        if area.width == 0 || area.height == 0 {
            return;
        }
        let title = if self.target.is_some() {
            tr("model_admin_form.title_edit", "Edit model")
        } else {
            tr("model_admin_form.title_add", "Add model")
        };
        let label_width = self
            .fields()
            .iter()
            .map(|field| UnicodeWidthStr::width(field.label()))
            .max()
            .unwrap_or(0);

        let provider = sanitize_inline(&self.provider);
        let head = match &self.target {
            Some(target) => format!("{provider}/{}", sanitize_inline(&target.id)),
            None => provider,
        };
        let mut body = vec![Line::styled(head, style::dim_style(theme))];
        // Zeilenbereich (in `body`) des gewählten Feldes samt Meldung.
        let mut focused = (0, body.len());
        for &field in self.fields() {
            let start = body.len();
            body.push(self.field_line(field, label_width, theme));
            if let Some(message) = self.errors.get(&field) {
                body.push(Line::styled(
                    format!("    ! {message}"),
                    style::error_style(theme),
                ));
            }
            if field == self.focus {
                focused = (start, body.len());
            }
        }

        let mut pinned = Vec::new();
        if self.unchanged {
            pinned.push(PinnedRow::content(tr(
                "model_admin_form.unchanged",
                "Nothing changed",
            )));
        }
        // Als Polsterung entfällt der Hinweis bei Platzmangel zuerst.
        pinned.push(PinnedRow {
            line: Line::styled(
                tr(
                    "model_admin_form.hint",
                    "Tab/↑↓ field · ←→/Space choose · Enter save · Esc cancel",
                ),
                style::dim_style(theme),
            ),
            padding: true,
        });
        let content = DialogContent { body, pinned };

        let draw = |buf: &mut Buffer| {
            Clear.render(area, buf);
            render_dialog(
                Block::default().borders(Borders::ALL).title(title),
                area,
                buf,
                &content,
                &self.scroll,
                style::dim_style(theme),
            )
        };
        let view = draw(buf);
        let height = usize::from(view.height);
        if height == 0 || view.width == 0 {
            return;
        }
        let start = wrapped_rows(&content.body[..focused.0], view.width);
        let end = wrapped_rows(&content.body[..focused.1], view.width);
        let cursor = self.text_field(self.focus).map_or(start, |input| {
            let (before, _, _) = split_at_cursor(&input.editor);
            let prefix = Line::from(format!(
                "{}{} ",
                " ".repeat(label_width + 4),
                sanitize_inline(before)
            ));
            start + wrapped_rows(&[prefix], view.width).saturating_sub(1)
        });
        let offset = self.scroll.offset();
        let mut wanted = offset.max(end.saturating_sub(height)).min(start);
        if cursor >= wanted + height {
            wanted = cursor + 1 - height;
        }
        if wanted != offset {
            if wanted > offset {
                self.scroll.scroll_down(wanted - offset);
            } else {
                self.scroll.scroll_up(offset - wanted);
            }
            draw(buf);
        }
    }
}

/// Text vor dem Cursor, das Zeichen unter ihm und der Rest.
fn split_at_cursor(editor: &InputEditor) -> (&str, &str, &str) {
    let text = editor.text();
    // Ohne Umbruch ist die Spalte die Anzeigebreite vor dem Cursor.
    let column = editor.cursor_position_raw(0).1;
    let mut width = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let next = width + UnicodeWidthStr::width(grapheme);
        if next > column {
            let (before, rest) = text.split_at(index);
            let (at, after) = rest.split_at(grapheme.len());
            return (before, at, after);
        }
        width = next;
    }
    (text, "", "")
}

fn sources(model: &ModelView) -> BTreeMap<Field, Source> {
    let reported = if model.files.is_empty() {
        Source::Catalog
    } else {
        Source::ProviderOrCatalog
    };
    [
        (Field::Name, model.name.is_some(), Source::Provider),
        (Field::Aliases, !model.aliases.is_empty(), Source::Provider),
        (Field::Context, model.context_window.is_some(), reported),
        (Field::Output, model.max_tokens.is_some(), reported),
        (Field::Image, model.image_input.is_some(), reported),
        (Field::Tools, model.tool_calling.is_some(), reported),
        (Field::Reasoning, model.reasoning.is_some(), reported),
        (Field::Effort, false, reported),
    ]
    .into_iter()
    .map(|(field, known, source)| {
        let own = field
            .model_field()
            .is_some_and(|field| model.own_fields.contains(&field));
        let source = if own {
            Source::Own
        } else if known {
            source
        } else {
            Source::Unknown
        };
        (field, source)
    })
    .collect()
}

fn yes_no(value: bool) -> &'static str {
    if value {
        tr("model_admin_form.yes", "yes")
    } else {
        tr("model_admin_form.no", "no")
    }
}

/// Eine Zahl über null, nur Ziffern.
fn parse_number(text: &str) -> Option<u64> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>()
        .ok()
        .filter(|value| *value > 0 && i64::try_from(*value).is_ok())
}

/// Durch Komma getrennte Aliase, ohne leere und doppelte.
fn parse_aliases(text: &str) -> Result<Vec<String>, String> {
    let mut aliases: Vec<String> = Vec::new();
    for alias in text.split(',').map(str::trim) {
        if alias.is_empty() {
            return Err(tr("model_admin_form.error_alias_empty", "Empty alias").to_owned());
        }
        if aliases.iter().any(|known| known == alias) {
            return Err(tr_args(
                "model_admin_form.error_alias_duplicate",
                "Duplicate alias: {alias}",
                &[("alias", &sanitize_inline(alias))],
            ));
        }
        aliases.push(alias.to_owned());
    }
    Ok(aliases)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(own: &[ModelField]) -> ModelView {
        ModelView {
            target: ModelRef::new("acme", "model-a"),
            name: Some("Model A".to_owned()),
            aliases: vec!["a".to_owned()],
            context_window: Some(200_000),
            max_tokens: None,
            image_input: Some(true),
            reasoning: None,
            tool_calling: Some(true),
            own_fields: own.iter().copied().collect(),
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

    fn press(form: &mut ModelForm, code: KeyCode) -> ModelFormAction {
        form.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(form: &mut ModelForm, text: &str) {
        for ch in text.chars() {
            press(form, KeyCode::Char(ch));
        }
    }

    fn clear(form: &mut ModelForm) {
        press(form, KeyCode::End);
        for _ in 0..40 {
            press(form, KeyCode::Backspace);
        }
    }

    fn screen(form: &ModelForm, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        form.render(area, &mut buf, style::Theme::Dark);
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn unchanged_form_submits_nothing() {
        let model = view(&[ModelField::DefaultReasoningEffort]);
        let mut form = ModelForm::new("acme", Some(&model));
        assert_eq!(press(&mut form, KeyCode::Enter), ModelFormAction::Continue);
        assert!(form.unchanged);
        assert_eq!(press(&mut form, KeyCode::Esc), ModelFormAction::Cancel);
    }

    #[test]
    fn clearing_an_own_value_resets_it() {
        let model = view(&[ModelField::Name]);
        let mut form = ModelForm::new("acme", Some(&model));
        clear(&mut form);
        assert_eq!(
            press(&mut form, KeyCode::Enter),
            ModelFormAction::Submit(ModelChange::Edit {
                target: model.target.clone(),
                values: OwnValues::default(),
                reset: BTreeSet::from([ModelField::Name]),
            })
        );
    }

    #[test]
    fn wrong_number_keeps_the_text_and_submits_nothing() {
        let mut form = ModelForm::new("acme", Some(&view(&[])));
        press(&mut form, KeyCode::Down);
        press(&mut form, KeyCode::Down);
        type_text(&mut form, "k");
        assert_eq!(press(&mut form, KeyCode::Enter), ModelFormAction::Continue);
        assert_eq!(form.context.editor.text(), "200000k");
        assert!(form.errors.contains_key(&Field::Context));
    }

    #[test]
    fn empty_and_duplicate_aliases_are_refused() {
        assert!(parse_aliases("a,,b").is_err());
        assert!(parse_aliases("a, a").is_err());
        assert_eq!(
            parse_aliases("a, b"),
            Ok(vec!["a".to_owned(), "b".to_owned()])
        );
    }

    #[test]
    fn adding_needs_an_id() {
        let mut form = ModelForm::new("acme", None);
        assert_eq!(press(&mut form, KeyCode::Enter), ModelFormAction::Continue);
        assert!(form.errors.contains_key(&Field::Id));
        type_text(&mut form, "model-b");
        assert_eq!(
            press(&mut form, KeyCode::Enter),
            ModelFormAction::Submit(ModelChange::Add {
                target: ModelRef::new("acme", "model-b"),
                values: OwnValues::default(),
            })
        );
    }

    #[test]
    fn automatic_resets_a_yes_no_value() {
        let model = view(&[ModelField::ImageInput]);
        let mut form = ModelForm::new("acme", Some(&model));
        form.focus = Field::Image;
        // ja -> nein -> automatisch
        press(&mut form, KeyCode::Right);
        press(&mut form, KeyCode::Right);
        assert_eq!(
            press(&mut form, KeyCode::Enter),
            ModelFormAction::Submit(ModelChange::Edit {
                target: model.target.clone(),
                values: OwnValues::default(),
                reset: BTreeSet::from([ModelField::ImageInput]),
            })
        );
    }

    #[test]
    fn renders_in_80x24_and_in_tiny_areas() {
        let mut form = ModelForm::new("acme", Some(&view(&[ModelField::Name])));
        let shown = screen(&form, 80, 24);
        for needle in ["Edit model", "Model A", "own value", "Effort", "Esc cancel"] {
            assert!(shown.contains(needle), "{needle}: {shown}");
        }
        form.focus = Field::Effort;
        let small = screen(&form, 60, 6);
        assert!(small.contains("Effort"), "{small}");
        for (width, height) in [(0, 0), (1, 1), (2, 2), (3, 3), (10, 4)] {
            let _ = screen(&form, width, height);
        }
    }
}

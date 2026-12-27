//! Modellverwaltung (`/models manage`) als eine [`OverlayView`].
//!
//! # Verantwortung
//! Verbindet [`ModelAdminView`] (Liste), [`ModelForm`] (Formular) und
//! [`ModelPresetsView`] (Zusammenstellungen). Jede Änderung läuft in zwei
//! Abrufen: erst die Vorschau (`/models manage <zeile>`), dann nach Anzeige
//! des ganzen Plans dieselbe Zeile mit `--confirm <prüfsumme>`. Als direkt
//! markierte Änderungen überspringen die Rückfrage, wenn die Vorschau nicht
//! blockiert ist. Ein Test fragt vorher, weil er Geld kosten kann.
//!
//! Folgeabrufe, die aus einer Antwort entstehen (Anwenden, Neuladen), holt die
//! Anwendung über [`OverlayView::take_followup`] ab.
//!
//! # Zuordnung der Antworten
//! Es läuft höchstens eine Anfrage. Eine Antwort zählt nur, wenn Art und
//! Unterbefehl (beim Anwenden auch die Prüfsumme, beim Test Anbieter und ID)
//! zu ihr passen; alles andere bestätigt nichts. Nach einem Fehler wird nie
//! erneut gesendet.
//!
//! # Nebenläufigkeit
//! Keine; der Aufrufer hält die Ansicht exklusiv.
//!
//! # Fehlertypen
//! Keine — Fehler kommen als Hinweiszeile an.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use harw_config::ModelRef;
use harw_ops::model_admin::{ModelChange, ModelsView, PresetsView, manage_line};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::Line,
    widgets::{Clear, Widget},
};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::i18n::tr;
use crate::model_admin_form::{ModelForm, ModelFormAction};
use crate::model_admin_view::{ModelAdminAction, ModelAdminView, ModelFormRequest};
use crate::model_presets_view::{ModelPresetsAction, ModelPresetsView};
use crate::overlay_view::{
    OverlayOutcome, OverlayView, content_height, is_down, is_up, plain, render_panel,
};
use crate::sanitize::sanitize_reveal_inline;
use crate::style::{self, Theme};

/// Befehl, der die Übersicht lädt.
pub(crate) const REFRESH_COMMAND: &str = "/models manage";
/// Schmaler wird ein Plan nicht als gelesen gewertet.
const MIN_REVIEW_WIDTH: usize = 20;

/// Die eine laufende Anfrage.
#[derive(Debug, Clone)]
enum Request {
    Preview {
        line: String,
        verb: String,
        direct: bool,
        from_form: bool,
        /// Das Formular wurde inzwischen verlassen.
        abandoned: bool,
    },
    Apply {
        verb: String,
        digest: String,
        from_form: bool,
    },
    Test {
        target: ModelRef,
    },
}

/// Angezeigter Plan vor dem Anwenden.
#[derive(Debug)]
struct Review {
    line: String,
    verb: String,
    from_form: bool,
    /// `None`: blockiert, nicht anwendbar.
    digest: Option<String>,
    rows: Vec<String>,
    scroll: Cell<usize>,
    /// Bis hierher wurde ab dem Anfang lückenlos gezeichnet.
    seen: Cell<usize>,
    width: Cell<usize>,
    page: Cell<usize>,
    max_scroll: Cell<usize>,
    /// Das Ende war zu sehen.
    complete: Cell<bool>,
}

impl Review {
    fn scroll_by(&self, down: bool, step: usize) {
        let scroll = self.scroll.get();
        self.scroll.set(if down {
            scroll.saturating_add(step).min(self.max_scroll.get())
        } else {
            scroll.saturating_sub(step)
        });
    }

    fn render(&self, area: Rect, buf: &mut Buffer, theme: Theme) {
        let width = usize::from(area.width.saturating_sub(2));
        if width != self.width.replace(width) {
            // Neuer Umbruch: von vorn lesen.
            self.scroll.set(0);
            self.seen.set(0);
        }
        let rows: Vec<Line<'static>> = self
            .rows
            .iter()
            .flat_map(|row| wrap(row, width))
            .map(Line::from)
            .collect();
        let height = content_height(area, false);
        let max_scroll = rows.len().saturating_sub(height);
        self.max_scroll.set(max_scroll);
        self.page.set(height.max(1));
        let scroll = self.scroll.get().min(max_scroll);
        self.scroll.set(scroll);
        let readable = width >= MIN_REVIEW_WIDTH && height > 0;
        if readable && scroll <= self.seen.get() {
            self.seen
                .set(self.seen.get().max((scroll + height).min(rows.len())));
        }
        self.complete.set(readable && self.seen.get() >= rows.len());
        let footer = if self.digest.is_none() {
            tr(
                "model_admin.screen_keys_blocked",
                "Blocked, cannot be applied · ↑↓ scroll · Esc back",
            )
        } else if self.complete.get() {
            tr(
                "model_admin.screen_keys_apply",
                "Enter apply · ↑↓ scroll · Esc back",
            )
        } else {
            tr(
                "model_admin.screen_keys_read",
                "↓/PgDn read to the end · Esc back",
            )
        };
        render_panel(
            area,
            buf,
            theme,
            tr("model_admin.screen_plan_title", "Check the change"),
            None,
            &rows,
            scroll,
            footer,
        );
    }
}

/// Die ganze Modellverwaltung.
#[derive(Debug, Default)]
pub(crate) struct ModelAdminScreen {
    list: Option<ModelAdminView>,
    form: Option<ModelForm>,
    presets: Option<ModelPresetsView>,
    /// `data["presets"]` des letzten Stands.
    presets_data: Option<Value>,
    presets_stale: bool,
    review: Option<Review>,
    ask_test: Option<ModelRef>,
    report: Option<Vec<String>>,
    report_scroll: usize,
    pending: Option<Request>,
    /// Ein Neuladen läuft. Sein Fehler wäre von dem einer Änderung nicht zu
    /// unterscheiden, darum läuft beides nie gleichzeitig.
    reloading: bool,
    followup: Option<String>,
    /// Hinweis; `true`: Fehler.
    note: Option<(bool, String)>,
}

impl ModelAdminScreen {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn error(&mut self, text: impl Into<String>) {
        self.note = Some((true, text.into()));
    }

    fn info(&mut self, text: impl Into<String>) {
        self.note = Some((false, text.into()));
    }

    fn busy(&self) -> bool {
        self.pending.is_some() || self.reloading
    }

    fn refuse_busy(&mut self) {
        self.error(tr(
            "model_admin.screen_busy",
            "A request is still running. Nothing was sent.",
        ));
    }

    fn request_change(
        &mut self,
        change: &ModelChange,
        direct: bool,
        from_form: bool,
    ) -> OverlayOutcome {
        if self.busy() {
            self.refuse_busy();
            return OverlayOutcome::Stay;
        }
        let Some(line) = manage_line(change) else {
            self.error(tr(
                "model_admin.screen_not_expressible",
                "This change cannot be written as a command. Nothing was sent.",
            ));
            return OverlayOutcome::Stay;
        };
        let verb = line.split(' ').next().unwrap_or_default().to_owned();
        let command = format!("{REFRESH_COMMAND} {line}");
        self.pending = Some(Request::Preview {
            line,
            verb,
            direct,
            from_form,
            abandoned: false,
        });
        OverlayOutcome::Fetch(command)
    }

    fn apply_overview(&mut self, data: &Value) {
        self.reloading = false;
        let Some(view) = ModelsView::from_json(data) else {
            self.error(unreadable_text());
            return;
        };
        match &mut self.list {
            Some(list) => list.set_data(view),
            None => self.list = Some(ModelAdminView::new(view)),
        }
        let presets = data.get("presets");
        self.presets_data = presets
            .filter(|value| PresetsView::from_json(value).is_some())
            .cloned();
        if self.presets_data.is_none() && presets.is_some() {
            self.error(presets_unreadable_text());
        }
        if self.presets_stale {
            self.presets_stale = false;
            if self.presets.is_some() {
                self.presets = None;
                self.open_presets();
            }
        }
    }

    fn open_presets(&mut self) {
        match self.presets_data.as_ref().and_then(PresetsView::from_json) {
            Some(view) => self.presets = Some(ModelPresetsView::from_view(view)),
            None => self.error(presets_unreadable_text()),
        }
    }

    fn apply_preview(&mut self, data: &Value, blocked: bool) {
        let Some(Request::Preview {
            line,
            verb,
            direct,
            from_form,
            abandoned,
        }) = self.pending.clone()
        else {
            return;
        };
        if data.get("change").and_then(Value::as_str) != Some(verb.as_str()) {
            return;
        }
        self.pending = None;
        if abandoned {
            return;
        }
        let Some(plan) = data.get("plan").and_then(|plan| read_plan(&line, plan)) else {
            self.error(unreadable_text());
            return;
        };
        let blocked = blocked || plan.blocked;
        if direct && !blocked {
            self.followup = Some(confirm_command(&line, &plan.digest));
            self.pending = Some(Request::Apply {
                verb,
                digest: plan.digest,
                from_form,
            });
            return;
        }
        self.ask_test = None;
        self.report = None;
        self.review = Some(Review {
            line,
            verb,
            from_form,
            digest: (!blocked).then_some(plan.digest),
            rows: plan.rows,
            scroll: Cell::new(0),
            seen: Cell::new(0),
            width: Cell::new(0),
            page: Cell::new(1),
            max_scroll: Cell::new(0),
            complete: Cell::new(false),
        });
    }

    fn apply_applied(&mut self, data: &Value, unchanged: bool) {
        let Some(Request::Apply {
            verb,
            digest,
            from_form,
        }) = &self.pending
        else {
            return;
        };
        let answered = data.pointer("/plan/digest").and_then(Value::as_str);
        if data.get("change").and_then(Value::as_str) != Some(verb.as_str())
            || answered != Some(digest.as_str())
        {
            return;
        }
        let from_form = *from_form;
        self.pending = None;
        if from_form {
            self.form = None;
        }
        self.presets_stale = true;
        self.reloading = true;
        self.followup = Some(REFRESH_COMMAND.to_owned());
        let mut text = if unchanged {
            tr("model_admin.screen_unchanged", "Nothing had to be changed.").to_owned()
        } else {
            tr(
                "model_admin.screen_saved",
                "Saved. It applies from the next session on.",
            )
            .to_owned()
        };
        for warning in data
            .get("save_warnings")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            text.push(' ');
            text.push_str(&sanitize_reveal_inline(&plain_value(warning)));
        }
        self.info(text);
    }

    fn apply_test(&mut self, data: &Value) {
        let Some(Request::Test { target }) = &self.pending else {
            return;
        };
        let answered = |key: &str| data.pointer(key).and_then(Value::as_str);
        if answered("/model/provider") != Some(target.provider.as_str())
            || answered("/model/id") != Some(target.id.as_str())
        {
            return;
        }
        let rows = test_rows(target, data);
        self.pending = None;
        match rows {
            Some(rows) => {
                self.report = Some(rows);
                self.report_scroll = 0;
            }
            None => self.error(unreadable_text()),
        }
    }

    /// Die Anfrage ist gescheitert oder unverständlich beantwortet.
    fn fail(&mut self, text: &str) {
        let mut text = sanitize_reveal_inline(text);
        self.reloading = false;
        if let Some(Request::Apply { .. }) = self.pending.take() {
            // Ungewisser Ausgang: nie erneut senden, nur den Stand holen.
            text.push(' ');
            text.push_str(tr(
                "model_admin.screen_apply_unknown",
                "The change was not sent again. Reloading shows the current state.",
            ));
            self.presets_stale = true;
            self.reloading = true;
            self.followup = Some(REFRESH_COMMAND.to_owned());
        }
        self.error(text);
    }

    fn on_review_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        let Some(review) = &self.review else {
            return OverlayOutcome::Stay;
        };
        match key.code {
            KeyCode::Esc => self.review = None,
            _ if is_up(&key) => review.scroll_by(false, 1),
            _ if is_down(&key) => review.scroll_by(true, 1),
            KeyCode::PageUp => review.scroll_by(false, review.page.get()),
            KeyCode::PageDown => review.scroll_by(true, review.page.get()),
            KeyCode::Home => review.scroll.set(0),
            KeyCode::Enter => {
                let Some(digest) = review.digest.clone() else {
                    self.error(tr(
                        "model_admin.screen_blocked",
                        "This change is blocked and cannot be applied.",
                    ));
                    return OverlayOutcome::Stay;
                };
                if !review.complete.get() {
                    self.error(tr(
                        "model_admin.screen_read_first",
                        "Read the plan to the end first.",
                    ));
                    return OverlayOutcome::Stay;
                }
                if self.busy() {
                    self.refuse_busy();
                    return OverlayOutcome::Stay;
                }
                let command = confirm_command(&review.line, &digest);
                self.pending = Some(Request::Apply {
                    verb: review.verb.clone(),
                    digest,
                    from_form: review.from_form,
                });
                self.review = None;
                return OverlayOutcome::Fetch(command);
            }
            _ => {}
        }
        OverlayOutcome::Stay
    }

    fn on_ask_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        match key.code {
            KeyCode::Esc => self.ask_test = None,
            KeyCode::Char('n') if plain(&key) => self.ask_test = None,
            KeyCode::Enter => return self.send_test(),
            KeyCode::Char('y') if plain(&key) => return self.send_test(),
            _ => {}
        }
        OverlayOutcome::Stay
    }

    fn send_test(&mut self) -> OverlayOutcome {
        if self.busy() {
            self.refuse_busy();
            return OverlayOutcome::Stay;
        }
        let Some(target) = self.ask_test.take() else {
            return OverlayOutcome::Stay;
        };
        let command = format!("{REFRESH_COMMAND} test {}/{}", target.provider, target.id);
        self.pending = Some(Request::Test { target });
        OverlayOutcome::Fetch(command)
    }

    fn form_in_flight(&self) -> bool {
        matches!(
            self.pending.as_ref(),
            Some(Request::Preview { from_form: true, .. } | Request::Apply { from_form: true, .. })
        )
    }

    fn on_form_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        if key.code != KeyCode::Esc && self.form_in_flight() {
            self.refuse_busy();
            return OverlayOutcome::Stay;
        }
        let Some(form) = &mut self.form else {
            return OverlayOutcome::Stay;
        };
        match form.handle_key(key) {
            ModelFormAction::Continue => OverlayOutcome::Stay,
            ModelFormAction::Cancel => {
                self.form = None;
                match &mut self.pending {
                    Some(Request::Preview {
                        from_form: true,
                        abandoned,
                        ..
                    }) => *abandoned = true,
                    Some(Request::Apply { from_form, .. }) => *from_form = false,
                    _ => {}
                }
                OverlayOutcome::Stay
            }
            ModelFormAction::Submit(change) => self.request_change(&change, false, true),
        }
    }

    fn on_presets_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        let Some(presets) = &mut self.presets else {
            return OverlayOutcome::Stay;
        };
        if presets.on_key(key) == OverlayOutcome::Close {
            self.presets = None;
            return OverlayOutcome::Stay;
        }
        match presets.take_action() {
            Some(ModelPresetsAction::Change(change)) => self.request_change(&change, false, false),
            _ => OverlayOutcome::Stay,
        }
    }

    fn on_list_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        let Some(list) = &mut self.list else {
            return match key.code {
                KeyCode::Esc => OverlayOutcome::Close,
                KeyCode::F(5) => OverlayOutcome::Fetch(REFRESH_COMMAND.to_owned()),
                _ => OverlayOutcome::Stay,
            };
        };
        if list.on_key(key) == OverlayOutcome::Close {
            return OverlayOutcome::Close;
        }
        match list.take_action() {
            Some(ModelAdminAction::Reload) => {
                if self.busy() {
                    self.refuse_busy();
                    return OverlayOutcome::Stay;
                }
                self.reloading = true;
                return OverlayOutcome::Fetch(REFRESH_COMMAND.to_owned());
            }
            Some(ModelAdminAction::Change { change, direct }) => {
                return self.request_change(&change, direct, false);
            }
            Some(ModelAdminAction::OpenForm(request)) => {
                self.form = Some(match request {
                    ModelFormRequest::New { provider } => ModelForm::new(&provider, None),
                    ModelFormRequest::Edit { model } => {
                        ModelForm::new(&model.target.provider, Some(&*model))
                    }
                });
            }
            Some(ModelAdminAction::Test(target)) => {
                let splits = |text: &str| text.chars().any(char::is_whitespace);
                if self.busy() {
                    self.refuse_busy();
                } else if target.provider.contains('/')
                    || splits(&target.provider)
                    || splits(&target.id)
                {
                    self.error(tr(
                        "model_admin.screen_not_expressible",
                        "This change cannot be written as a command. Nothing was sent.",
                    ));
                } else {
                    self.ask_test = Some(target);
                }
            }
            Some(ModelAdminAction::OpenPresets) => self.open_presets(),
            Some(ModelAdminAction::Stay | ModelAdminAction::Close) | None => {}
        }
        OverlayOutcome::Stay
    }

    fn status_rows(&self, width: usize, theme: Theme) -> Vec<Line<'static>> {
        let mut rows = Vec::new();
        if let Some((error, text)) = &self.note {
            let style = if *error {
                style::error_style(theme)
            } else {
                style::warning_style(theme)
            };
            rows.extend(
                wrap(&sanitize_reveal_inline(text), width)
                    .into_iter()
                    .map(|row| Line::styled(row, style)),
            );
        }
        if self.busy() {
            rows.push(Line::styled(
                tr("model_admin.screen_waiting", "Waiting for the answer…"),
                style::dim_style(theme),
            ));
        }
        rows
    }

    fn render_body(&self, area: Rect, buf: &mut Buffer, theme: Theme) {
        let width = usize::from(area.width.saturating_sub(2));
        let panel =
            |buf: &mut Buffer, title: &str, rows: &[String], scroll: usize, footer: &str| {
                let lines: Vec<Line<'static>> = rows
                    .iter()
                    .flat_map(|row| wrap(row, width))
                    .map(Line::from)
                    .collect();
                render_panel(area, buf, theme, title, None, &lines, scroll, footer);
            };
        if let Some(review) = &self.review {
            review.render(area, buf, theme);
        } else if let Some(target) = &self.ask_test {
            panel(
                buf,
                tr("model_admin.screen_test_title", "Test model"),
                &[
                    sanitize_reveal_inline(&format!("{}/{}", target.provider, target.id)),
                    tr(
                        "model_admin.screen_test_cost",
                        "The test sends one short request to the provider. It can cost money.",
                    )
                    .to_owned(),
                ],
                0,
                tr(
                    "model_admin.screen_keys_test",
                    "Enter/y send · Esc/n cancel",
                ),
            );
        } else if let Some(rows) = &self.report {
            panel(
                buf,
                tr("model_admin.screen_test_title", "Test model"),
                rows,
                self.report_scroll,
                tr("model_admin.screen_keys_report", "↑↓ scroll · Esc back"),
            );
        } else if let Some(form) = &self.form {
            form.render(area, buf, theme);
        } else if let Some(presets) = &self.presets {
            presets.render(area, buf, theme);
        } else if let Some(list) = &self.list {
            list.render(area, buf, theme);
        } else {
            let text = if self.note.as_ref().is_some_and(|(error, _)| *error) {
                tr(
                    "model_admin.screen_not_loaded",
                    "The models could not be loaded.",
                )
            } else {
                tr("model_admin.screen_loading", "Loading…")
            };
            panel(
                buf,
                tr("model_admin.list_title", "Manage models"),
                &[text.to_owned()],
                0,
                tr("model_admin.screen_keys_load", "F5 reload · Esc close"),
            );
        }
    }
}

impl OverlayView for ModelAdminScreen {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: Theme) {
        Clear.render(area, buf);
        let status = self.status_rows(usize::from(area.width), theme);
        let below = u16::try_from(status.len())
            .unwrap_or(u16::MAX)
            .min(area.height / 2);
        let body = Rect::new(area.x, area.y, area.width, area.height - below);
        self.render_body(body, buf, theme);
        for (y, line) in (body.bottom()..area.bottom()).zip(status) {
            Widget::render(line, Rect::new(area.x, y, area.width, 1), buf);
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        if key.kind == KeyEventKind::Release {
            return OverlayOutcome::Stay;
        }
        self.note = None;
        if self.review.is_some() {
            self.on_review_key(key)
        } else if self.ask_test.is_some() {
            self.on_ask_key(key)
        } else if self.report.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => self.report = None,
                _ if is_up(&key) => self.report_scroll = self.report_scroll.saturating_sub(1),
                _ if is_down(&key) => {
                    let last = self.report.as_ref().map_or(0, Vec::len);
                    self.report_scroll = (self.report_scroll + 1).min(last.saturating_sub(1));
                }
                _ => {}
            }
            OverlayOutcome::Stay
        } else if self.form.is_some() {
            self.on_form_key(key)
        } else if self.presets.is_some() {
            self.on_presets_key(key)
        } else {
            self.on_list_key(key)
        }
    }

    fn refresh_command(&self) -> Option<String> {
        Some(REFRESH_COMMAND.to_owned())
    }

    fn apply_data(&mut self, data: &Value) {
        if data.get("change").and_then(Value::as_str) == Some("test") {
            self.apply_test(data);
            return;
        }
        match data.get("status").and_then(Value::as_str) {
            Some("preview") => self.apply_preview(data, false),
            Some("blocked") => self.apply_preview(data, true),
            Some("applied") => self.apply_applied(data, false),
            Some("unchanged") => self.apply_applied(data, true),
            None if data.get("providers").is_some() => self.apply_overview(data),
            _ => self.fail(unreadable_text()),
        }
    }

    fn apply_error(&mut self, text: &str) {
        self.fail(text);
    }

    fn take_followup(&mut self) -> Option<String> {
        self.followup.take()
    }

    fn handle_paste(&mut self, text: &str) -> bool {
        if self.form_in_flight() {
            self.refuse_busy();
            return true;
        }
        if self.review.is_none()
            && self.ask_test.is_none()
            && self.report.is_none()
            && let Some(form) = &mut self.form
        {
            form.handle_paste(text);
        }
        // Auch sonst verbraucht: nichts landet verdeckt in der Eingabezeile.
        true
    }
}

fn unreadable_text() -> &'static str {
    tr(
        "model_admin.screen_unreadable",
        "The answer could not be read.",
    )
}

fn presets_unreadable_text() -> &'static str {
    tr(
        "model_admin.screen_presets_unreadable",
        "The presets could not be read.",
    )
}

fn confirm_command(line: &str, digest: &str) -> String {
    format!("{REFRESH_COMMAND} {line} --confirm {digest}")
}

/// Gelesener Plan.
struct Plan {
    digest: String,
    blocked: bool,
    rows: Vec<String>,
}

/// Liest `data.plan`; `None` bei jeder fehlenden oder falschen Angabe. Jeder
/// Schlüssel erscheint in den Zeilen, auch ein unbekannter.
fn read_plan(line: &str, plan: &Value) -> Option<Plan> {
    const KNOWN: [&str; 9] = [
        "steps",
        "blocked_by",
        "warnings",
        "effects",
        "overridden_by_project",
        "not_switched",
        "implied_uses",
        "scan",
        "digest",
    ];
    let digest = plan.get("digest")?.as_str()?;
    if digest.is_empty() || digest.starts_with('-') || digest.chars().any(char::is_whitespace) {
        return None;
    }
    let list = |key: &str| plan.get(key)?.as_array();
    let mut rows = vec![format!("{REFRESH_COMMAND} {line}")];

    let blocked = list("blocked_by")?;
    if !blocked.is_empty() {
        rows.push(tr("model_admin.screen_plan_blocked", "Blocked by:").to_owned());
        for entry in blocked {
            entry.get("reason")?.as_str()?;
            rows.push(format!("  - {}", plain_value(entry)));
        }
    }

    rows.push(tr("model_admin.screen_plan_files", "Files:").to_owned());
    let mut changes = false;
    for step in list("steps")? {
        let path = step.get("path")?.as_str()?;
        let action = step.get("action")?.as_str()?;
        changes |= action != "keep";
        let action = match action {
            "create" => tr("model_admin.screen_action_create", "create"),
            "change" => tr("model_admin.screen_action_change", "change"),
            "delete" => tr("model_admin.screen_action_delete", "delete"),
            "keep" => tr("model_admin.screen_action_keep", "stays as it is"),
            other => other,
        };
        rows.push(format!("  {path}: {action}"));
        for detail in step.get("details")?.as_array()? {
            rows.push(format!("    - {}", detail.as_str()?));
        }
    }
    if !changes {
        rows.push(tr("model_admin.screen_plan_no_file", "No file is changed.").to_owned());
    }

    let sections = [
        (
            "warnings",
            tr("model_admin.screen_plan_warnings", "Warnings:"),
        ),
        ("effects", tr("model_admin.screen_plan_roles", "Roles:")),
        (
            "overridden_by_project",
            tr(
                "model_admin.screen_plan_overridden",
                "Overridden by the current project:",
            ),
        ),
        (
            "not_switched",
            tr("model_admin.screen_plan_not_switched", "Not switched:"),
        ),
        (
            "implied_uses",
            tr("model_admin.screen_plan_implied", "Derived uses only:"),
        ),
    ];
    for (key, title) in sections {
        let entries = list(key)?;
        if !entries.is_empty() {
            rows.push(title.to_owned());
            rows.extend(
                entries
                    .iter()
                    .map(|entry| format!("  - {}", plain_value(entry))),
            );
        }
    }

    match plan.get("scan")? {
        Value::Null => {}
        Value::Object(scan) => {
            rows.push(tr("model_admin.screen_plan_scan", "Scan:").to_owned());
            for (key, value) in scan {
                match value.as_array() {
                    Some(entries) if !entries.is_empty() => {
                        rows.push(format!("  {key}:"));
                        rows.extend(
                            entries
                                .iter()
                                .map(|entry| format!("    - {}", plain_value(entry))),
                        );
                    }
                    Some(_) => {}
                    None => rows.push(format!("  {key}: {}", plain_value(value))),
                }
            }
        }
        _ => return None,
    }
    for (key, value) in plan.as_object()? {
        if !KNOWN.contains(&key.as_str()) {
            rows.push(format!("{key}: {}", plain_value(value)));
        }
    }
    Some(Plan {
        digest: digest.to_owned(),
        blocked: !blocked.is_empty(),
        rows: rows.iter().map(|row| sanitize_reveal_inline(row)).collect(),
    })
}

/// Ein JSON-Wert als Text ohne Auslassung; `null` heißt unbekannt (`?`).
fn plain_value(value: &Value) -> String {
    match value {
        Value::Null => "?".to_owned(),
        Value::String(text) => text.clone(),
        Value::Array(entries) => entries
            .iter()
            .map(plain_value)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| match value {
                // Klammern halten die Ebenen auseinander.
                Value::Object(_) => format!("{key}: ({})", plain_value(value)),
                _ => format!("{key}: {}", plain_value(value)),
            })
            .collect::<Vec<_>>()
            .join("; "),
        other => other.to_string(),
    }
}

/// Zeilen zum Testergebnis; `None` ohne Ergebnis.
fn test_rows(target: &ModelRef, data: &Value) -> Option<Vec<String>> {
    let outcome = data.get("outcome")?.as_str()?;
    let outcome = match outcome {
        "answered" => tr("model_admin.screen_test_answered", "The model answered."),
        other => other,
    };
    let mut rows = vec![
        format!("{}/{}", target.provider, target.id),
        outcome.to_owned(),
    ];
    for key in ["duration_ms", "retry_after_secs", "usage"] {
        let value = data.get(key).unwrap_or(&Value::Null);
        rows.push(format!("{key}: {}", plain_value(value)));
    }
    Some(rows.iter().map(|row| sanitize_reveal_inline(row)).collect())
}

/// Bricht `text` hart auf `width` Zellen um. Nichts wird abgeschnitten.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(2);
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let cells = UnicodeWidthStr::width(grapheme);
        if used > 0 && used + cells > width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        row.push_str(grapheme);
        used += cells;
    }
    rows.push(row);
    rows
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    use super::*;
    use crate::test_support::display_buffer_text;

    fn press(screen: &mut ModelAdminScreen, code: KeyCode) -> OverlayOutcome {
        screen.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn draw(screen: &ModelAdminScreen, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
        terminal
            .draw(|frame| screen.render(frame.area(), frame.buffer_mut(), Theme::Dark))
            .expect("draw");
        display_buffer_text(terminal.backend().buffer())
    }

    fn overview() -> Value {
        json!({
            "action": "manage",
            "providers": [{
                "name": "prov", "enabled": true, "logged_in": true, "rule": "all",
                "rule_models": [], "total": 1, "visible": 1, "new": 0,
                "models": [{
                    "provider": "prov", "id": "model-a", "name": null, "aliases": [],
                    "context_window": null, "max_tokens": null, "image_input": null,
                    "reasoning": null, "tool_calling": null, "own_fields": [],
                    "stored_uses": [], "implied_uses": [], "lifecycle": "unknown",
                    "files": [], "favorite": false, "new": false, "test_model": false,
                    "active": false, "hidden_by_rule": false, "visible_because_used": false
                }]
            }],
            "unreadable": [],
            "presets": { "presets": [], "broken": [] }
        })
    }

    fn answer(status: &str, verb: &str, digest: &str, details: usize) -> Value {
        let details: Vec<String> = (0..details).map(|n| format!("detail-{n}")).collect();
        let blocked = if status == "blocked" {
            json!([{ "reason": "last_allowed", "text": "last one" }])
        } else {
            json!([])
        };
        json!({
            "action": "manage", "change": verb, "status": status,
            "plan": {
                "steps": [{ "path": "/p/config.toml", "action": "change", "details": details }],
                "blocked_by": blocked, "implied_uses": [], "warnings": [], "effects": [],
                "overridden_by_project": [], "not_switched": [], "scan": null,
                "digest": digest
            }
        })
    }

    fn loaded() -> ModelAdminScreen {
        let mut screen = ModelAdminScreen::new();
        screen.apply_data(&overview());
        screen
    }

    /// `T` verlangt immer eine bestätigte Vorschau.
    fn ask_test_model(screen: &mut ModelAdminScreen) -> String {
        match press(screen, KeyCode::Char('T')) {
            OverlayOutcome::Fetch(command) => command,
            other => panic!("expected a preview request, got {other:?}"),
        }
    }

    #[test]
    fn opens_and_loads() {
        let mut screen = ModelAdminScreen::new();
        assert_eq!(screen.refresh_command().as_deref(), Some(REFRESH_COMMAND));
        assert!(draw(&screen, 80, 24).contains("Loading"));
        screen.apply_data(&overview());
        assert!(draw(&screen, 80, 24).contains("model-a"));
    }

    #[test]
    fn malformed_data_is_an_error_and_no_empty_list() {
        let mut screen = ModelAdminScreen::new();
        screen.apply_data(&json!({ "providers": "none" }));
        assert!(screen.list.is_none());
        let text = draw(&screen, 80, 24);
        assert!(text.contains("could not be read"));
        assert!(text.contains("could not be loaded"));
    }

    #[test]
    fn confirm_sends_exactly_the_digest_of_the_shown_preview() {
        let mut screen = loaded();
        let command = ask_test_model(&mut screen);
        screen.apply_data(&answer("preview", "test-model", "digest-1", 40));
        assert_eq!(screen.take_followup(), None);
        // Ohne das Ende gesehen zu haben, wird nichts gesendet.
        draw(&screen, 80, 12);
        assert_eq!(press(&mut screen, KeyCode::Enter), OverlayOutcome::Stay);
        let mut shown = String::new();
        for _ in 0..20 {
            press(&mut screen, KeyCode::PageDown);
            shown = draw(&screen, 80, 12);
        }
        assert!(shown.contains("detail-39"));
        assert_eq!(
            press(&mut screen, KeyCode::Enter),
            OverlayOutcome::Fetch(format!("{command} --confirm digest-1"))
        );
    }

    #[test]
    fn blocked_cannot_be_applied() {
        let mut screen = loaded();
        ask_test_model(&mut screen);
        screen.apply_data(&answer("blocked", "test-model", "digest-1", 0));
        assert!(draw(&screen, 80, 24).contains("last one"));
        assert_eq!(press(&mut screen, KeyCode::Enter), OverlayOutcome::Stay);
        assert!(screen.pending.is_none());
        assert_eq!(screen.take_followup(), None);
    }

    #[test]
    fn direct_change_applies_without_question_and_reloads() {
        let mut screen = loaded();
        let OverlayOutcome::Fetch(command) = press(&mut screen, KeyCode::Char('f')) else {
            panic!("expected a preview request");
        };
        screen.apply_data(&answer("preview", "favorite", "digest-1", 0));
        assert_eq!(
            screen.take_followup(),
            Some(format!("{command} --confirm digest-1"))
        );
        screen.apply_data(&answer("applied", "favorite", "digest-1", 0));
        assert_eq!(screen.take_followup().as_deref(), Some(REFRESH_COMMAND));
    }

    #[test]
    fn blocked_direct_change_is_not_applied() {
        let mut screen = loaded();
        press(&mut screen, KeyCode::Char('f'));
        screen.apply_data(&answer("blocked", "favorite", "digest-1", 0));
        assert_eq!(screen.take_followup(), None);
        assert!(screen.review.as_ref().is_some_and(|r| r.digest.is_none()));
    }

    #[test]
    fn late_foreign_answers_confirm_nothing() {
        let mut screen = loaded();
        press(&mut screen, KeyCode::Char('f'));
        screen.apply_data(&overview());
        screen.apply_data(&answer("preview", "hide", "other", 0));
        screen.apply_data(&answer("applied", "favorite", "other", 0));
        assert!(matches!(screen.pending, Some(Request::Preview { .. })));
        assert!(screen.review.is_none());
        assert_eq!(screen.take_followup(), None);
        // Solange sie läuft, wird nichts weiter gesendet.
        assert_eq!(press(&mut screen, KeyCode::Char('f')), OverlayOutcome::Stay);
        assert!(draw(&screen, 80, 24).contains("still running"));
    }

    #[test]
    fn an_answer_without_a_request_is_ignored() {
        let mut screen = loaded();
        screen.apply_data(&answer("preview", "favorite", "digest-1", 0));
        assert!(screen.review.is_none());
        assert_eq!(screen.take_followup(), None);
    }

    fn submit_new_model(screen: &mut ModelAdminScreen) -> String {
        press(screen, KeyCode::Char('n'));
        assert!(screen.handle_paste("fresh-model"));
        assert!(matches!(press(screen, KeyCode::Enter), OverlayOutcome::Fetch(_)));
        let Some(Request::Preview { verb, .. }) = &screen.pending else {
            panic!("expected a preview");
        };
        verb.clone()
    }

    #[test]
    fn pending_form_never_accepts_edits_or_leaks_paste_to_chat() {
        for success in [false, true] {
            let mut screen = loaded();
            let verb = submit_new_model(&mut screen);
            for applying in [false, true] {
                assert_eq!(press(&mut screen, KeyCode::Char('z')), OverlayOutcome::Stay);
                assert!(screen.handle_paste("-late"));
                let text = draw(&screen, 100, 32);
                assert!(text.contains("fresh-model"));
                assert!(!text.contains("fresh-modelz") && !text.contains("-late"));
                if !applying {
                    screen.apply_data(&answer("preview", &verb, "digest-1", 1));
                    draw(&screen, 100, 32);
                    assert!(matches!(
                        press(&mut screen, KeyCode::Enter),
                        OverlayOutcome::Fetch(_)
                    ));
                }
            }
            if success {
                screen.apply_data(&answer("applied", &verb, "digest-1", 1));
                assert!(screen.form.is_none());
            } else {
                screen.apply_error("save failed");
                assert!(draw(&screen, 100, 32).contains("fresh-model"));
            }
            assert_eq!(screen.take_followup().as_deref(), Some(REFRESH_COMMAND));
        }
    }

    #[test]
    fn escape_abandons_a_pending_form_preview() {
        let mut screen = loaded();
        let verb = submit_new_model(&mut screen);
        assert_eq!(press(&mut screen, KeyCode::Esc), OverlayOutcome::Stay);
        screen.apply_data(&answer("preview", &verb, "digest-1", 1));
        assert!(screen.form.is_none() && screen.review.is_none());
        assert!(screen.pending.is_none());
        assert_eq!(screen.take_followup(), None);
    }

    #[test]
    fn error_keeps_the_form_and_applies_nothing() {
        let mut screen = loaded();
        press(&mut screen, KeyCode::Char('n'));
        assert!(screen.handle_paste("fresh-model"));
        assert!(matches!(
            press(&mut screen, KeyCode::Enter),
            OverlayOutcome::Fetch(_)
        ));
        screen.apply_error("disk on fire");
        assert_eq!(screen.take_followup(), None);
        let text = draw(&screen, 80, 24);
        assert!(text.contains("disk on fire"));
        assert!(text.contains("fresh-model"));
    }

    #[test]
    fn failed_apply_reloads_and_is_never_sent_again() {
        let mut screen = loaded();
        press(&mut screen, KeyCode::Char('f'));
        screen.apply_data(&answer("preview", "favorite", "digest-1", 0));
        assert!(screen.take_followup().is_some());
        screen.apply_error("timed out");
        assert_eq!(screen.take_followup().as_deref(), Some(REFRESH_COMMAND));
        assert!(screen.pending.is_none());
    }

    #[test]
    fn reload_and_change_never_run_together() {
        let mut screen = loaded();
        press(&mut screen, KeyCode::Char('f'));
        assert_eq!(press(&mut screen, KeyCode::F(5)), OverlayOutcome::Stay);
        assert!(draw(&screen, 80, 24).contains("still running"));
        screen.apply_error("timed out");
        assert_eq!(
            press(&mut screen, KeyCode::F(5)),
            OverlayOutcome::Fetch(REFRESH_COMMAND.to_owned())
        );
        assert_eq!(press(&mut screen, KeyCode::Char('f')), OverlayOutcome::Stay);
        assert!(screen.pending.is_none());
        screen.apply_data(&overview());
        assert!(matches!(
            press(&mut screen, KeyCode::Char('f')),
            OverlayOutcome::Fetch(_)
        ));
    }

    #[test]
    fn test_asks_about_money_first() {
        let mut screen = loaded();
        assert_eq!(press(&mut screen, KeyCode::Char('t')), OverlayOutcome::Stay);
        assert!(draw(&screen, 90, 24).contains("cost money"));
        assert_eq!(
            press(&mut screen, KeyCode::Enter),
            OverlayOutcome::Fetch("/models manage test prov/model-a".to_owned())
        );
        // Dieselbe ID bei einem anderen Anbieter ist ein anderes Modell.
        let result = |provider: &str| {
            json!({
                "action": "manage", "change": "test",
                "model": { "provider": provider, "id": "model-a" },
                "outcome": "answered", "retry_after_secs": null,
                "duration_ms": 12, "usage": null
            })
        };
        screen.apply_data(&result("elsewhere"));
        assert!(screen.report.is_none());
        screen.apply_data(&result("prov"));
        let text = draw(&screen, 80, 24);
        assert!(text.contains("The model answered."));
        assert!(text.contains("usage: ?"));
    }

    #[test]
    fn wrapping_loses_nothing() {
        let text = "abc def 漢字漢字 ghijklmnop";
        assert_eq!(wrap(text, 5).concat(), text);
    }
}

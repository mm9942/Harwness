use jiff::Timestamp;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};

use super::{
    Change, ChangeReview, Definition, LocalError, LocalMode, Place, Processor, Review,
    composer::Composer,
    screen::{Action, Overlay, OwnState, Page, Screen, Wait},
    text, usable,
    worker::Body,
};
use crate::{
    hosted::personal::{
        clean,
        render::{offset, paragraph},
    },
    i18n::{current_language, tr, tr_args},
    status_line::fit_width,
};

fn accent() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

fn muted() -> Style {
    Style::default().fg(Color::Gray)
}

fn notable() -> Style {
    Style::default().fg(Color::Yellow)
}

/// Lines of a page. Everything that enters is escaped here.
#[derive(Default)]
struct Lines(Vec<Line<'static>>);

impl Lines {
    fn push(&mut self, value: &str, style: Style) {
        self.0.extend(
            clean(value)
                .split('\n')
                .map(|line| Line::styled(line.to_owned(), style)),
        );
    }

    fn title(&mut self, value: &str) {
        self.push(value, accent());
    }

    fn text(&mut self, value: &str) {
        self.push(value, Style::default());
    }

    fn muted(&mut self, value: &str) {
        self.push(value, muted());
    }

    fn state(&mut self, value: &str) {
        self.push(value, notable());
    }

    fn gap(&mut self) {
        self.0.push(Line::raw(""));
    }
}

/// Draws the view inside `area`.
pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, screen: &mut Screen) {
    screen.reviewed_end = false;
    if !usable(area.width, area.height) {
        frame.render_widget(
            Paragraph::new(tr("uia_local.resize", "Enlarge the window")).wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let low = area.height < 14;
    let composing = screen.overlay.is_none() && (screen.editor.is_some() || screen.composes());
    let input_height = match (composing, low) {
        (false, _) => 0,
        (true, true) => 3,
        (true, false) if screen.editor.is_some() => (area.height / 3).clamp(4, 12),
        (true, false) => 5,
    };
    let boxes = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(if low { 1 } else { 3 }),
            Constraint::Length(input_height),
            Constraint::Length(if area.height >= 17 { 2 } else { 1 }),
        ])
        .split(area);
    header(frame, boxes[0], screen);
    if screen.overlay.is_some() {
        overlay(frame, boxes[1], screen);
    } else {
        page(frame, boxes[1], screen);
    }
    frame.render_widget(
        Paragraph::new(notice(screen))
            .style(notable())
            .wrap(Wrap { trim: false }),
        boxes[2],
    );
    if composing {
        if let Some(editor) = &screen.editor {
            compose(
                frame,
                boxes[3],
                &text::editor_label(&editor.kind),
                &editor.composer,
            );
        } else if let Some(chat) = &screen.chat {
            let label = if screen.wait.is_some() {
                tr("uia_local.compose_wait", "Your question · Please wait")
            } else {
                tr(
                    "uia_local.compose",
                    "Your question · Enter Review · Ctrl+J New line",
                )
            };
            compose(frame, boxes[3], label, &chat.draft);
        }
    }
    frame.render_widget(
        Paragraph::new(keys(screen).join(" · "))
            .style(muted())
            .wrap(Wrap { trim: true }),
        boxes[4],
    );
}

/// The same three lines on every page and above every review.
fn header(frame: &mut Frame<'_>, area: Rect, screen: &Screen) {
    let title = super::title(current_language());
    let title = screen.mode.map_or_else(
        || title.to_owned(),
        |mode| format!("{} · {title}", text::mode_name(mode)),
    );
    let destination = screen
        .destination()
        .map_or_else(|| text::no_model().to_owned(), text::destination);
    let width = usize::from(area.width);
    let line =
        |value: &str, style: Style| Line::styled(fit_width(&text::one_line(value), width), style);
    frame.render_widget(
        Paragraph::new(vec![
            line(&title, accent()),
            line(&destination, notable()),
            line(&text::host_line(screen.summary.as_ref()), muted()),
        ]),
        area,
    );
}

fn notice(screen: &Screen) -> String {
    if screen.discard.is_some() {
        return tr(
            "uia_local.notice_discard",
            "Discard the unsent text? · Y Discard · Esc Keep",
        )
        .to_owned();
    }
    if screen.overlay.is_some() {
        return if screen.reviewed_end {
            tr("uia_local.confirm", "Y Confirm · Esc Cancel")
        } else {
            tr("uia_local.confirm_scroll", "↓ Read to the end · Esc Cancel")
        }
        .to_owned();
    }
    [
        screen.notice.map(text::notice),
        screen.wait.map(|wait| text::wait(wait).to_owned()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}

/// Only the keys that do something now.
fn keys(screen: &Screen) -> Vec<&'static str> {
    let scroll = tr("uia_local.key_scroll", "PgUp/PgDn Scroll");
    if screen.overlay.is_some() || screen.discard.is_some() {
        return vec![scroll];
    }
    let cancel = tr("uia_local.key_cancel", "Esc Cancel");
    if let Some(wait) = screen.wait {
        let mut keys = vec![scroll];
        if wait.cancels() {
            keys.push(cancel);
        }
        return keys;
    }
    if screen.editor.is_some() {
        return vec![scroll, cancel];
    }
    let open = !matches!(screen.page, Page::Modes | Page::Failed(_));
    let stored = open && screen.stored();
    let chat = screen.chat.as_ref().filter(|_| screen.composes());
    let mut keys = Vec::new();
    if !screen.actions().is_empty() {
        keys.push(tr("uia_local.key_choose", "↑↓ Enter Choose"));
    }
    for (shown, label) in [
        (stored, tr("uia_local.key_threads", "F2 Conversations")),
        (open, tr("uia_local.key_model", "F3 Model")),
        (stored, tr("uia_local.key_memory", "F4 Memory")),
        (screen.reloads(), tr("uia_local.key_reload", "F5 Reload")),
        (
            chat.is_some_and(|chat| chat.older > 0),
            tr("uia_local.key_older", "F6 Older questions"),
        ),
        (open, tr("uia_local.key_summary", "F9 Overview")),
        (
            stored && chat.is_some(),
            tr("uia_local.key_previous", "Alt+P Continue a question"),
        ),
        (
            chat.is_some_and(|chat| !chat.picks.is_empty()),
            tr("uia_local.key_unpick", "Alt+1–8 Remove memory"),
        ),
        (true, scroll),
    ] {
        if shown {
            keys.push(label);
        }
    }
    keys.push(if screen.first_page() {
        tr("uia_local.key_close", "Esc Close")
    } else {
        tr("uia_local.key_back", "Esc Back")
    });
    keys
}

fn compose(frame: &mut Frame<'_>, area: Rect, label: &str, composer: &Composer) {
    let prompt = Block::default().borders(Borders::TOP).title(label);
    let rect = prompt.inner(area);
    frame.render_widget(prompt, area);
    let (before, after) = composer.parts();
    let (before, after) = (clean(before), clean(after));
    let mut content = before
        .split('\n')
        .map(|line| Line::raw(line.to_owned()))
        .collect::<Vec<_>>();
    let mut tail = after.split('\n');
    if let Some(last) = content.last_mut() {
        last.push_span(Span::styled("▏", accent()));
    }
    let y = paragraph(content.clone())
        .line_count(rect.width.max(1))
        .saturating_sub(usize::from(rect.height));
    if let Some(last) = content.last_mut() {
        last.push_span(Span::raw(tail.next().unwrap_or_default().to_owned()));
    }
    content.extend(tail.map(|line| Line::raw(line.to_owned())));
    frame.render_widget(paragraph(content).scroll((offset(y), 0)), rect);
}

fn page(frame: &mut Frame<'_>, area: Rect, screen: &mut Screen) {
    let width = area.width.max(1);
    let visible = usize::from(area.height);
    let mut lines = body(screen);
    let actions = screen.actions();
    screen.selected = screen.selected.min(actions.len().saturating_sub(1));
    let mut focus = None;
    for (index, action) in actions.iter().enumerate() {
        let chosen = index == screen.selected;
        if chosen {
            focus = Some(paragraph(lines.0.clone()).line_count(width));
        }
        let prefix = if chosen { "› " } else { "  " };
        lines.push(
            &format!("{prefix}{}", label(screen, *action)),
            if chosen { accent() } else { muted() },
        );
        if let Action::Mode(mode) = action {
            lines.text(text::mode_line(*mode));
            lines.gap();
        }
    }
    let body = paragraph(lines.0);
    let scroll = &mut screen.scroll;
    scroll.step = visible.saturating_sub(1).max(1);
    scroll.maximum = body.line_count(width).saturating_sub(visible);
    scroll.at = if screen.to_end {
        scroll.maximum
    } else {
        scroll.at.min(scroll.maximum)
    };
    if let Some(position) = focus
        && screen.focus_changed
    {
        scroll.at = position.saturating_sub(visible / 2).min(scroll.maximum);
        screen.focus_changed = false;
    }
    let at = scroll.at;
    frame.render_widget(body.scroll((offset(at), 0)), area);
}

fn overlay(frame: &mut Frame<'_>, area: Rect, screen: &mut Screen) {
    let mut lines = Lines::default();
    match &screen.overlay {
        Some(Overlay::Question(review)) => question_review(&mut lines, screen, review),
        Some(Overlay::Change(change, review)) => change_review(&mut lines, change, review),
        None => return,
    }
    let visible = usize::from(area.height);
    let body = paragraph(lines.0);
    let scroll = &mut screen.overlay_scroll;
    scroll.step = visible.saturating_sub(1).max(1);
    scroll.maximum = body.line_count(area.width.max(1)).saturating_sub(visible);
    scroll.at = scroll.at.min(scroll.maximum);
    // A text that the terminal cannot scroll to was never shown.
    screen.reviewed_end =
        visible > 0 && scroll.at == scroll.maximum && scroll.maximum <= usize::from(u16::MAX);
    let at = scroll.at;
    frame.render_widget(body.scroll((offset(at), 0)), area);
}

fn question_review(lines: &mut Lines, screen: &Screen, review: &Review) {
    lines.title(tr("uia_local.review_question", "Review this question"));
    lines.text(&review.question);
    lines.gap();
    lines.muted(&tr_args(
        "uia_local.review_mode",
        "Mode: {mode}",
        &[("mode", text::mode_name(review.mode))],
    ));
    if let Some(thread) = &review.thread {
        lines.muted(&conversation_title(thread));
    }
    if review.records.is_empty() {
        lines.text(tr("uia_local.review_no_records", "Memories: none"));
    } else {
        lines.text(tr("uia_local.review_records", "Memories that go along:"));
        for record in &review.records {
            lines.text(&text::record_use(record));
        }
    }
    if review.mode == LocalMode::Temporary || review.carried > 0 {
        lines.text(&tr_args(
            "uia_local.review_carried",
            "Earlier questions with answers that go along: {count}",
            &[("count", &review.carried.to_string())],
        ));
    }
    if review.mode != LocalMode::Temporary || review.previous.is_some() {
        match &review.previous {
            None => lines.text(tr("uia_local.review_no_previous", "Earlier question: none")),
            Some(id) => {
                let known = screen.chat.as_ref().and_then(|chat| chat.question(id));
                lines.text(tr(
                    "uia_local.review_previous",
                    "Earlier question that goes along with its answer:",
                ));
                lines.text(known.unwrap_or(id));
            }
        }
    }
    lines.gap();
    lines.state(&text::destination(&review.processor));
    if matches!(review.processor.place, Place::Api { .. }) {
        lines.state(tr(
            "uia_local.review_retention",
            "This text leaves the device. The provider may keep it.",
        ));
    }
    lines.text(&text::expires(review.expires_at));
    if review.stores_turn {
        lines.text(&text::transcript(review.transcript));
    } else {
        lines.text(text::not_kept());
    }
}

fn change_review(lines: &mut Lines, change: &Change, review: &ChangeReview) {
    lines.title(tr("uia_local.review_change", "Review this change"));
    lines.text(&text::change(change));
    if let Change::Save { text, .. } = change {
        lines.gap();
        lines.text(text);
    }
    lines.gap();
    if review.effects.is_empty() {
        lines.text(tr("uia_local.no_effects", "Nothing else changes."));
    } else {
        lines.muted(tr("uia_local.effects", "This also happens:"));
        for effect in &review.effects {
            lines.text(&text::effect(effect));
        }
    }
    lines.gap();
    lines.text(&text::expires(review.expires_at));
}

fn conversation_title(thread: &str) -> String {
    tr_args(
        "uia_local.page_conversation",
        "Conversation {name}",
        &[("name", &text::one_line(thread))],
    )
}

fn not_loaded() -> &'static str {
    tr("uia_local.not_loaded", "Not loaded")
}

/// Everything above the selectable rows.
fn body(screen: &Screen) -> Lines {
    let mut lines = Lines::default();
    match screen.page {
        Page::Modes => {
            lines.title(tr("uia_local.page_modes", "Choose a mode"));
            lines.gap();
        }
        Page::Threads => {
            lines.title(tr("uia_local.page_threads", "Conversations"));
            if let Some(mode) = screen.mode {
                lines.muted(text::mode_line(mode));
            }
            lines.gap();
            if screen.threads.is_none() {
                lines.state(not_loaded());
            }
        }
        Page::Conversation => conversation(&mut lines, screen),
        Page::Spaces => {
            lines.title(tr("uia_local.page_spaces", "Memory on this device"));
            lines.gap();
            if screen.spaces.is_none() {
                lines.state(not_loaded());
            }
        }
        Page::Records => {
            if let Some(space) = &screen.space {
                lines.title(&tr_args(
                    "uia_local.page_records",
                    "Memories in the space {space}",
                    &[("space", &text::one_line(&space.name))],
                ));
                lines.gap();
                match &space.rows {
                    None => lines.state(not_loaded()),
                    Some(rows) if rows.is_empty() => {
                        lines.muted(tr("uia_local.no_records", "No memory yet"));
                    }
                    Some(_) => {}
                }
            }
        }
        Page::Record => {
            if let Some(open) = &screen.record {
                lines.title(&text::record_title(open));
                match &open.body {
                    None => lines.state(not_loaded()),
                    Some(record) => {
                        lines.muted(&text::version(record.revision.get(), record.updated));
                        lines.gap();
                        lines.text(&record.text);
                        lines.gap();
                    }
                }
            }
        }
        Page::Models => {
            lines.title(tr("uia_local.page_models", "Choose a model"));
            lines.gap();
            match &screen.models {
                None => lines.state(not_loaded()),
                Some(models) if models.is_empty() => {
                    lines.state(text::error(LocalError::NoModel));
                }
                Some(_) => {}
            }
        }
        Page::Summary => summary(&mut lines, screen),
        Page::Failed(error) => {
            lines.title(tr("uia_local.page_failed", "Not available"));
            lines.gap();
            lines.text(text::error(error));
        }
    }
    lines
}

fn answer_title(screen: &Screen, processor: &Processor) -> String {
    let assistant = tr("uia_local.answer", "Answer");
    // A private conversation has no answer from elsewhere to name.
    if screen.mode == Some(LocalMode::Private) && processor.place != Place::InProcess {
        return assistant.to_owned();
    }
    format!(
        "{assistant} · {} / {}",
        text::one_line(&processor.provider),
        text::one_line(&processor.model)
    )
}

fn conversation(lines: &mut Lines, screen: &Screen) {
    let Some(chat) = &screen.chat else {
        return;
    };
    match &chat.thread {
        Some(thread) => lines.title(&conversation_title(thread)),
        None => {
            lines.title(tr("uia_local.page_temporary", "Temporary conversation"));
            lines.muted(text::mode_line(LocalMode::Temporary));
        }
    }
    lines.gap();
    if chat.thread.is_some() && chat.rows.is_none() {
        lines.state(not_loaded());
        lines.gap();
    }
    if chat.older > 0 {
        lines.muted(&tr_args(
            "uia_local.older",
            "Older questions that are not shown: {count}",
            &[("count", &chat.older.to_string())],
        ));
        lines.gap();
    }
    let you = tr("uia_local.question", "You");
    for row in chat.rows.iter().flatten() {
        lines.title(&format!("{you} · {}", text::date(row.turn.requested)));
        match &row.body {
            Body::Unreadable => lines.state(tr(
                "uia_local.turn_unreadable",
                "This text cannot be read now. A memory it used may be locked.",
            )),
            Body::Unanswered => lines.state(tr(
                "uia_local.turn_unanswered",
                "No confirmed answer. The question may have been sent and is not sent again.",
            )),
            Body::Text(turn) => {
                lines.text(&turn.question);
                if row.turn.previous.is_some() {
                    lines.muted(tr(
                        "uia_local.turn_continues",
                        "Continues an earlier question",
                    ));
                }
                lines.title(&answer_title(screen, &row.turn.processor));
                lines.text(&turn.answer);
                if !turn.records.is_empty() {
                    let names = turn
                        .records
                        .iter()
                        .map(text::record_use)
                        .collect::<Vec<_>>();
                    lines.muted(&used_records(&names));
                }
                if !turn.remote.is_empty() && screen.mode != Some(LocalMode::Private) {
                    let names = turn
                        .remote
                        .iter()
                        .map(|name| text::one_line(name))
                        .collect::<Vec<_>>();
                    lines.muted(&tr_args(
                        "uia_local.turn_remote",
                        "Sources on other devices: {names}",
                        &[("names", &names.join(" · "))],
                    ));
                }
            }
        }
        lines.gap();
    }
    for own in &chat.own {
        lines.title(you);
        lines.text(&own.question);
        if !own.records.is_empty() {
            let names = own.records.iter().map(text::record_use).collect::<Vec<_>>();
            lines.muted(&used_records(&names));
        }
        match &own.state {
            OwnState::Sending => lines.state(text::wait(Wait::Confirming)),
            OwnState::Answered {
                text: answer,
                stored,
                forgotten,
            } => {
                lines.title(&answer_title(screen, &own.processor));
                lines.text(answer);
                if !stored {
                    lines.muted(not_saved());
                }
                if *forgotten > 0 {
                    lines.state(&tr_args(
                        "uia_local.forgotten",
                        "The conversation became too long. Oldest questions that were dropped: {count}",
                        &[("count", &forgotten.to_string())],
                    ));
                }
            }
            OwnState::Used { answered, stored } => {
                lines.state(if *answered {
                    tr(
                        "uia_local.used_answered",
                        "This approval was already used and answered. Nothing was sent now.",
                    )
                } else {
                    tr(
                        "uia_local.used",
                        "This approval was already used, without a confirmed answer. Nothing was sent now.",
                    )
                });
                if !stored {
                    lines.muted(not_saved());
                }
            }
            OwnState::Unknown => lines.state(tr(
                "uia_local.unknown",
                "The outcome is unknown. The question may have been sent and is not sent again.",
            )),
        }
        lines.gap();
    }
    if !chat.picks.is_empty() {
        lines.title(tr(
            "uia_local.picks",
            "Your next question uses these memories:",
        ));
        for (index, pick) in chat.picks.iter().enumerate() {
            lines.text(&format!("{} {}", index + 1, text::record_use(pick)));
        }
    }
    if let Some(id) = &chat.previous {
        lines.title(tr(
            "uia_local.continues",
            "Your next question continues this one:",
        ));
        lines.text(chat.question(id).unwrap_or(id));
    }
}

fn used_records(names: &[String]) -> String {
    tr_args(
        "uia_local.turn_records",
        "Memories used: {names}",
        &[("names", &names.join(" · "))],
    )
}

fn not_saved() -> &'static str {
    tr("uia_local.not_saved", "This answer is not saved.")
}

fn summary(lines: &mut Lines, screen: &Screen) {
    lines.title(tr("uia_local.page_summary", "What applies now"));
    lines.gap();
    if let Some(mode) = screen.mode {
        lines.text(&tr_args(
            "uia_local.review_mode",
            "Mode: {mode}",
            &[("mode", text::mode_name(mode))],
        ));
        lines.muted(text::mode_line(mode));
    }
    lines.text(
        &screen
            .model
            .as_ref()
            .map_or_else(|| text::no_model().to_owned(), text::destination),
    );
    lines.gap();
    let Some(summary) = &screen.summary else {
        lines.state(not_loaded());
        return;
    };
    lines.text(&text::host_line(Some(summary)));
    lines.muted(match summary.definition {
        Definition::Installed => tr(
            "uia_local.definition_installed",
            "The assistant is installed on this device.",
        ),
        Definition::LastVerified(_) => tr(
            "uia_local.definition_verified",
            "The assistant lives on another device. This device uses what it verified last.",
        ),
    });
    if !screen.stored() {
        return;
    }
    lines.gap();
    let reads = summary
        .reads
        .iter()
        .map(|space| text::one_line(space))
        .collect::<Vec<_>>();
    if reads.is_empty() {
        lines.text(tr(
            "uia_local.summary_no_reads",
            "Spaces that questions may use: none",
        ));
    } else {
        lines.text(&tr_args(
            "uia_local.summary_reads",
            "Spaces that questions may use: {spaces}",
            &[("spaces", &reads.join(" · "))],
        ));
    }
    match &summary.writes {
        Some(space) => lines.text(&tr_args(
            "uia_local.summary_writes",
            "New memories go to: {space}",
            &[("space", &text::one_line(space))],
        )),
        None => lines.text(tr(
            "uia_local.summary_no_writes",
            "New memories have no space yet",
        )),
    }
    lines.text(&text::transcript(summary.transcript));
}

fn label(screen: &Screen, action: Action) -> String {
    match action {
        Action::Mode(mode) => text::mode_name(mode).to_owned(),
        Action::NewThread => tr("uia_local.row_new_thread", "New conversation").to_owned(),
        Action::NewSpace => tr("uia_local.row_new_space", "New space").to_owned(),
        Action::NewRecord => tr("uia_local.row_new_record", "New memory").to_owned(),
        Action::Thread(at) => screen
            .threads
            .as_ref()
            .and_then(|rows| rows.get(at))
            .map(text::thread_row)
            .unwrap_or_default(),
        Action::Space(at) => screen
            .spaces
            .as_ref()
            .and_then(|rows| rows.get(at))
            .map(text::space_row)
            .unwrap_or_default(),
        Action::Record(at) => screen
            .space
            .as_ref()
            .and_then(|space| space.rows.as_ref())
            .and_then(|rows| rows.get(at))
            .map(|row| text::record_row(row, Timestamp::now()))
            .unwrap_or_default(),
        Action::Pick if screen.picked() => {
            tr("uia_local.row_unpick", "Do not use in the next question").to_owned()
        }
        Action::Pick => tr("uia_local.row_pick", "Use in the next question").to_owned(),
        Action::Edit => tr("uia_local.row_edit", "Edit").to_owned(),
        Action::Forget => tr("uia_local.row_forget", "Forget").to_owned(),
        Action::Model(at) => screen
            .models
            .as_ref()
            .and_then(|models| models.get(at))
            .map(|model| {
                let mut row = text::destination(model);
                if matches!(model.place, Place::Api { .. }) {
                    row.push_str(" · ");
                    row.push_str(tr("uia_local.row_leaves", "Text leaves this device"));
                }
                if screen.model.as_ref() == Some(model) {
                    row.push_str(" · ");
                    row.push_str(tr("uia_local.row_chosen", "chosen"));
                }
                row
            })
            .unwrap_or_default(),
    }
}

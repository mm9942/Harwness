use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};

use super::{
    ActivityUpdate, Screen, clean,
    slots::live::{self, LiveLine},
};
use crate::i18n::{current_language, tr};

pub(in crate::hosted) fn paragraph(lines: Vec<Line<'_>>) -> Paragraph<'_> {
    Paragraph::new(lines).wrap(Wrap { trim: false })
}

pub(in crate::hosted) fn offset(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

impl Screen {
    /// Live line of the followed job. An expired status is never repeated.
    fn job_line(&self) -> Option<String> {
        Some(match self.activity.as_ref()? {
            ActivityUpdate::Checking => {
                tr("personal.job_reading", "Checking job status…").to_owned()
            }
            ActivityUpdate::Status { line, valid_until }
                if std::time::Instant::now() < *valid_until =>
            {
                clean(line)
            }
            _ => tr("personal.job_offline", "Job status unavailable · F8 Review").to_owned(),
        })
    }

    /// Fixed line under the pane header. It only repeats confirmed state:
    /// outside a conversation page the followed job is not known here.
    pub(super) fn activity_line(&self) -> Option<String> {
        if self.waiting || self.assistant.is_none() {
            return None;
        }
        let line = if let Some(job) = self.job_line() {
            job
        } else if !self.view.latest && self.view.submit_review.is_none() {
            return None;
        } else if !self.view.status.is_empty() {
            clean(&self.view.status)
        } else {
            tr(
                "commands.assistant.no_activity",
                "No followed background job · F8 Activity",
            )
            .to_owned()
        };
        Some(line.replace('\n', " "))
    }
}

#[cfg(test)]
pub(super) fn draw(frame: &mut Frame<'_>, screen: &mut Screen) {
    let area = frame.area();
    draw_in(frame, area, screen, false);
}

/// Draws only inside `area`. `embedded` adds the activity line and names the
/// keys that close the pane instead of the program.
pub(super) fn draw_in(frame: &mut Frame<'_>, area: Rect, screen: &mut Screen, embedded: bool) {
    let accent = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let muted = Style::default().fg(Color::Gray);
    if area.width < 18 || area.height < 10 {
        frame.render_widget(
            Paragraph::new(tr("personal.resize", "Enlarge window · Ctrl+Q"))
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let view = &screen.view;
    let sending = screen.sending();
    let composing = (view.submit_review.is_some() || screen.editor.is_some() || sending)
        && screen.confirmation.is_none();
    let input_height = if composing && screen.editor.is_some() {
        (area.height / 2).clamp(4, 16)
    } else if composing {
        4
    } else {
        0
    };
    let footer_height = if area.height >= 17 { 3 } else { 1 };
    let status_height = if screen.confirmation.is_some() { 3 } else { 2 };
    // A very low pane keeps its rows for the conversation.
    let strip_height = u16::from(embedded && area.height >= 12);
    let boxes = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2 + strip_height),
            Constraint::Min(1),
            Constraint::Length(status_height),
            Constraint::Length(input_height),
            Constraint::Length(footer_height),
        ])
        .split(area);
    let title = if screen.waiting {
        tr("personal.loading", "Personal UIA · Waiting for reply").to_owned()
    } else {
        clean(&view.title)
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(title, accent),
            Line::styled(clean(&view.subtitle), muted),
        ]),
        Rect {
            height: boxes[0].height.min(2),
            ..boxes[0]
        },
    );
    let strip = if strip_height > 0 && boxes[0].height > 2 {
        screen.activity_line()
    } else {
        None
    };
    if let Some(line) = &strip {
        frame.render_widget(
            Paragraph::new(line.as_str()).style(Style::default().fg(Color::Yellow)),
            Rect {
                y: boxes[0].y + 2,
                height: 1,
                ..boxes[0]
            },
        );
    }

    let width = boxes[1].width.max(1);
    let mut lines = Vec::new();
    for row in &view.rows {
        let safe = clean(row);
        for (index, line) in safe.split('\n').enumerate() {
            if index == 0
                && let Some((name, body)) = line.split_once("  ·  ")
            {
                lines.push(Line::from(vec![
                    Span::styled(name.to_owned(), accent),
                    Span::raw("  "),
                    Span::raw(body.to_owned()),
                ]));
            } else {
                lines.push(Line::raw(line.to_owned()));
            }
        }
        lines.push(Line::raw(""));
    }
    if let Some(update) = &screen.live {
        // Already cleaned. Saved messages above are the only transcript.
        for (kind, text) in live::lines(current_language(), update, sending) {
            let style = match kind {
                LiveLine::Label => accent,
                LiveLine::Text => Style::default(),
                LiveLine::State => Style::default().fg(Color::Yellow),
                LiveLine::Gap | LiveLine::Key => muted,
            };
            lines.extend(
                text.split('\n')
                    .map(|line| Line::styled(line.to_owned(), style)),
            );
        }
    }
    let mut focus = None;
    for (index, item) in view.options.iter().enumerate() {
        let chosen = index == screen.selected;
        if chosen {
            focus = Some(paragraph(lines.clone()).line_count(width));
        }
        let prefix = if chosen { "› " } else { "  " };
        let style = if chosen { accent } else { muted };
        lines.push(Line::styled(
            format!("{prefix}{}", clean(&item.label)),
            style,
        ));
    }
    for (index, line) in screen.fact_lines().into_iter().enumerate() {
        lines.push(Line::styled(line, if index == 0 { accent } else { muted }));
    }
    if let Some((prompt, _)) = &screen.confirmation {
        focus = None;
        lines = vec![
            Line::styled(clean(&view.title), accent),
            Line::raw(clean(&view.subtitle)),
            Line::raw(""),
        ];
        lines.extend(
            clean(prompt)
                .split('\n')
                .map(|line| Line::raw(line.to_owned())),
        );
    }
    let body = paragraph(lines);
    let visible = usize::from(boxes[1].height);
    screen.page_step = visible.saturating_sub(1).max(1);
    screen.maximum = body.line_count(width).saturating_sub(visible);
    screen.scroll = screen.scroll.min(screen.maximum);
    if let Some(position) = focus
        && screen.focus_changed
    {
        screen.scroll = position.saturating_sub(visible / 2).min(screen.maximum);
        screen.focus_changed = false;
    }
    frame.render_widget(body.scroll((offset(screen.scroll), 0)), boxes[1]);
    screen.reviewed_end =
        screen.confirmation.is_some() && screen.scroll == screen.maximum && visible > 0;

    // Here Ctrl+Q closes the pane, not the program.
    let pane_keys = tr(
        "commands.assistant.compact",
        "F1 Inbox · F2 Choose · F5 Chat · Ctrl+Q Close",
    );
    let shortcuts = if embedded && boxes[4].height == 1 {
        pane_keys
    } else if embedded {
        tr(
            "commands.assistant.shortcuts",
            "F1 Inbox · F2 Choose · F3 Model · F4 Access · F5 Chat · F6 Older · F7 Receipt · F8 Job · F9 Persona · F10 Preview · F11 Pause · F12 Clear selection · Ctrl+E Setup · Ctrl+N Notebook · Ctrl+T Schedules · ↑↓ Select · PgUp/PgDn Scroll · Ctrl+Q Close pane",
        )
    } else if boxes[4].height == 1 {
        tr(
            "personal.compact",
            "F1 Inbox · F2 Choose · F5 Chat · Ctrl+Q",
        )
    } else {
        tr(
            "personal.shortcuts",
            "F1 Inbox · F2 Choose · F3 Model · F4 Access · F5 Chat · F6 Older · F7 Receipt · F8 Job · F9 Persona · F10 Preview · F11 Pause · F12 Clear selection · Ctrl+E Setup · Ctrl+N Notebook · Ctrl+T Schedules · ↑↓ Select · PgUp/PgDn Scroll · Ctrl+Q Quit",
        )
    };
    let notice = if screen.confirmation.is_some() {
        if screen.scroll == screen.maximum {
            tr("personal.confirm", "Y Confirm · Esc Cancel").to_owned()
        } else {
            tr("personal.scroll", "↓ Review to the end · Esc Cancel").to_owned()
        }
    } else if !screen.hint.is_empty() {
        screen.hint.clone()
    } else if screen.picker.is_some() {
        tr(
            "personal.artifact_hint",
            "Local path · ← → Type · Enter Continue · Esc Cancel",
        )
        .to_owned()
    } else if strip.is_none()
        && let Some(job) = screen.job_line()
    {
        job
    } else {
        let status = if embedded && screen.failed {
            pane_keys.to_owned()
        } else {
            clean(&view.status)
        };
        // Do not print the same short text twice.
        if (strip.as_ref() == Some(&status) || (embedded && status == shortcuts))
            && crate::status_line::display_width(&status) <= usize::from(area.width)
        {
            String::new()
        } else {
            status
        }
    };
    frame.render_widget(
        Paragraph::new(notice)
            .style(Style::default().fg(Color::Yellow))
            .wrap(Wrap { trim: false }),
        boxes[2],
    );

    if composing {
        let label = if sending {
            tr(
                "uia_live.draft_kept",
                "Your draft stays here until the reply has ended.",
            )
        } else if let Some(picker) = &screen.picker {
            picker.label()
        } else if let Some(editor) = &screen.editor {
            editor.prompt()
        } else if screen.document {
            tr(
                "personal.artifact_review",
                "Enter Review message · Ctrl+J New line",
            )
        } else if screen.reader.is_some() {
            tr(
                "personal.artifact_open",
                "Ctrl+A Local document · Enter Send · Ctrl+J New line",
            )
        } else {
            tr("personal.compose", "Message · Enter Send · Ctrl+J New line")
        };
        let prompt = Block::default().borders(Borders::TOP).title(label);
        let rect = prompt.inner(boxes[3]);
        frame.render_widget(prompt, boxes[3]);
        let (before, after) = if let Some(picker) = &screen.picker {
            (clean(&picker.path), String::new())
        } else {
            (
                clean(&screen.draft[..screen.cursor]),
                clean(&screen.draft[screen.cursor..]),
            )
        };
        let mut content = before
            .split('\n')
            .map(|s| Line::raw(s.to_owned()))
            .collect::<Vec<_>>();
        let mut tail = after.split('\n');
        if let Some(last) = content.last_mut() {
            last.push_span(Span::styled("▏", accent));
        }
        let y = paragraph(content.clone())
            .line_count(rect.width.max(1))
            .saturating_sub(usize::from(rect.height));
        if let Some(last) = content.last_mut() {
            last.push_span(Span::raw(tail.next().unwrap_or_default().to_owned()));
        }
        content.extend(tail.map(|s| Line::raw(s.to_owned())));
        frame.render_widget(paragraph(content).scroll((offset(y), 0)), rect);
    }
    frame.render_widget(
        Paragraph::new(shortcuts)
            .style(muted)
            .wrap(Wrap { trim: true }),
        boxes[4],
    );
}

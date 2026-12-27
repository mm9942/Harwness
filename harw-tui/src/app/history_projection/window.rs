//! Ratatui port for the current frame. Reuse only the height of unchanged
//! canonical cells until they intersect the viewport. Mutable cells, agent
//! homes and transient previews are measured from their current native lines.
use std::collections::VecDeque;

use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::super::{
    ChatApp, Wrap,
    live_slots::{LiveSlotProjection, Piece, SegmentGeometry, SegmentId},
};
use super::{CellId, Projection, Theme};
use crate::chat_scroll::CellAnchor;

// Metadata only. Keep a larger window than the rendered content cache so
// older immutable answers can leave the viewport without repeated parsing.
const HEIGHT_WINDOW: usize = 4096;

enum Body {
    Native(Paragraph<'static>),
    Deferred(CellId),
}

struct Band {
    start: usize,
    end: usize,
    body: Body,
}

struct Window<'a> {
    app: &'a ChatApp,
    area: Rect,
    theme: Theme,
    geometry: Option<SegmentGeometry>,
    anchor: Option<CellAnchor>,
    anchor_top: Option<usize>,
    bands: VecDeque<Band>,
    total: usize,
}

impl Projection {
    fn height(&self, id: CellId, width: u16, theme: Theme) -> Option<usize> {
        #[cfg(test)]
        if self.bypass {
            return None;
        }
        let heights = self.heights.try_borrow().ok()?;
        let &(w, t, rows) = heights.get(&id)?;
        ((w, t) == (width, theme)).then_some(rows)
    }

    fn remember(&self, id: CellId, count: usize, width: u16, theme: Theme, rows: usize) {
        let start = count.saturating_sub(HEIGHT_WINDOW);
        if id.0 >= start
            && id.0 < count
            && let Ok(mut heights) = self.heights.try_borrow_mut()
        {
            while heights
                .first_key_value()
                .is_some_and(|(key, _)| key.0 < start)
            {
                heights.pop_first();
            }
            heights.insert(id, (width, theme, rows));
        }
    }
}

fn paragraph(lines: Vec<Line<'static>>) -> Paragraph<'static> {
    Paragraph::new(lines).wrap(Wrap { trim: false })
}

// Ratatui 0.29 adds scroll + height and evaluates area.top() + y before
// subtracting scroll. When scrolling within a band, its rect starts at the
// viewport origin. The last addressed row is one less than the row count.
fn native_limit(y: u16) -> usize {
    usize::from(u16::MAX - y.saturating_sub(1))
}

/// A single logical line beyond the native scroll range has no safe line
/// boundary for pagination. Hard-wrap it without stripping whitespace,
/// combining different spans or breaking extended graphemes within a span.
fn overflow_rows(line: &Line<'_>, width: usize, mut emit: impl FnMut(Line<'static>)) {
    let empty = || Line {
        style: line.style,
        alignment: line.alignment,
        spans: Vec::new(),
    };
    let mut row = empty();
    let mut used = 0usize;
    for span in &line.spans {
        let text = span.content.as_ref();
        let mut start = 0;
        for (index, grapheme) in text.grapheme_indices(true) {
            let columns = grapheme.width();
            if used > 0 && used.saturating_add(columns) > width {
                if start < index {
                    row.spans
                        .push(Span::styled(text[start..index].to_owned(), span.style));
                }
                emit(std::mem::replace(&mut row, empty()));
                start = index;
                used = 0;
            }
            used = used.saturating_add(columns);
        }
        if start < text.len() {
            row.spans
                .push(Span::styled(text[start..].to_owned(), span.style));
        }
    }
    if !row.spans.is_empty() {
        emit(row);
    }
}

impl<'a> Window<'a> {
    fn new(app: &'a ChatApp, area: Rect, theme: Theme) -> Self {
        let scroll = &app.viewport.scroll;
        // The compiler emits every canonical cell, even an empty cell or
        // the home of a live agent. Reject an obsolete index up front.
        let anchor = scroll
            .anchor()
            .filter(|a| !scroll.is_following() && a.cell.0 < app.conversation.cells.len());
        Self {
            app,
            area,
            theme,
            geometry: (!scroll.is_following()).then(SegmentGeometry::default),
            anchor,
            anchor_top: None,
            bands: VecDeque::new(),
            total: 0,
        }
    }

    fn canonical(&self, id: CellId) -> Vec<Line<'static>> {
        let chat = &self.app.conversation;
        chat.projection.lines(
            id,
            chat.cells.len(),
            chat.cells[id.0].as_ref(),
            self.area.width,
            self.theme,
        )
    }

    fn push(&mut self, piece: Piece) {
        match piece {
            Piece::Canonical(id) => {
                let app = self.app;
                let chat = &app.conversation;
                let stable = chat.cells[id.0].immutable_source_len().is_some();
                if stable
                    && let Some(rows) = chat.projection.height(id, self.area.width, self.theme)
                    && rows <= native_limit(self.area.y)
                {
                    self.record(Some(id), rows, Body::Deferred(id));
                    return;
                }
                let lines = self.canonical(id);
                let start = self.total;
                let reusable = self.native(Some(id), lines);
                let rows = self.total.saturating_sub(start);
                if stable && reusable {
                    chat.projection.remember(
                        id,
                        chat.cells.len(),
                        self.area.width,
                        self.theme,
                        rows,
                    );
                }
            }
            Piece::Ready(segment) => {
                let cell = match segment.id {
                    SegmentId::Cell(id) => Some(id),
                    _ => None,
                };
                self.native(cell, segment.lines);
            }
        }
    }

    /// Only a single, unmodified paragraph can be replayed as a deferred band.
    fn native(&mut self, cell: Option<CellId>, lines: Vec<Line<'static>>) -> bool {
        // Byte size only selects smaller measurement batches. It cannot
        // decide whether an individual line needs a different layout.
        let limit = native_limit(self.area.y);
        let budget = lines
            .iter()
            .flat_map(|line| &line.spans)
            .fold(lines.len(), |n, span| n.saturating_add(span.content.len()));
        if budget > limit / 2 && lines.len() > 1 {
            let mut lines = lines;
            let second = lines.split_off(lines.len() / 2);
            self.native(cell, lines);
            self.native(None, second);
            return false;
        }
        if budget > limit / 2
            && let Some(line) = lines.first()
        {
            // Measure the original span boundaries without cloning the text.
            let spans: Vec<_> = line
                .spans
                .iter()
                .map(|s| Span::raw(s.content.as_ref()))
                .collect();
            let rows = Paragraph::new(Line::from(spans))
                .wrap(Wrap { trim: false })
                .line_count(self.area.width);
            if rows <= limit {
                self.record(cell, rows, Body::Native(paragraph(lines)));
                return true;
            }
            let mut anchor = cell;
            let mut batch = Vec::new();
            overflow_rows(line, usize::from(self.area.width), |row| {
                batch.push(row);
                if batch.len() == limit.min(256) {
                    let widget = Paragraph::new(std::mem::take(&mut batch));
                    self.record(anchor.take(), limit.min(256), Body::Native(widget));
                }
            });
            if !batch.is_empty() {
                self.record(anchor, batch.len(), Body::Native(Paragraph::new(batch)));
            }
            return false;
        }
        let widget = paragraph(lines);
        let rows = widget.line_count(self.area.width);
        self.record(cell, rows, Body::Native(widget));
        true
    }

    fn record(&mut self, cell: Option<CellId>, rows: usize, body: Body) {
        let start = self.total;
        self.total = start.saturating_add(rows);
        if let Some(geometry) = &mut self.geometry {
            geometry.record(cell, start);
        }
        if let Some(anchor) = self.anchor
            && cell == Some(anchor.cell)
        {
            self.anchor_top = Some(start.saturating_add(anchor.line));
        }
        let visible = usize::from(self.area.height);
        if rows == 0
            || self
                .anchor_top
                .is_some_and(|top| start >= top.saturating_add(visible))
        {
            return;
        }
        self.bands.push_back(Band {
            start,
            end: self.total,
            body,
        });
        // ChatScroll::sync_anchor keeps at least one row below an anchored
        // view. Its final top is min(anchor_top, total - visible - 1),
        // saturating at zero. Until the anchor arrives it must start at or
        // after this prefix. A fresh manual scroll has no anchor yet, so
        // preserve its complete first measurement for sync_layout.
        let tail = self.total.saturating_sub(visible);
        let earliest = if self.geometry.is_none() {
            tail
        } else if self.anchor.is_some() {
            tail.saturating_sub(1)
                .min(self.anchor_top.unwrap_or(usize::MAX))
        } else {
            return;
        };
        while self.bands.front().is_some_and(|band| band.end <= earliest) {
            self.bands.pop_front();
        }
    }

    fn draw(mut self, frame: &mut Frame<'_>) {
        let viewport = &self.app.viewport;
        let visible = usize::from(self.area.height);
        // Paint and input routing share one full transcript measurement.
        let mut back = viewport.measure_history(self.total, self.area.height, self.area.width);
        if let Some(geometry) = &self.geometry {
            back = viewport.scroll.sync_anchor(
                self.total,
                visible,
                |anchor| geometry.resolve(anchor),
                |top| geometry.locate(top),
            );
        }
        let top = self.total.saturating_sub(visible).saturating_sub(back);
        let bottom = top.saturating_add(visible);
        while let Some(band) = self.bands.pop_front() {
            if band.start >= bottom {
                break;
            }
            let first = band.start.max(top);
            let end = band.end.min(bottom);
            if first >= end {
                continue;
            }
            let widget = match band.body {
                Body::Native(widget) => widget,
                Body::Deferred(id) => paragraph(self.canonical(id)),
            };
            let mut rect = self.area;
            rect.y = rect.y.saturating_add(u16::try_from(first - top).unwrap_or_default());
            rect.height = u16::try_from(end - first).unwrap_or_default();
            // All native and deferred bands have been checked for this y.
            let scroll = u16::try_from(first - band.start).unwrap_or_default();
            frame.render_widget(widget.scroll((scroll, 0)), rect);
        }
    }
}

pub(in crate::app) fn paint(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &ChatApp,
    projection: &LiveSlotProjection,
    theme: Theme,
) {
    let mut window = Window::new(app, area, theme);
    app.visit_history(projection, area.width, theme, area.height, |piece| {
        window.push(piece)
    });
    window.draw(frame);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{tests::test_chat_app, ui_reducer::UiEvent};
    use crate::history_cell::HistoryCell;
    use crate::test_support::{TestResult, ctx, display_buffer_text};
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Debug)]
    struct Counted(Arc<AtomicUsize>);

    impl HistoryCell for Counted {
        fn immutable_source_len(&self) -> Option<usize> {
            Some(10)
        }

        fn display_lines(&self, _: u16, _: Theme) -> Vec<Line<'static>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            vec![Line::raw("first-cell")]
        }
    }

    fn draw(app: &ChatApp, width: u16) -> TestResult<String> {
        let mut term = Terminal::new(TestBackend::new(width, 3)).map_err(ctx("terminal"))?;
        let slots = LiveSlotProjection::default();
        term.draw(|frame| {
            let area = frame.area();
            paint(frame, area, app, &slots, Theme::Dark);
        }).map_err(ctx("paint"))?;
        Ok(display_buffer_text(term.backend().buffer()))
    }

    #[test]
    fn anchored_bands_keep_virtual_rows_across_growth_and_shrink() -> TestResult {
        let mut app = test_chat_app()?;
        app.push_lines(vec![Line::raw("anchor")]);
        let mut term = Terminal::new(TestBackend::new(16, 3)).map_err(ctx("terminal"))?;
        // Old top is ten rows into the virtual content after cell zero.
        // Vary the new prefix, including an anchor near a shrinking tail.
        for (prefix, total) in [(0usize, 3usize), (0, 6), (5, 18), (20, 30), (90, 500)] {
            let scroll = &mut app.viewport.scroll;
            scroll.force_follow();
            scroll.sync_layout(100, 3, 16);
            scroll.scroll_up(87, 100, 3);
            scroll.sync_anchor(
                100,
                3,
                |_| None,
                |line| Some(CellAnchor { cell: CellId(0), line }),
            );
            let mut window = Window::new(&app, Rect::new(0, 0, 16, 3), Theme::Dark);
            for row in 0..total {
                let id = (row == prefix).then_some(CellId(0));
                window.native(id, vec![Line::raw(format!("row-{row}"))]);
                assert!(window.bands.len() <= 4, "unbounded frame at {row}");
            }
            term.draw(|frame| window.draw(frame))
                .map_err(ctx("anchored draw"))?;
            let screen = display_buffer_text(term.backend().buffer());
            let top = (prefix + 10).min(total.saturating_sub(4));
            let expected: Vec<_> = (top..top + 3).map(|i| format!("row-{i}")).collect();
            assert_eq!(
                screen.lines().map(str::trim_end).collect::<Vec<_>>(),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn offscreen_answer_outside_line_cache_is_lazy_until_scroll_or_resize() -> TestResult {
        let mut app = test_chat_app()?;
        let calls = Arc::new(AtomicUsize::new(0));
        app.push_cell(Box::new(Counted(calls.clone())));
        for _ in 0..super::super::WINDOW {
            app.push_lines(vec![Line::raw("tail")]);
        }
        for _ in 0..3 {
            assert!(!draw(&app, 40)?.contains("first-cell"));
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        app.viewport.scroll.jump_to_top_measured();
        assert!(draw(&app, 40)?.contains("first-cell"));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(draw(&app, 41)?.contains("first-cell"));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        app.dispatch_ui(UiEvent::ClearTranscript);
        assert!(app.conversation.projection.heights.borrow().is_empty());
        assert!(app.viewport.scroll.is_following());
        Ok(())
    }

    #[test]
    fn height_index_expires_and_never_crosses_geometry_or_theme() {
        let cache = Projection::default();
        for index in 0..=HEIGHT_WINDOW {
            cache.remember(CellId(index), index + 1, 42, Theme::Dark, 7);
        }
        assert_eq!(cache.heights.borrow().len(), HEIGHT_WINDOW);
        assert_eq!(cache.height(CellId(0), 42, Theme::Dark), None);
        let last = CellId(HEIGHT_WINDOW);
        assert_eq!(cache.height(last, 42, Theme::Dark), Some(7));
        assert_eq!(cache.height(last, 41, Theme::Dark), None);
        assert_eq!(cache.height(last, 42, Theme::Light), None);
    }

    #[test]
    fn wide_history_and_live_continuation_keep_native_indentation() -> TestResult {
        use crate::app::ui_reducer::Preview;

        let text = format!("    TOP {}", "x".repeat(33_000));
        for live in [false, true] {
            let mut app = test_chat_app()?;
            let lines = if live {
                let delta = format!("intro\n{text}");
                app.dispatch_ui(UiEvent::Preview(Preview::Text(&delta)));
                vec![
                    Line::raw("● intro"),
                    Line::raw(format!("  {text}")),
                    Line::raw("  ▍"),
                ]
            } else {
                app.push_lines(vec![Line::raw(text.clone())]);
                vec![Line::raw(text.clone())]
            };
            let mut reference = Terminal::new(TestBackend::new(20, 3)).map_err(ctx("reference"))?;
            reference
                .draw(|frame| frame.render_widget(paragraph(lines), frame.area()))
                .map_err(ctx("native wrap"))?;
            let _ = draw(&app, 20)?;
            app.viewport.scroll.jump_to_top_measured();
            let top = draw(&app, 20)?;
            assert_eq!(top, display_buffer_text(reference.backend().buffer()));
            let indent = top
                .lines()
                .nth(usize::from(live))
                .and_then(|s| s.find("TOP"));
            assert_eq!(indent, Some(if live { 6 } else { 4 }));
            if live {
                app.dispatch_ui(UiEvent::Preview(Preview::Text("\nnew tail")));
                assert_eq!(draw(&app, 20)?, top);
                app.viewport.scroll.jump_to_bottom();
                assert!(draw(&app, 20)?.contains("new tail"));
            }
        }
        Ok(())
    }

    #[test]
    fn overflow_preserves_indentation_graphemes_and_span_styles() {
        use ratatui::style::{Color, Style};

        let accent = Style::default().fg(Color::Cyan);
        let line = Line::from(vec![
            Span::raw("  A"),
            Span::styled(" e\u{301}界  ", accent),
            Span::raw("Z"),
        ]);
        let mut rows = Vec::new();
        overflow_rows(&line, 4, |row| rows.push(row));
        assert_eq!(
            rows,
            [
                Line::from(vec![Span::raw("  A"), Span::styled(" ", accent)]),
                Line::from(vec![Span::styled("e\u{301}界 ", accent)]),
                Line::from(vec![Span::styled(" ", accent), Span::raw("Z")]),
            ]
        );
    }

    #[test]
    fn last_safe_scroll_at_nonzero_origin_and_true_single_line_overflow() -> TestResult {
        let mut app = test_chat_app()?;
        let limit = native_limit(4);
        assert_eq!(limit, 65_532);
        let mut term = Terminal::new(TestBackend::new(1, 6)).map_err(ctx("terminal"))?;
        for count in [limit, usize::from(u16::MAX) + 8] {
            app.dispatch_ui(UiEvent::ClearTranscript);
            let prefix = if count == limit { "ABC" } else { "  A" };
            app.push_lines(vec![Line::raw(format!("{prefix}{}YZ", "x".repeat(count - 5)))]);
            let slots = LiveSlotProjection::default();
            term.draw(|frame| {
                paint(frame, Rect::new(0, 4, 1, 2), &app, &slots, Theme::Dark);
            })
            .map_err(ctx("tail at nonzero origin"))?;
            assert_eq!(term.backend().buffer()[(0, 4)].symbol(), "Y");
            assert_eq!(term.backend().buffer()[(0, 5)].symbol(), "Z");
            if count > limit {
                app.viewport.scroll.jump_to_top_measured();
                assert_eq!(draw(&app, 1)?, " \n \nA\n");
            }
        }
        Ok(())
    }

    #[test]
    fn long_history_routes_idle_keys_busy_keys_and_mouse_above_u16() -> TestResult {
        use crate::app::{BusyKeyOutcome, handle_busy_event, key_routing::handle_key};
        use crate::events::harw_event_channel;
        use crate::tui_event::TuiEvent;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};

        let mut app = test_chat_app()?;
        let (bus, _receiver) = harw_event_channel();
        let total = usize::from(u16::MAX) + 5;
        let mut rows = vec![Line::raw("first"), Line::default(), Line::default()];
        rows.push(Line::raw("second page"));
        rows.resize(total - 1, Line::default());
        rows.push(Line::raw("latest"));
        app.push_lines(rows);
        assert!(draw(&app, 20)?.contains("latest"));
        assert_eq!(app.last_history_total_lines(), total);
        let visible = usize::from(app.last_history_visible_rows());
        assert_eq!(visible, 3);

        let home = KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL);
        assert!(handle_key(&mut app, home, &bus));
        assert_eq!(app.viewport.scroll.offset(), total - visible);
        assert!(draw(&app, 20)?.starts_with("first"));
        let page = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        assert!(handle_key(&mut app, page, &bus));
        assert!(draw(&app, 20)?.starts_with("second page"));
        let wheel = TuiEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(handle_busy_event(&mut app, wheel), BusyKeyOutcome::Redraw);
        assert_eq!(app.viewport.scroll.offset(), total - visible);
        assert!(draw(&app, 20)?.starts_with("first"));

        let end = KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL);
        assert!(handle_key(&mut app, end, &bus));
        assert!(app.viewport.scroll.is_following());
        assert_eq!(
            handle_busy_event(&mut app, TuiEvent::Key(home)),
            BusyKeyOutcome::Redraw
        );
        assert_eq!(app.viewport.scroll.offset(), total - visible);
        app.interaction.input.insert_str("draft");
        assert!(handle_key(&mut app, end, &bus));
        assert!(draw(&app, 20)?.contains("latest"));
        assert_eq!(app.interaction.input.text(), "draft");
        Ok(())
    }

    #[test]
    fn long_native_cell_keeps_the_true_tail_visible() -> TestResult {
        let mut app = test_chat_app()?;
        let mut lines = vec![Line::default(); usize::from(u16::MAX) + 8];
        lines.push(Line::raw("true-tail"));
        app.push_lines(lines);
        assert!(draw(&app, 20)?.contains("true-tail"));
        Ok(())
    }
}

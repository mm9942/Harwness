//! Ratatui port for the current frame. Reuse only the height of unchanged
//! canonical cells until they intersect the viewport. Mutable cells, agent
//! homes and transient previews are measured from their current native lines.
use std::collections::VecDeque;

use ratatui::{Frame, layout::Rect, text::Line, widgets::Paragraph};

use super::super::{
    ChatApp, Wrap,
    live_slots::{LiveSlotProjection, Piece, SegmentGeometry, SegmentId},
};
use super::{CellId, Projection, Theme};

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

impl Window<'_> {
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
        // Ratatui uses u16 scroll offsets. For very large native cells,
        // partition at logical lines. Only an individually oversized line
        // needs the existing grapheme-aware styled wrapper.
        const LIMIT: usize = u16::MAX as usize / 2;
        let budget = lines
            .iter()
            .flat_map(|line| &line.spans)
            .fold(lines.len(), |n, span| n.saturating_add(span.content.len()));
        if budget > LIMIT && lines.len() > 1 {
            let mut lines = lines;
            let second = lines.split_off(lines.len() / 2);
            self.native(cell, lines);
            self.native(None, second);
            return false;
        }
        if budget > LIMIT && lines.first().is_some_and(|line| line.width() > LIMIT) {
            let mut anchor = cell;
            for line in lines {
                let wrapped = crate::history_cell::wrap_styled(line, usize::from(self.area.width));
                for row in wrapped {
                    let widget = paragraph(vec![row]);
                    let height = widget.line_count(self.area.width);
                    self.record(anchor.take(), height, Body::Native(widget));
                }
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
            geometry.record(cell, start, rows);
        }
        if rows == 0 {
            return;
        }
        self.bands.push_back(Band {
            start,
            end: self.total,
            body,
        });
        if self.geometry.is_none() {
            // Following the tail. No later append can make a fully hidden
            // prefix visible again in this frame.
            let top = self.total.saturating_sub(usize::from(self.area.height));
            while self.bands.front().is_some_and(|band| band.end <= top) {
                self.bands.pop_front();
            }
        }
    }

    fn draw(mut self, frame: &mut Frame<'_>) {
        let viewport = &self.app.viewport;
        let visible = usize::from(self.area.height);
        // The existing input router records a u16 scroll range. Base paint
        // on the full height so new output remains visible past that range.
        let mut back = if let Ok(total) = u16::try_from(self.total) {
            viewport.measure_history(total, self.area.height, self.area.width)
        } else {
            // Preserve full growth and anchor coordinates in ChatScroll.
            // Key routing still has its existing u16 navigation limit.
            viewport.last_history_total_lines.set(u16::MAX);
            viewport.last_history_visible_rows.set(self.area.height);
            viewport
                .scroll
                .sync_layout(self.total, visible, self.area.width)
        };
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
            let scroll = u16::try_from(first - band.start)
                .unwrap_or(u16::MAX)
                .min(u16::MAX.saturating_sub(rect.bottom()));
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
    let mut window = Window {
        app,
        area,
        theme,
        geometry: (!app.viewport.scroll.is_following()).then(SegmentGeometry::default),
        bands: VecDeque::new(),
        total: 0,
    };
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
    fn long_native_cell_keeps_the_true_tail_visible() -> TestResult {
        let mut app = test_chat_app()?;
        let mut lines = vec![Line::default(); usize::from(u16::MAX) + 8];
        lines.push(Line::raw("true-tail"));
        app.push_lines(lines);
        assert!(draw(&app, 20)?.contains("true-tail"));
        Ok(())
    }
}

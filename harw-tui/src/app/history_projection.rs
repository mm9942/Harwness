//! Conversation-local Ratatui projection. Canonical CellId is append-only
//! within one transcript. ClearTranscript drops this window before ID reuse.
//! Virtual slots, mutable agents, tools and live previews never enter it.

mod window;

pub(super) use window::paint;

use std::cell::RefCell;
use std::collections::BTreeMap;

use ratatui::text::Line;

use crate::chat_scroll::CellId;
use crate::history_cell::HistoryCell;
use crate::style::Theme;

// Only the last N canonical positions qualify. An LRU would thrash on every
// front-to-back traversal of a transcript longer than its capacity.
const WINDOW: usize = 64;
const SOURCE_BYTES: usize = 8 * 1024;
const LINE_LIMIT: usize = 128;
const SPAN_LIMIT: usize = 384;
const TEXT_BYTES: usize = 16 * 1024;

struct Prepared {
    width: u16,
    theme: Theme,
    lines: Vec<Line<'static>>,
}

#[derive(Default)]
pub(super) struct Projection {
    #[cfg(test)]
    bypass: bool,
    entries: RefCell<BTreeMap<CellId, Prepared>>,
    heights: RefCell<BTreeMap<CellId, (u16, Theme, usize)>>,
}

impl Projection {
    /// Use the same native renderer for all misses and unsupported cells.
    /// No lock or borrow is held while invoking a HistoryCell.
    pub(super) fn lines(
        &self,
        id: CellId,
        count: usize,
        cell: &dyn HistoryCell,
        width: u16,
        theme: Theme,
    ) -> Vec<Line<'static>> {
        #[cfg(test)]
        if self.bypass {
            return cell.display_lines(width, theme);
        }
        let start = count.saturating_sub(WINDOW);
        if id.0 < start
            || id.0 >= count
            || !matches!(cell.immutable_source_len(), Some(n) if n <= SOURCE_BYTES)
        {
            return cell.display_lines(width, theme);
        }
        if let Ok(entries) = self.entries.try_borrow()
            && let Some(hit) = entries.get(&id)
            && (hit.width, hit.theme) == (width, theme)
        {
            return hit.lines.clone();
        }
        let lines = cell.display_lines(width, theme);
        if fits(&lines)
            && let Ok(mut entries) = self.entries.try_borrow_mut()
        {
            while entries
                .first_key_value()
                .is_some_and(|(key, _)| key.0 < start)
            {
                entries.pop_first();
            }
            entries.insert(
                id,
                Prepared {
                    width,
                    theme,
                    lines: lines.clone(),
                },
            );
        }
        lines
    }
}

fn fits(lines: &[Line<'static>]) -> bool {
    if lines.len() > LINE_LIMIT {
        return false;
    }
    let mut bytes = 0usize;
    for (index, span) in lines.iter().flat_map(|line| &line.spans).enumerate() {
        bytes = bytes.saturating_add(span.content.len());
        if index >= SPAN_LIMIT || bytes > TEXT_BYTES {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::{
        Role, Spinner, render_viewport,
        tests::test_chat_app,
        ui_reducer::{Preview, UiEvent},
    };
    use super::*;
    use crate::history_cell::{AssistantHistoryCell, UserHistoryCell};
    use crate::test_support::{TestResult, ctx, display_buffer_text};
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    #[derive(Debug, Default)]
    struct Counted(AtomicUsize);

    impl HistoryCell for Counted {
        fn immutable_source_len(&self) -> Option<usize> {
            Some(1)
        }

        fn display_lines(&self, width: u16, theme: Theme) -> Vec<Line<'static>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            vec![Line::raw(format!("{width} {theme:?}"))]
        }
    }

    #[test]
    fn only_changed_cells_compile_and_window_is_bounded() {
        let projection = Projection::default();
        let cell = Counted::default();
        for count in 1..=WINDOW * 2 {
            for index in count.saturating_sub(WINDOW)..count {
                projection.lines(CellId(index), count, &cell, 80, Theme::Dark);
            }
        }
        assert_eq!(cell.0.load(Ordering::Relaxed), WINDOW * 2);
        assert_eq!(projection.entries.borrow().len(), WINDOW);
        let last = CellId(WINDOW * 2 - 1);
        for (width, theme) in [(81, Theme::Dark), (81, Theme::Light)] {
            projection.lines(last, WINDOW * 2, &cell, width, theme);
        }
        assert_eq!(cell.0.load(Ordering::Relaxed), WINDOW * 2 + 2);
    }

    #[test]
    fn native_parity_on_resize_unicode_controls_and_fallback() {
        let projection = Projection::default();
        let cell = AssistantHistoryCell {
            source: "**日本語** e\u{301} 👩‍💻\n~~~rs\nlet a = 1;\n~~~\n\x1b]52;c;payload\x07".into(),
        };
        for width in [0, 1, 15, 80, 15] {
            for theme in [Theme::Light, Theme::Dark] {
                let expected = cell.display_lines(width, theme);
                for _ in 0..2 {
                    let actual = projection.lines(CellId(0), 1, &cell, width, theme);
                    assert_eq!(actual, expected);
                    assert!(
                        actual
                            .iter()
                            .flat_map(|l| &l.spans)
                            .all(|s| !s.content.contains(char::is_control)
                                && !s.content.contains("payload"))
                    );
                }
            }
        }
        let large = AssistantHistoryCell {
            source: "x".repeat(SOURCE_BYTES + 1),
        };
        let user = UserHistoryCell {
            text: "mutable".into(),
        };
        for cell in [&large as &dyn HistoryCell, &user] {
            assert_eq!(
                projection.lines(CellId(1), 2, cell, 80, Theme::Dark),
                cell.display_lines(80, Theme::Dark)
            );
        }
        assert_eq!(projection.entries.borrow().len(), 1);
        assert!(!fits(&vec![Line::raw("x"); LINE_LIMIT + 1]));
        assert!(!fits(&[Line::raw("a".repeat(TEXT_BYTES + 1))]));
        assert!(!fits(&[Line::from(vec![
            ratatui::text::Span::raw("a");
            SPAN_LIMIT + 1
        ])]));
    }

    #[test]
    fn real_viewport_resets_before_id_reuse() -> TestResult {
        let mut app = test_chat_app()?;
        let mut term = Terminal::new(TestBackend::new(100, 30)).map_err(ctx("terminal"))?;
        for text in ["old-cell", "new-cell"] {
            app.dispatch_ui(UiEvent::ClearTranscript);
            assert!(app.conversation.projection.entries.borrow().is_empty());
            app.push_line(Role::Assistant, text);
            for _ in 0..2 {
                term.draw(|frame| render_viewport(frame, &app, &Spinner::new(), None))
                    .map_err(ctx("viewport"))?;
                let screen = display_buffer_text(term.backend().buffer());
                assert!(screen.contains(text));
                if text == "new-cell" {
                    assert!(!screen.contains("old-cell"));
                }
            }
            assert_eq!(app.conversation.projection.entries.borrow().len(), 1);
        }
        Ok(())
    }

    // No production logging, user profile, network, model or timing threshold.
    #[test]
    #[ignore = "explicit synthetic timing run"]
    fn viewport_samples() -> TestResult {
        for history in [0, 32] {
            for retain in [false, true] {
                let mut app = test_chat_app()?;
                let mut term = Terminal::new(TestBackend::new(100, 30)).map_err(ctx("terminal"))?;
                for _ in 0..history {
                    app.push_line(Role::User, "fixture");
                    app.push_line(
                        Role::Assistant,
                        "## Answer\n**日本語** and e\u{301}\n~~~rs\nlet n = 1;\n~~~",
                    );
                }
                app.conversation.projection.bypass = !retain;
                let spinner = Spinner::new();
                let mut samples = Vec::new();
                for i in 0..101 {
                    let started = Instant::now();
                    app.dispatch_ui(UiEvent::Preview(Preview::Text("x")));
                    term.draw(|frame| render_viewport(frame, &app, &spinner, None))
                        .map_err(ctx("viewport"))?;
                    let elapsed = started.elapsed().as_micros();
                    if i == 0 {
                        eprintln!("pairs={history} retain={retain} first_draw_us={elapsed}");
                    } else {
                        samples.push(elapsed);
                    }
                }
                samples.sort_unstable();
                eprintln!(
                    "pairs={history} retain={retain} n=100 p50_us={} p95_us={}",
                    samples[49], samples[94]
                );
            }
        }
        Ok(())
    }
}

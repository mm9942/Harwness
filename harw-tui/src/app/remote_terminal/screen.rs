//! The remote terminal is drawn only as cells. No formatted VT output leaves the parser.

use harw_session_remote::terminal::TerminalSize;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

const SCROLLBACK_ROWS: usize = 512;

pub(super) fn parser(size: TerminalSize) -> vt100::Parser {
    vt100::Parser::new(size.rows, size.cols, SCROLLBACK_ROWS)
}

pub(super) fn render(screen: &vt100::Screen, area: Rect, output: &mut Buffer) {
    let (rows, cols) = screen.size();
    let width = cols.min(area.width);
    for y in 0..rows.min(area.height) {
        for x in 0..width {
            let Some(cell) = screen.cell(y, x) else {
                continue;
            };
            if cell.is_wide_continuation() || (cell.is_wide() && x + 1 == width) {
                continue;
            }
            let Some(target) = output.cell_mut((area.x + x, area.y + y)) else {
                continue;
            };
            target.set_style(style(cell));
            if cell.has_contents() {
                let contents = cell.contents();
                // The backend writes cell symbols with Print. No C0/C1 code
                // may reenter the host terminal control parser through it.
                if contents.chars().all(|c| !c.is_control()) {
                    target.set_symbol(&contents);
                }
            }
        }
    }
}

fn style(cell: &vt100::Cell) -> Style {
    let mut modifiers = Modifier::empty();
    modifiers.set(Modifier::BOLD, cell.bold());
    modifiers.set(Modifier::ITALIC, cell.italic());
    modifiers.set(Modifier::UNDERLINED, cell.underline());
    modifiers.set(Modifier::REVERSED, cell.inverse());
    Style::default()
        .fg(color(cell.fgcolor()))
        .bg(color(cell.bgcolor()))
        .add_modifier(modifiers)
}

fn color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_escape_strings_do_not_reach_the_host_draw_buffer() {
        let size = TerminalSize { rows: 4, cols: 40 };
        let mut parser = parser(size);
        for chunk in [
            b"\x1b]52;c;clip".as_slice(),
            b"board\x07\x1b]8;;https://example.invalid\x1b\\",
            b"\x1b]2;untrusted title\x07\x1bPfile=secret\x1b\\",
            b"\x1b[31mred\x1b[0m",
        ] {
            parser.process(chunk);
        }
        let area = Rect::new(0, 0, size.cols, size.rows);
        let mut output = Buffer::empty(area);
        render(parser.screen(), area, &mut output);
        let symbols: String = output.content.iter().map(|cell| cell.symbol()).collect();
        assert_eq!(symbols.trim_end(), "red");
        assert_eq!(output.content[0].fg, Color::Indexed(1));
    }

    #[test]
    fn alternate_screen_is_emulated_without_changing_the_host_screen() {
        let mut parser = parser(TerminalSize { rows: 3, cols: 8 });
        parser.process(b"shell\x1b[?1049h\x1b[HALT");
        assert!(parser.screen().alternate_screen());
        assert_eq!(
            parser
                .screen()
                .cell(0, 0)
                .map(vt100::Cell::contents)
                .as_deref(),
            Some("A")
        );
        parser.process(b"\x1b[?1049l");
        assert_eq!(parser.screen().contents(), "shell");
    }
}

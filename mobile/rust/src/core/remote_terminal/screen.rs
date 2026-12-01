//! VT parsing is local. Only cells, style and cursor metadata leave the parser.

const SCROLLBACK: usize = 200;

pub(super) struct VtBuffer {
    parser: vt100::Parser,
    pub(super) offset: u64,
}

pub(super) struct Projection {
    pub(super) lines: Vec<String>,
    pub(super) styles: Vec<Vec<MobileTerminalStyle>>,
    pub(super) application_cursor: bool,
    pub(super) scrollback: u16,
}

#[derive(Clone, uniffi::Record)]
pub struct MobileTerminalStyle {
    pub start: u32,
    pub end: u32,
    pub foreground: Option<u32>,
    pub background: Option<u32>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

impl MobileTerminalStyle {
    fn matching(&self, cell: &Self) -> bool {
        self.foreground == cell.foreground
            && self.background == cell.background
            && self.bold == cell.bold
            && self.italic == cell.italic
            && self.underline == cell.underline
            && self.inverse == cell.inverse
    }
}

impl VtBuffer {
    pub(super) fn new(rows: u16, cols: u16, offset: u64) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, SCROLLBACK),
            offset,
        }
    }

    pub(super) fn push(&mut self, offset: u64, bytes: &[u8]) -> bool {
        if offset != self.offset || bytes.is_empty() || bytes.len() > 16 * 1024 {
            return false;
        }
        let Some(next) = offset.checked_add(bytes.len() as u64) else {
            return false;
        };
        self.parser.process(bytes);
        self.offset = next;
        true
    }

    pub(super) fn gap(&mut self, from: u64, to: u64) -> bool {
        if self.offset != from || from >= to {
            return false;
        }
        let (rows, cols) = self.parser.screen().size();
        *self = Self::new(rows, cols, to);
        true
    }

    pub(super) fn resize(&mut self, rows: u16, cols: u16) {
        self.parser.set_size(rows, cols);
    }

    pub(super) fn scroll(&mut self, delta: i16) {
        let next = self
            .parser
            .screen()
            .scrollback()
            .saturating_add_signed(isize::from(delta));
        self.parser.set_scrollback(next.min(SCROLLBACK));
    }

    pub(super) fn project(&self) -> Projection {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let cursor =
            (!screen.hide_cursor() && screen.scrollback() == 0).then(|| screen.cursor_position());
        let mut lines = Vec::with_capacity(rows as usize);
        let mut styles = Vec::with_capacity(rows as usize);
        for row in 0..rows {
            let mut line = String::new();
            let mut spans: Vec<MobileTerminalStyle> = Vec::new();
            let mut utf16 = 0;
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let contents = cell.contents();
                let start = utf16;
                for character in contents
                    .chars()
                    .filter(|ch| !ch.is_control() && !invisible(*ch))
                {
                    line.push(character);
                    utf16 += character.len_utf16() as u32;
                }
                if start == utf16 {
                    line.push(' ');
                    utf16 += 1;
                }
                let at_cursor = cursor == Some((row, col))
                    || (cell.is_wide() && cursor == Some((row, col + 1)));
                let span = MobileTerminalStyle {
                    start,
                    end: utf16,
                    foreground: rgb(cell.fgcolor()),
                    background: rgb(cell.bgcolor()),
                    bold: cell.bold(),
                    italic: cell.italic(),
                    underline: cell.underline(),
                    inverse: cell.inverse() ^ at_cursor,
                };
                if let Some(previous) = spans.last_mut().filter(|previous| previous.matching(&span))
                {
                    previous.end = span.end;
                } else {
                    spans.push(span);
                }
            }
            lines.push(line);
            styles.push(spans);
        }
        Projection {
            lines,
            styles,
            application_cursor: screen.application_cursor(),
            scrollback: screen.scrollback() as u16,
        }
    }
}

fn invisible(ch: char) -> bool {
    matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
        '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

fn rgb(color: vt100::Color) -> Option<u32> {
    const ANSI: [u32; 16] = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x7f7f7f,
        0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    let (r, g, b) = match color {
        vt100::Color::Default => return None,
        vt100::Color::Rgb(r, g, b) => (r, g, b),
        vt100::Color::Idx(index @ 0..=15) => return Some(ANSI[index as usize]),
        vt100::Color::Idx(index @ 16..=231) => {
            let n = index - 16;
            let level = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
            (level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        vt100::Color::Idx(index) => {
            let gray = 8 + (index - 232) * 10;
            (gray, gray, gray)
        }
    };
    Some((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
}

#[cfg(test)]
#[path = "screen_tests.rs"]
mod tests;

//! VT parsing is local. Only cells, style and cursor metadata leave the parser.

use std::sync::Arc;

const SCROLLBACK: usize = 200;

pub(super) struct VtBuffer {
    parser: vt100::Parser,
    cached_rows: Vec<CachedRow>,
    // First output byte this parser has seen. Anything older is missing.
    origin: u64,
    pub(super) offset: u64,
}

pub(super) struct Projection {
    pub(super) rows: Vec<Arc<RowProjection>>,
    pub(super) application_cursor: bool,
    pub(super) scrollback: u16,
}

pub(super) struct TextRow {
    pub(super) output: Arc<RowProjection>,
    pub(super) wrapped: bool,
}

/// All rows the parser retains, oldest first and independent of later output.
pub(super) struct ScreenText {
    pub(super) rows: Vec<TextRow>,
    pub(super) first_row: u32,
    pub(super) visible_rows: u32,
    pub(super) alternate_screen: bool,
    pub(super) complete: bool,
}

struct CachedRow {
    cells: Vec<CachedCell>,
    cursor: Option<u16>,
    output: Arc<RowProjection>,
}

struct CachedCell {
    raw: Option<vt100::Cell>,
    // Ends in the sanitized row, including any replacement space.
    byte_end: u32,
    utf16_end: u32,
}

impl CachedRow {
    fn unchanged_text(&self, index: usize, cell: &vt100::Cell) -> Option<(&str, u32)> {
        let cached = self.cells.get(index)?;
        if cached.raw.as_ref() != Some(cell) {
            return None;
        }
        let (byte_start, utf16_start) = if index == 0 {
            (0, 0)
        } else {
            let previous = &self.cells[index - 1];
            (previous.byte_end, previous.utf16_end)
        };
        Some((
            &self.output.text[byte_start as usize..cached.byte_end as usize],
            cached.utf16_end - utf16_start,
        ))
    }
}

pub(super) struct RowProjection {
    pub(super) text: String,
    pub(super) styles: Vec<MobileTerminalStyle>,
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
            cached_rows: Vec::new(),
            origin: offset,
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

    pub(super) fn return_to_live(&mut self) -> bool {
        if self.parser.screen().scrollback() == 0 {
            return false;
        }
        self.parser.set_scrollback(0);
        true
    }

    pub(super) fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    pub(super) fn application_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    pub(super) fn alternate_screen(&self) -> bool {
        self.parser.screen().alternate_screen()
    }

    pub(super) fn scroll_input(&self, delta: i16, row: u16, col: u16) -> Option<Vec<u8>> {
        use vt100::{MouseProtocolEncoding, MouseProtocolMode};

        let screen = self.parser.screen();
        if screen.mouse_protocol_mode() == MouseProtocolMode::None {
            if !screen.alternate_screen() {
                return None;
            }
            // The conventional alternate-screen fallback sends cursor keys.
            let key = match (screen.application_cursor(), delta > 0) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1bOB",
                (false, true) => b"\x1b[A",
                (false, false) => b"\x1b[B",
            };
            return Some(key.repeat(usize::from(delta.unsigned_abs().min(32))));
        }
        let (rows, cols) = screen.size();
        let row = row.min(rows.saturating_sub(1)) + 1;
        let col = col.min(cols.saturating_sub(1)) + 1;
        let button = if delta > 0 { 64 } else { 65 };
        let event = match screen.mouse_protocol_encoding() {
            MouseProtocolEncoding::Sgr => format!("\x1b[<{button};{col};{row}M").into_bytes(),
            MouseProtocolEncoding::Default => {
                vec![
                    27,
                    b'[',
                    b'M',
                    (button + 32) as u8,
                    (col.min(223) + 32) as u8,
                    (row.min(223) + 32) as u8,
                ]
            }
            MouseProtocolEncoding::Utf8 => {
                let mut bytes = vec![27, b'[', b'M', (button + 32) as u8];
                for coordinate in [col, row] {
                    if let Some(value) = char::from_u32(u32::from(coordinate) + 32) {
                        bytes.extend_from_slice(value.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                }
                bytes
            }
        };
        Some(event.repeat(usize::from(delta.unsigned_abs().div_ceil(3).min(24))))
    }

    pub(super) fn project(&mut self) -> Projection {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let cursor =
            (!screen.hide_cursor() && screen.scrollback() == 0).then(|| screen.cursor_position());
        self.cached_rows.truncate(usize::from(rows));
        for row in 0..rows {
            let row_cursor = cursor
                .filter(|&(position, _)| position == row)
                .map(|(_, col)| col);
            let index = usize::from(row);
            if self.cached_rows.get(index).is_some_and(|cached| {
                cached.cursor == row_cursor
                    && cached.cells.len() == usize::from(cols)
                    && (0..cols)
                        .zip(&cached.cells)
                        .all(|(col, previous)| previous.raw.as_ref() == screen.cell(row, col))
            }) {
                continue;
            }
            let cached = project_row(screen, row, cols, row_cursor, self.cached_rows.get(index));
            if let Some(previous) = self.cached_rows.get_mut(index) {
                *previous = cached;
            } else {
                self.cached_rows.push(cached);
            }
        }
        Projection {
            rows: self
                .cached_rows
                .iter()
                .map(|row| row.output.clone())
                .collect(),
            application_cursor: screen.application_cursor(),
            scrollback: screen.scrollback() as u16,
        }
    }

    /// Copies every retained row once. The viewport and the row cache of the
    /// live projection stay as they are.
    pub(super) fn freeze(&mut self) -> ScreenText {
        let (visible_rows, _) = self.parser.screen().size();
        let alternate_screen = self.parser.screen().alternate_screen();
        let view = self.parser.screen().scrollback();
        // vt100 only exposes rows through its viewport and clamps the offset to
        // the rows it holds. An alternate screen holds none.
        self.parser.set_scrollback(SCROLLBACK);
        let history = self.parser.screen().scrollback();
        let mut rows = Vec::with_capacity(history + usize::from(visible_rows));
        let mut offset = history;
        loop {
            self.parser.set_scrollback(offset);
            let take = if offset == 0 {
                visible_rows
            } else {
                offset.min(usize::from(visible_rows)) as u16
            };
            let screen = self.parser.screen();
            rows.extend((0..take).map(|row| TextRow {
                output: project_row(screen, row, row_width(screen, row), None, None).output,
                wrapped: screen.row_wrapped(row),
            }));
            if offset == 0 {
                break;
            }
            offset -= usize::from(take);
        }
        self.parser.set_scrollback(view);
        ScreenText {
            rows,
            first_row: (history - view) as u32,
            visible_rows: u32::from(visible_rows),
            alternate_screen,
            // A full history may already have dropped rows.
            complete: !alternate_screen && self.origin == 0 && history < SCROLLBACK,
        }
    }
}

// History keeps the width it was printed with, whatever the grid is now.
fn row_width(screen: &vt100::Screen, row: u16) -> u16 {
    (0..u16::MAX)
        .take_while(|&col| screen.cell(row, col).is_some())
        .count() as u16
}

fn project_row(
    screen: &vt100::Screen,
    row: u16,
    cols: u16,
    cursor: Option<u16>,
    previous: Option<&CachedRow>,
) -> CachedRow {
    let mut text = String::with_capacity(usize::from(cols));
    let mut styles: Vec<MobileTerminalStyle> = Vec::new();
    let mut cells = Vec::with_capacity(usize::from(cols));
    let mut utf16 = 0;
    for col in 0..cols {
        let raw = screen.cell(row, col);
        if let Some(cell) = raw.filter(|cell| !cell.is_wide_continuation()) {
            let start = utf16;
            if cell.has_contents() {
                if let Some((cached, utf16_len)) =
                    previous.and_then(|row| row.unchanged_text(usize::from(col), cell))
                {
                    text.push_str(cached);
                    utf16 += utf16_len;
                } else {
                    for character in cell
                        .contents()
                        .chars()
                        .filter(|ch| !ch.is_control() && !invisible(*ch))
                    {
                        text.push(character);
                        utf16 += character.len_utf16() as u32;
                    }
                }
            }
            if start == utf16 {
                text.push(' ');
                utf16 += 1;
            }
            let at_cursor = cursor == Some(col) || (cell.is_wide() && cursor == Some(col + 1));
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
            if let Some(previous) = styles
                .last_mut()
                .filter(|previous| previous.matching(&span))
            {
                previous.end = span.end;
            } else {
                styles.push(span);
            }
        }
        cells.push(CachedCell {
            raw: raw.cloned(),
            byte_end: text.len() as u32,
            utf16_end: utf16,
        });
    }
    CachedRow {
        cells,
        cursor,
        output: Arc::new(RowProjection { text, styles }),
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

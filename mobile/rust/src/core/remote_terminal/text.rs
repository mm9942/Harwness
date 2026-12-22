//! Frozen pages of the retained terminal text. Held in memory only, never logged.

use super::{screen::ScreenText, window::MobileTerminalRow};

const MAX_PAGE_ROWS: u32 = 64;

/// One retained row of a frozen snapshot.
#[derive(uniffi::Record)]
pub struct MobileTerminalTextRow {
    /// Absolute row number, 0 is the oldest retained row. Valid only with the
    /// epoch of the same snapshot.
    pub index: u32,
    /// Text padded with spaces to the width of this row, styles in UTF-16
    /// offsets. A row from before a resize can be wider than the current grid.
    pub row: MobileTerminalRow,
    /// Soft wrap: the line continues in the row `index + 1`. A width change
    /// drops this mark for the rows that were on screen, so false does not
    /// prove a line end there.
    pub wrapped: bool,
}

/// One page of a frozen snapshot of all retained rows. Everything except
/// `rows` describes the whole snapshot, not this page.
#[derive(uniffi::Record)]
pub struct MobileTerminalText {
    /// The requested page, oldest row first. Empty past the end.
    pub rows: Vec<MobileTerminalTextRow>,
    /// Index of the first row that was visible at the freeze. This is not the
    /// start of the page.
    pub first_row: u32,
    /// Height of the screen at the freeze.
    pub visible_rows: u32,
    /// Rows actually available in this snapshot, history plus screen.
    pub total_rows: u32,
    /// Identifies this snapshot. Pass it back to read further pages.
    pub epoch: u64,
    /// Renderer epoch at the freeze, as used by `can_read_selection`.
    pub display_epoch: u64,
    /// An alternate screen (editor, tmux) was shown. It has no scrollback, so
    /// the snapshot holds the visible screen only.
    pub alternate_screen: bool,
    /// True only if no older output is missing because of the row limit on the
    /// phone, the output buffer of the host or an output gap. Text that the
    /// program cleared or overwrote, or that a smaller grid cut off the screen,
    /// is not counted. Always false on an alternate screen. This does not mean
    /// "last page".
    pub complete: bool,
}

struct Frozen {
    display_epoch: u64,
    text: ScreenText,
}

/// Holds at most one snapshot. An epoch is never used twice in one window.
#[derive(Default)]
pub(super) struct TextSlot {
    epoch: u64,
    frozen: Option<Frozen>,
}

impl TextSlot {
    pub(super) fn replace(&mut self, display_epoch: u64, text: ScreenText) -> Option<u64> {
        self.epoch = self.epoch.checked_add(1)?;
        self.frozen = Some(Frozen {
            display_epoch,
            text,
        });
        Some(self.epoch)
    }

    pub(super) fn page(
        &self,
        epoch: u64,
        from_row: u32,
        max_rows: u32,
    ) -> Option<MobileTerminalText> {
        let frozen = self.frozen.as_ref().filter(|_| self.epoch == epoch)?;
        let text = &frozen.text;
        let rows = text
            .rows
            .iter()
            .enumerate()
            .skip(from_row as usize)
            .take(max_rows.min(MAX_PAGE_ROWS) as usize)
            .map(|(index, row)| MobileTerminalTextRow {
                index: index as u32,
                row: MobileTerminalRow {
                    text: row.output.text.clone(),
                    styles: row.output.styles.clone(),
                },
                wrapped: row.wrapped,
            })
            .collect();
        Some(MobileTerminalText {
            rows,
            first_row: text.first_row,
            visible_rows: text.visible_rows,
            total_rows: text.rows.len() as u32,
            epoch,
            display_epoch: frozen.display_epoch,
            alternate_screen: text.alternate_screen,
            complete: text.complete,
        })
    }

    pub(super) fn release(&mut self, epoch: u64) {
        if self.epoch == epoch {
            self.clear();
        }
    }

    /// Frees the text. The counter stays, so an old epoch never matches again.
    pub(super) fn clear(&mut self) {
        self.frozen = None;
    }
}

#[cfg(test)]
#[path = "text_tests.rs"]
mod tests;

//! Plain text input. It keeps no history, knows no commands and never leaves
//! a copy behind: the whole buffer is reserved once and overwritten on drop.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use zeroize::{Zeroize, Zeroizing};

use super::Private;

/// What an input did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Edit {
    /// No key of the composer.
    Ignored,
    Done,
    /// Too long or not allowed. The text is unchanged.
    Refused,
}

pub(super) struct Composer {
    text: Private,
    cursor: usize,
    limit: usize,
    multiline: bool,
}

fn reserved(limit: usize) -> Private {
    Zeroizing::new(String::with_capacity(limit))
}

impl Composer {
    /// `limit` counts bytes.
    pub(super) fn new(limit: usize, multiline: bool) -> Self {
        Self {
            text: reserved(limit),
            cursor: 0,
            limit,
            multiline,
        }
    }

    pub(super) fn text(&self) -> &str {
        self.text.as_str()
    }

    pub(super) fn limit(&self) -> usize {
        self.limit
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(super) fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// The text before and after the cursor.
    pub(super) fn parts(&self) -> (&str, &str) {
        self.text.split_at(self.cursor)
    }

    /// Moves the text out and leaves an empty composer.
    pub(super) fn take(&mut self) -> Private {
        self.cursor = 0;
        std::mem::replace(&mut self.text, reserved(self.limit))
    }

    /// Replaces the text. Returns `false` and changes nothing if it does not
    /// fit.
    pub(super) fn set(&mut self, text: &str) -> bool {
        if text.len() > self.limit {
            return false;
        }
        self.text.zeroize();
        self.text.push_str(text);
        self.cursor = self.text.len();
        true
    }

    /// Inserts typed or pasted text at the cursor, completely or not at all.
    pub(super) fn insert(&mut self, value: &str) -> bool {
        if value
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t'))
        {
            return false;
        }
        let mut text = reserved(value.len());
        let mut chars = value.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                text.push('\n');
            } else {
                text.push(ch);
            }
        }
        if (!self.multiline && text.contains(['\n', '\t']))
            || text.len() > self.limit.saturating_sub(self.text.len())
        {
            return false;
        }
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        true
    }

    fn newline(&mut self) -> bool {
        !self.multiline || self.insert("\n")
    }

    fn before(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn after(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    /// Edits only. A plain Enter is never handled here.
    pub(super) fn key(&mut self, key: KeyEvent) -> Edit {
        let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
        let done = match key.code {
            KeyCode::Left => {
                self.cursor = self.before();
                true
            }
            KeyCode::Right => {
                self.cursor = self.after();
                true
            }
            KeyCode::Backspace => {
                let from = self.before();
                self.text.replace_range(from..self.cursor, "");
                self.cursor = from;
                true
            }
            KeyCode::Delete => self.delete(),
            KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => self.delete(),
            KeyCode::Home => {
                self.cursor = 0;
                true
            }
            KeyCode::End => {
                self.cursor = self.text.len();
                true
            }
            KeyCode::Enter if key.modifiers == KeyModifiers::SHIFT => self.newline(),
            KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => self.newline(),
            KeyCode::Char(ch) if plain => self.insert(ch.encode_utf8(&mut [0; 4])),
            _ => return Edit::Ignored,
        };
        if done { Edit::Done } else { Edit::Refused }
    }

    fn delete(&mut self) -> bool {
        let to = self.after();
        self.text.replace_range(self.cursor..to, "");
        true
    }
}

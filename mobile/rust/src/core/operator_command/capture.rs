//! Bounded incremental rendering for one untrusted command output stream.

const LIMIT: usize = 64 * 1024;

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Esc,
    Intermediate,
    Csi,
    ControlString {
        osc: bool,
        esc: bool,
    },
}

#[derive(Default)]
pub(super) struct OutputCapture {
    offset: usize,
    pending_utf8: Vec<u8>,
    escape: Escape,
    text: String,
    truncated: bool,
}

impl OutputCapture {
    pub(super) fn push(&mut self, offset: u64, bytes: &[u8]) -> bool {
        if offset != self.offset as u64 || bytes.is_empty() || bytes.len() > LIMIT - self.offset {
            return false;
        }
        self.offset += bytes.len();
        let mut joined = std::mem::take(&mut self.pending_utf8);
        joined.extend_from_slice(bytes);
        let mut remaining = joined.as_slice();
        loop {
            match std::str::from_utf8(remaining) {
                Ok(text) => {
                    self.extend(text);
                    return true;
                }
                Err(error) => {
                    let (valid, rest) = remaining.split_at(error.valid_up_to());
                    self.extend(std::str::from_utf8(valid).expect("validated UTF-8 prefix"));
                    if let Some(invalid) = error.error_len() {
                        if invalid == 1 && (0x80..=0x9f).contains(&rest[0]) {
                            let mut encoded = [0; 2];
                            self.extend(char::from(rest[0]).encode_utf8(&mut encoded));
                        } else {
                            self.extend("�");
                        }
                        remaining = &rest[invalid..];
                    } else {
                        self.pending_utf8.extend_from_slice(rest);
                        return true;
                    }
                }
            }
        }
    }

    pub(super) fn finish(&mut self) {
        if !self.pending_utf8.is_empty() {
            self.pending_utf8.clear();
            self.extend("�");
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn truncated(&self) -> bool {
        self.truncated
    }

    fn extend(&mut self, text: &str) {
        use Escape::*;
        for ch in text.chars() {
            self.escape = match self.escape {
                Text => match ch {
                    '\x1b' => Esc,
                    '\u{9b}' => Csi,
                    '\u{9d}' => ControlString {
                        osc: true,
                        esc: false,
                    },
                    '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => ControlString {
                        osc: false,
                        esc: false,
                    },
                    ch => {
                        if ch == '\n' || ch == '\t' || (!ch.is_control() && !is_format(ch)) {
                            if self.text.len() + ch.len_utf8() <= LIMIT && !self.truncated {
                                self.text.push(ch);
                            } else {
                                self.truncated = true;
                            }
                        }
                        Text
                    }
                },
                Esc => match ch {
                    '\x1b' => Esc,
                    '[' => Csi,
                    ']' => ControlString {
                        osc: true,
                        esc: false,
                    },
                    'P' | 'X' | '^' | '_' => ControlString {
                        osc: false,
                        esc: false,
                    },
                    ' '..='/' => Intermediate,
                    _ => Text,
                },
                Intermediate if (' '..='/').contains(&ch) => Intermediate,
                Intermediate => Text,
                Csi if ch == '\x1b' => Esc,
                Csi if ('@'..='~').contains(&ch) => Text,
                Csi => Csi,
                ControlString { osc, esc } => {
                    if ch == '\u{9c}' || (osc && ch == '\x07') || (esc && ch == '\\') {
                        Text
                    } else {
                        ControlString {
                            osc,
                            esc: ch == '\x1b',
                        }
                    }
                }
            };
        }
    }
}

pub(super) fn is_format(ch: char) -> bool {
    matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
        '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

#[cfg(test)]
#[path = "capture/tests.rs"]
mod tests;

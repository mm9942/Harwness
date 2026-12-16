use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as Modifiers};

pub(super) fn encode(key: KeyEvent, application_cursor: bool) -> Vec<u8> {
    let modifiers = key.modifiers;
    if let KeyCode::Char(ch) = key.code {
        let mut encoded = Vec::new();
        if modifiers.contains(Modifiers::ALT) {
            encoded.push(0x1b);
        }
        if modifiers.contains(Modifiers::CONTROL) {
            if let Some(byte) = control_byte(ch) {
                encoded.push(byte);
                return encoded;
            }
            return Vec::new();
        }
        let mut utf8 = [0; 4];
        encoded.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
        return encoded;
    }
    let parameter = 1
        + u8::from(modifiers.contains(Modifiers::SHIFT))
        + 2 * u8::from(modifiers.contains(Modifiers::ALT))
        + 4 * u8::from(modifiers.contains(Modifiers::CONTROL));
    let cursor = match key.code {
        KeyCode::Up => Some('A'),
        KeyCode::Down => Some('B'),
        KeyCode::Right => Some('C'),
        KeyCode::Left => Some('D'),
        KeyCode::Home => Some('H'),
        KeyCode::End => Some('F'),
        _ => None,
    };
    if let Some(code) = cursor {
        return if parameter > 1 {
            format!("\x1b[1;{parameter}{code}")
        } else if application_cursor {
            format!("\x1bO{code}")
        } else {
            format!("\x1b[{code}")
        }
        .into_bytes();
    }
    if let KeyCode::F(number @ 1..=4) = key.code {
        let code = char::from(b'P' + number - 1);
        return if parameter > 1 {
            format!("\x1b[1;{parameter}{code}")
        } else {
            format!("\x1bO{code}")
        }
        .into_bytes();
    }
    let number = match key.code {
        KeyCode::Insert => 2,
        KeyCode::Delete => 3,
        KeyCode::PageUp => 5,
        KeyCode::PageDown => 6,
        KeyCode::F(5) => 15,
        KeyCode::F(6) => 17,
        KeyCode::F(7) => 18,
        KeyCode::F(8) => 19,
        KeyCode::F(9) => 20,
        KeyCode::F(10) => 21,
        KeyCode::F(11) => 23,
        KeyCode::F(12) => 24,
        _ => 0,
    };
    if number != 0 {
        return if parameter > 1 {
            format!("\x1b[{number};{parameter}~")
        } else {
            format!("\x1b[{number}~")
        }
        .into_bytes();
    }
    let sequence: &[u8] = match key.code {
        KeyCode::Enter => b"\r",
        KeyCode::Backspace => b"\x7f",
        KeyCode::Esc => b"\x1b",
        KeyCode::Tab if modifiers.contains(Modifiers::SHIFT) => b"\x1b[Z",
        KeyCode::Tab => b"\t",
        KeyCode::BackTab => b"\x1b[Z",
        KeyCode::Null => b"\0",
        _ => return Vec::new(),
    };
    if modifiers.contains(Modifiers::ALT) {
        return [b"\x1b", sequence].concat();
    }
    sequence.to_vec()
}

fn control_byte(ch: char) -> Option<u8> {
    match ch.to_ascii_lowercase() {
        'a'..='z' => Some(ch.to_ascii_lowercase() as u8 - b'a' + 1),
        ' ' | '@' | '2' => Some(0),
        '[' | '3' => Some(27),
        '\\' | '4' => Some(28),
        ']' | '5' => Some(29),
        '^' | '6' => Some(30),
        '_' | '7' => Some(31),
        '?' | '8' => Some(127),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_c_and_ctrl_d_become_remote_tty_bytes() {
        assert_eq!(
            encode(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL), false),
            [3]
        );
        assert_eq!(
            encode(KeyEvent::new(KeyCode::Char('d'), Modifiers::CONTROL), false),
            [4]
        );
    }

    #[test]
    fn cursor_keys_follow_the_remote_application_mode_and_local_modifiers() {
        let up = KeyEvent::new(KeyCode::Up, Modifiers::NONE);
        assert_eq!(encode(up, false), b"\x1b[A");
        assert_eq!(encode(up, true), b"\x1bOA");
        let modified = KeyEvent::new(KeyCode::Up, Modifiers::SHIFT | Modifiers::CONTROL);
        assert_eq!(encode(modified, true), b"\x1b[1;6A");
    }
}

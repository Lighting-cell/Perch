use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Copy, Debug)]
pub struct InputMode {
    pub application_cursor: bool,
}

pub fn encode_key(key: KeyEvent, mode: InputMode) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let mut out = Vec::new();

    match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                if let Some(byte) = control_byte(c) {
                    if alt {
                        out.push(0x1b);
                    }
                    out.push(byte);
                    return Some(out);
                }
            }
            if alt {
                out.push(0x1b);
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
        KeyCode::Enter => {
            if alt {
                out.push(0x1b);
            }
            out.push(b'\r');
        }
        KeyCode::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x7f);
        }
        KeyCode::Tab => {
            if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => push_cursor_seq(b'A', mode.application_cursor, alt, ctrl, shift, &mut out),
        KeyCode::Down => push_cursor_seq(b'B', mode.application_cursor, alt, ctrl, shift, &mut out),
        KeyCode::Right => {
            push_cursor_seq(b'C', mode.application_cursor, alt, ctrl, shift, &mut out)
        }
        KeyCode::Left => push_cursor_seq(b'D', mode.application_cursor, alt, ctrl, shift, &mut out),
        KeyCode::Home => push_cursor_seq(b'H', mode.application_cursor, alt, ctrl, shift, &mut out),
        KeyCode::End => push_cursor_seq(b'F', mode.application_cursor, alt, ctrl, shift, &mut out),
        KeyCode::PageUp => push_tilde_seq(b"\x1b[5~", shift, alt, ctrl, &mut out),
        KeyCode::PageDown => push_tilde_seq(b"\x1b[6~", shift, alt, ctrl, &mut out),
        KeyCode::Insert => push_tilde_seq(b"\x1b[2~", shift, alt, ctrl, &mut out),
        KeyCode::Delete => push_tilde_seq(b"\x1b[3~", shift, alt, ctrl, &mut out),
        KeyCode::F(n) => {
            if (1..=4).contains(&n) {
                let final_byte = b'P' + (n - 1);
                let modifier = 1 + u8::from(shift) + u8::from(alt) * 2 + u8::from(ctrl) * 4;
                if modifier > 1 {
                    out.extend_from_slice(
                        format!("\x1b[1;{modifier}{}", final_byte as char).as_bytes(),
                    );
                } else {
                    out.extend_from_slice(&[0x1b, b'O', final_byte]);
                }
            } else {
                let seq: &[u8] = match n {
                    5 => b"\x1b[15~",
                    6 => b"\x1b[17~",
                    7 => b"\x1b[18~",
                    8 => b"\x1b[19~",
                    9 => b"\x1b[20~",
                    10 => b"\x1b[21~",
                    11 => b"\x1b[23~",
                    12 => b"\x1b[24~",
                    _ => return None,
                };
                push_tilde_seq(seq, shift, alt, ctrl, &mut out);
            }
        }
        _ => return None,
    }

    Some(out)
}

/// CSI-u encoding used by modern TUIs for a multiline (Shift+Enter) submit.
/// A plain Enter remains CR so ordinary shells keep their normal behavior.
pub fn encode_shift_enter() -> Vec<u8> {
    b"\x1b[13;2u".to_vec()
}

fn push_cursor_seq(
    final_byte: u8,
    application_cursor: bool,
    alt: bool,
    ctrl: bool,
    shift: bool,
    out: &mut Vec<u8>,
) {
    let modifier = 1 + u8::from(shift) + u8::from(alt) * 2 + u8::from(ctrl) * 4;
    if modifier > 1 {
        out.extend_from_slice(format!("\x1b[1;{modifier}{}", final_byte as char).as_bytes());
    } else if application_cursor {
        out.extend_from_slice(&[0x1b, b'O', final_byte]);
    } else {
        out.extend_from_slice(&[0x1b, b'[', final_byte]);
    }
}

fn push_tilde_seq(seq: &[u8], shift: bool, alt: bool, ctrl: bool, out: &mut Vec<u8>) {
    let modifier = 1 + u8::from(shift) + u8::from(alt) * 2 + u8::from(ctrl) * 4;
    if modifier == 1 {
        out.extend_from_slice(seq);
        return;
    }
    if let Some(prefix) = seq.strip_suffix(b"~") {
        out.extend_from_slice(prefix);
        out.push(b';');
        out.extend_from_slice(modifier.to_string().as_bytes());
        out.push(b'~');
    } else {
        out.extend_from_slice(seq);
    }
}

fn control_byte(c: char) -> Option<u8> {
    if !c.is_ascii() {
        return None;
    }
    let b = c as u8;
    match b {
        b'@' | b' ' => Some(0x00),
        b'a'..=b'z' => Some(b & 0x1f),
        b'A'..=b'Z' => Some(b & 0x1f),
        b'[' => Some(0x1b),
        b'\\' => Some(0x1c),
        b']' => Some(0x1d),
        b'^' => Some(0x1e),
        b'_' => Some(0x1f),
        _ => None,
    }
}

pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let normalized = normalize_newlines(text);
    if !bracketed {
        return normalized.into_bytes();
    }
    let mut out = Vec::with_capacity(normalized.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(normalized.as_bytes());
    out.extend_from_slice(b"\x1b[201~");
    out
}

fn normalize_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                out.push('\r');
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '\n' => out.push('\r'),
            _ => out.push(c),
        }
    }
    out
}

pub fn map_color(color: crate::vt::Color) -> Color {
    match color {
        crate::vt::Color::Default => Color::Reset,
        crate::vt::Color::Idx(idx) => Color::Indexed(idx),
        crate::vt::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

pub fn style_for_cell(cell: &crate::vt::Cell) -> Style {
    let mut modifiers = Modifier::empty();
    if cell.bold() {
        modifiers |= Modifier::BOLD;
    }
    if cell.dim() {
        modifiers |= Modifier::DIM;
    }
    if cell.italic() {
        modifiers |= Modifier::ITALIC;
    }
    if cell.underline() {
        modifiers |= Modifier::UNDERLINED;
    }
    if cell.inverse() {
        modifiers |= Modifier::REVERSED;
    }
    Style::default()
        .fg(map_color(cell.fgcolor()))
        .bg(map_color(cell.bgcolor()))
        .add_modifier(modifiers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn ctrl_c_is_interrupt() {
        let bytes = encode_key(
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            InputMode {
                application_cursor: false,
            },
        )
        .unwrap();
        assert_eq!(bytes, vec![0x03]);
    }

    #[test]
    fn arrow_uses_application_cursor_mode() {
        let normal = encode_key(
            key(KeyCode::Up, KeyModifiers::NONE),
            InputMode {
                application_cursor: false,
            },
        )
        .unwrap();
        let application = encode_key(
            key(KeyCode::Up, KeyModifiers::NONE),
            InputMode {
                application_cursor: true,
            },
        )
        .unwrap();
        assert_eq!(normal, b"\x1b[A".to_vec());
        assert_eq!(application, b"\x1bOA".to_vec());
    }

    #[test]
    fn paste_normalizes_windows_newlines() {
        assert_eq!(encode_paste("a\r\nb\nc", false), b"a\rb\rc".to_vec());
        assert_eq!(encode_paste("x", true), b"\x1b[200~x\x1b[201~".to_vec());
    }

    #[test]
    fn shift_enter_uses_csi_u() {
        assert_eq!(encode_shift_enter(), b"\x1b[13;2u".to_vec());
    }

    #[test]
    fn deeper_ctrl_left() {
        let mode = InputMode {
            application_cursor: false,
        };
        assert_ne!(
            encode_key(key(KeyCode::Left, KeyModifiers::CONTROL), mode),
            encode_key(key(KeyCode::Left, KeyModifiers::NONE), mode)
        );
    }
    #[test]
    fn deeper_shift_right() {
        let mode = InputMode {
            application_cursor: false,
        };
        assert_ne!(
            encode_key(key(KeyCode::Right, KeyModifiers::SHIFT), mode),
            encode_key(key(KeyCode::Right, KeyModifiers::NONE), mode)
        );
    }

    fn compare127(code: KeyCode, modifier: KeyModifiers) {
        let mode = InputMode {
            application_cursor: false,
        };
        let plain = encode_key(key(code, KeyModifiers::NONE), mode).unwrap();
        let modified = encode_key(key(code, modifier), mode).unwrap();
        assert_ne!(modified, plain);
    }
    #[test]
    fn check127_ctrl_delete() {
        compare127(KeyCode::Delete, KeyModifiers::CONTROL);
    }
    #[test]
    fn check127_shift_f5() {
        compare127(KeyCode::F(5), KeyModifiers::SHIFT);
    }
    #[test]
    fn check127_ctrl_left() {
        compare127(KeyCode::Left, KeyModifiers::CONTROL);
    }
}

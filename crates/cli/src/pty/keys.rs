use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Converte um `KeyEvent` do crossterm em bytes VT100/xterm para enviar no modo Passthrough.
pub(super) fn encode_key_for_pty(key: KeyEvent) -> Option<([u8; 8], usize)> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    let mut buf = [0u8; 8];
    let mut len = 0usize;
    if alt {
        buf[len] = 0x1b;
        len += 1;
    }

    match key.code {
        KeyCode::Char(c) if ctrl => {
            let b = match c {
                ' ' | '@' => 0x00,
                'a'..='z' => (c as u8) - b'a' + 1,
                'A'..='Z' => (c as u8) - b'A' + 1,
                '[' => 0x1b,
                '\\' => 0x1c,
                ']' => 0x1d,
                '^' => 0x1e,
                '_' => 0x1f,
                '?' => 0x7f,
                _ => return None,
            };
            buf[len] = b;
            len += 1;
        }
        KeyCode::Char(c) => {
            let encoded = c.encode_utf8(&mut buf[len..]);
            len += encoded.len();
        }
        KeyCode::Enter => {
            buf[len] = b'\r';
            len += 1;
        }
        KeyCode::Backspace => {
            buf[len] = 0x7f;
            len += 1;
        }
        KeyCode::Tab => {
            buf[len] = b'\t';
            len += 1;
        }
        KeyCode::Esc => {
            buf[len] = 0x1b;
            len += 1;
        }
        KeyCode::Up => {
            buf[len..len + 3].copy_from_slice(b"\x1b[A");
            len += 3;
        }
        KeyCode::Down => {
            buf[len..len + 3].copy_from_slice(b"\x1b[B");
            len += 3;
        }
        KeyCode::Right => {
            buf[len..len + 3].copy_from_slice(b"\x1b[C");
            len += 3;
        }
        KeyCode::Left => {
            buf[len..len + 3].copy_from_slice(b"\x1b[D");
            len += 3;
        }
        KeyCode::Home => {
            buf[len..len + 3].copy_from_slice(b"\x1b[H");
            len += 3;
        }
        KeyCode::End => {
            buf[len..len + 3].copy_from_slice(b"\x1b[F");
            len += 3;
        }
        KeyCode::Delete => {
            buf[len..len + 4].copy_from_slice(b"\x1b[3~");
            len += 4;
        }
        KeyCode::PageUp => {
            buf[len..len + 4].copy_from_slice(b"\x1b[5~");
            len += 4;
        }
        KeyCode::PageDown => {
            buf[len..len + 4].copy_from_slice(b"\x1b[6~");
            len += 4;
        }
        _ => return None,
    }
    Some((buf, len))
}

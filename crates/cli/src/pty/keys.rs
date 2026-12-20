use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Identifica caracteres produzidos via AltGr (ex.: `/`, `?`, `@`, `°`) que
/// alguns terminais reportam como `CTRL|ALT` (ou `ALT` em não-ASCII).
#[inline]
pub(crate) fn is_altgr_char(c: char, ctrl: bool, alt: bool) -> bool {
    (ctrl && alt && !c.is_ascii_alphabetic()) || (alt && !ctrl && !c.is_ascii())
}

/// Converte um `KeyEvent` do crossterm em bytes VT100/xterm para enviar no modo Passthrough.
pub(super) fn encode_key_for_pty(key: KeyEvent) -> Option<([u8; 8], usize)> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Caracteres produzidos via AltGr: envia direto em UTF-8, sem prefixo ESC
    // nem conversão para byte de controle.
    if let KeyCode::Char(c) = key.code {
        if is_altgr_char(c, ctrl, alt) {
            let mut buf = [0u8; 8];
            let len = c.encode_utf8(&mut buf).len();
            return Some((buf, len));
        }
    }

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

/// Decodifica formas legadas de setas com modificadores que o crossterm 0.29 não reconhece:
/// - xterm antigo: `ESC O <m> <A..D>` (4 bytes)
/// - rxvt Ctrl:    `ESC O <a..d>` (3 bytes)
/// - rxvt Shift:   `ESC [ <a..d>` (3 bytes)
/// - rxvt Alt:     `ESC ESC [ <A..D>` (4 bytes)
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn decode_legacy_arrow(buf: &[u8]) -> Option<(KeyEvent, usize)> {
    let dir_upper = |b: u8| match b {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        _ => None,
    };
    let dir_lower = |b: u8| match b {
        b'a' => Some(KeyCode::Up),
        b'b' => Some(KeyCode::Down),
        b'c' => Some(KeyCode::Right),
        b'd' => Some(KeyCode::Left),
        _ => None,
    };

    if buf.len() >= 4 && buf[0] == 0x1b && buf[1] == b'O' && (b'2'..=b'8').contains(&buf[2]) {
        let code = dir_upper(buf[3])?;
        let bits = buf[2] - b'1';
        let mut mods = KeyModifiers::NONE;
        if (bits & 1) != 0 {
            mods |= KeyModifiers::SHIFT;
        }
        if (bits & 2) != 0 {
            mods |= KeyModifiers::ALT;
        }
        if (bits & 4) != 0 {
            mods |= KeyModifiers::CONTROL;
        }
        return Some((KeyEvent::new(code, mods), 4));
    }

    if buf.len() >= 3 && buf[0] == 0x1b && buf[1] == b'O' {
        let code = dir_lower(buf[2])?;
        return Some((KeyEvent::new(code, KeyModifiers::CONTROL), 3));
    }

    if buf.len() >= 3 && buf[0] == 0x1b && buf[1] == b'[' {
        let code = dir_lower(buf[2])?;
        return Some((KeyEvent::new(code, KeyModifiers::SHIFT), 3));
    }

    if buf.len() >= 4 && buf[0] == 0x1b && buf[1] == 0x1b && buf[2] == b'[' {
        let code = dir_upper(buf[3])?;
        return Some((KeyEvent::new(code, KeyModifiers::ALT), 4));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_legacy_arrow_maps_xterm_pcc0_and_rxvt_forms() {
        assert_eq!(
            decode_legacy_arrow(b"\x1bO5C"),
            Some((KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL), 4))
        );
        assert_eq!(
            decode_legacy_arrow(b"\x1b[c"),
            Some((KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT), 3))
        );
        assert_eq!(
            decode_legacy_arrow(b"\x1bOa"),
            Some((KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL), 3))
        );
        assert_eq!(
            decode_legacy_arrow(b"\x1b\x1b[D"),
            Some((KeyEvent::new(KeyCode::Left, KeyModifiers::ALT), 4))
        );
        assert_eq!(decode_legacy_arrow(b"\x1b[1;5C"), None);
        assert_eq!(decode_legacy_arrow(b"\x1bO5"), None);
    }
}

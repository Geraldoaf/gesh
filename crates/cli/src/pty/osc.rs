use super::MAX_SHELL_COMMANDS;
use unicode_width::UnicodeWidthChar;

pub(super) const MAX_OSC_BYTES: usize = 64 * 1024;

/// Rastreia a largura visual da última linha visível (ignorando sequências ANSI/OSC)
/// para calcular `prompt_col` quando `OSC 133;B` dispara sem precisar de query CPR.
pub(super) struct PromptLineTracker {
    state: TrackerState,
    col: usize,
    utf8_buf: [u8; 4],
    utf8_len: u8,
    utf8_expected: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackerState {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
    SkipOne,
}

impl PromptLineTracker {
    pub(super) fn new() -> Self {
        Self {
            state: TrackerState::Normal,
            col: 0,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
        }
    }

    fn col(&self) -> usize {
        self.col
    }

    fn feed_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.feed_byte(b);
        }
    }

    fn feed_byte(&mut self, b: u8) {
        match self.state {
            TrackerState::Normal => match b {
                b'\n' | b'\r' => {
                    self.col = 0;
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                }
                0x1b => {
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    self.state = TrackerState::Esc;
                }
                0x08 => {
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    self.col = self.col.saturating_sub(1);
                }
                b'\t' => {
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    self.col = (self.col / 8 + 1) * 8;
                }
                0x20..=0x7e => {
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    self.col += 1;
                }
                0x00..=0x1f | 0x7f => {
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                }
                _ => {
                    if b >= 0xc0 {
                        self.utf8_expected = if b < 0xe0 {
                            2
                        } else if b < 0xf0 {
                            3
                        } else {
                            4
                        };
                        self.utf8_buf[0] = b;
                        self.utf8_len = 1;
                    } else if self.utf8_expected > 0 {
                        let idx = self.utf8_len as usize;
                        if idx < 4 {
                            self.utf8_buf[idx] = b;
                            self.utf8_len += 1;
                        }
                        if self.utf8_len == self.utf8_expected {
                            if let Ok(s) =
                                std::str::from_utf8(&self.utf8_buf[..self.utf8_len as usize])
                            {
                                if let Some(ch) = s.chars().next() {
                                    self.col += ch.width().unwrap_or(0);
                                }
                            }
                            self.utf8_len = 0;
                            self.utf8_expected = 0;
                        }
                    }
                }
            },
            TrackerState::Esc => match b {
                b'[' => self.state = TrackerState::Csi,
                b']' => self.state = TrackerState::Osc,
                b'(' | b')' | b'*' | b'+' => self.state = TrackerState::SkipOne,
                _ => self.state = TrackerState::Normal,
            },
            TrackerState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    self.state = TrackerState::Normal;
                }
            }
            TrackerState::Osc => {
                if b == 0x07 {
                    self.state = TrackerState::Normal;
                } else if b == 0x1b {
                    self.state = TrackerState::OscEsc;
                }
            }
            TrackerState::OscEsc => {
                if b == b'\\' || b == 0x07 {
                    self.state = TrackerState::Normal;
                } else {
                    self.state = TrackerState::Osc;
                }
            }
            TrackerState::SkipOne => {
                self.state = TrackerState::Normal;
            }
        }
    }
}

/// Eventos OSC extraídos do stream de saída do Bash.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OscEvent {
    Pwd(String),
    CommandDone(i32),
    PromptReady,
    ShellCommands(Vec<String>),
    ShellPath(String),
}

/// Compara duas fatias de bytes em tempo constante.
pub(super) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Parser incremental de sequências OSC (`ESC ] ... BEL` ou `ESC ] ... ESC \`).
pub(super) struct OscParser {
    state: ParserState,
    #[cfg(test)]
    pub(super) osc_buf: Vec<u8>,
    #[cfg(not(test))]
    osc_buf: Vec<u8>,
    line_tracker: PromptLineTracker,
    last_prompt_col: usize,
    auth_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    Normal,
    Esc,
    Osc,
    OscEsc,
}

impl OscParser {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self {
            state: ParserState::Normal,
            osc_buf: Vec::new(),
            line_tracker: PromptLineTracker::new(),
            last_prompt_col: 0,
            auth_token: None,
        }
    }

    pub(super) fn with_token(token: String) -> Self {
        Self {
            state: ParserState::Normal,
            osc_buf: Vec::new(),
            line_tracker: PromptLineTracker::new(),
            last_prompt_col: 0,
            auth_token: Some(token),
        }
    }

    pub(super) fn prompt_col(&self) -> usize {
        self.last_prompt_col
    }

    pub(super) fn feed(&mut self, data: &[u8], visible: &mut Vec<u8>, events: &mut Vec<OscEvent>) {
        visible.clear();
        events.clear();

        let mut i = 0;
        while i < data.len() {
            match self.state {
                ParserState::Normal => {
                    if let Some(rel) = data[i..].iter().position(|&b| b == 0x1b) {
                        let chunk = &data[i..i + rel];
                        visible.extend_from_slice(chunk);
                        self.line_tracker.feed_bytes(chunk);
                        i += rel + 1;
                        self.state = ParserState::Esc;
                    } else {
                        let chunk = &data[i..];
                        visible.extend_from_slice(chunk);
                        self.line_tracker.feed_bytes(chunk);
                        break;
                    }
                }
                ParserState::Esc => {
                    let b = data[i];
                    i += 1;
                    if b == b']' {
                        self.osc_buf.clear();
                        self.state = ParserState::Osc;
                    } else {
                        visible.push(0x1b);
                        visible.push(b);
                        self.line_tracker.feed_bytes(&[0x1b, b]);
                        self.state = ParserState::Normal;
                    }
                }
                ParserState::Osc => {
                    let b = data[i];
                    i += 1;
                    if b == 0x07 {
                        self.finish_osc(visible, events);
                        self.state = ParserState::Normal;
                    } else if b == 0x1b {
                        self.state = ParserState::OscEsc;
                    } else if self.osc_buf.len() >= MAX_OSC_BYTES {
                        visible.extend_from_slice(b"\x1b]");
                        visible.extend_from_slice(&self.osc_buf);
                        visible.push(b);
                        self.osc_buf.clear();
                        self.state = ParserState::Normal;
                    } else {
                        self.osc_buf.push(b);
                    }
                }
                ParserState::OscEsc => {
                    let b = data[i];
                    i += 1;
                    if b == b'\\' {
                        self.finish_osc(visible, events);
                        self.state = ParserState::Normal;
                    } else if self.osc_buf.len().saturating_add(2) > MAX_OSC_BYTES {
                        visible.extend_from_slice(b"\x1b]");
                        visible.extend_from_slice(&self.osc_buf);
                        visible.push(0x1b);
                        visible.push(b);
                        self.osc_buf.clear();
                        self.state = ParserState::Normal;
                    } else {
                        self.osc_buf.push(0x1b);
                        self.osc_buf.push(b);
                        self.state = ParserState::Osc;
                    }
                }
            }
        }
    }

    fn dispatch_internal_payload(
        payload: &[u8],
        line_tracker: &mut PromptLineTracker,
        last_prompt_col: &mut usize,
        visible: &mut Vec<u8>,
        events: &mut Vec<OscEvent>,
    ) -> bool {
        if let Some(rest) = payload.strip_prefix(b"133;") {
            if rest == b"B" {
                *last_prompt_col = line_tracker.col();
                events.push(OscEvent::PromptReady);
            } else if let Some(code_bytes) = rest.strip_prefix(b"D;") {
                let code = std::str::from_utf8(code_bytes)
                    .ok()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(0);
                events.push(OscEvent::CommandDone(code));
            } else if rest == b"D" {
                events.push(OscEvent::CommandDone(0));
            }
            // Não repassa OSC 133 interno ao terminal real
            return true;
        }

        if let Some(rest) = payload.strip_prefix(b"gesh_cmds=") {
            let text = String::from_utf8_lossy(rest);
            let cmds: Vec<String> = text
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(MAX_SHELL_COMMANDS)
                .map(str::to_string)
                .collect();
            if !cmds.is_empty() {
                events.push(OscEvent::ShellCommands(cmds));
            }
            return true;
        }

        if let Some(rest) = payload.strip_prefix(b"gesh_path=") {
            let text = String::from_utf8_lossy(rest);
            events.push(OscEvent::ShellPath(text.into_owned()));
            return true;
        }

        if let Some(rest) = payload.strip_prefix(b"7;") {
            let uri = String::from_utf8_lossy(rest);
            if let Some(path) = parse_osc7_path(&uri) {
                events.push(OscEvent::Pwd(path));
            }
            // Repassa OSC 7 limpo (sem token) ao terminal real apenas se contiver somente ASCII imprimível
            if payload.iter().all(|&b| (0x20..0x7f).contains(&b)) {
                visible.extend_from_slice(b"\x1b]");
                visible.extend_from_slice(payload);
                visible.push(0x07);
            }
            return true;
        }

        false
    }

    fn finish_osc(&mut self, visible: &mut Vec<u8>, events: &mut Vec<OscEvent>) {
        let slice = self.osc_buf.as_slice();

        if let Some(token) = self.auth_token.as_deref() {
            if let Some(after_key) = slice.strip_prefix(b"1337;gesh_tok=") {
                if !token.is_empty() {
                    if let Some(semi) = after_key.iter().position(|&b| b == b';') {
                        if ct_eq(&after_key[..semi], token.as_bytes()) {
                            let inner = &after_key[semi + 1..];
                            let _ = Self::dispatch_internal_payload(
                                inner,
                                &mut self.line_tracker,
                                &mut self.last_prompt_col,
                                visible,
                                events,
                            );
                        }
                    }
                }
                self.osc_buf.clear();
                return;
            }
            if slice.starts_with(b"133;") || slice.starts_with(b"1337;gesh_") {
                // Descarta OSC interno não autenticado sem emitir eventos nem repassar ao terminal
                self.osc_buf.clear();
                return;
            }
            // OSC externo (ex.: `0;...`, `7;...` de subprocessos) passa sem acionar eventos internos
            visible.extend_from_slice(b"\x1b]");
            visible.extend_from_slice(slice);
            visible.push(0x07);
            self.osc_buf.clear();
            return;
        }

        let handled = if let Some(after_1337) = slice.strip_prefix(b"1337;") {
            if after_1337.starts_with(b"gesh_cmds=") || after_1337.starts_with(b"gesh_path=") {
                Self::dispatch_internal_payload(
                    after_1337,
                    &mut self.line_tracker,
                    &mut self.last_prompt_col,
                    visible,
                    events,
                )
            } else {
                false
            }
        } else if slice.starts_with(b"133;") || slice.starts_with(b"7;") {
            Self::dispatch_internal_payload(
                slice,
                &mut self.line_tracker,
                &mut self.last_prompt_col,
                visible,
                events,
            )
        } else {
            false
        };

        if !handled {
            visible.extend_from_slice(b"\x1b]");
            visible.extend_from_slice(slice);
            visible.push(0x07);
        }
        self.osc_buf.clear();
    }
}

pub(super) fn parse_osc7_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    Some(percent_decode(&rest[slash..]))
}

pub(super) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

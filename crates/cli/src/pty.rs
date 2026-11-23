use crate::editor::{EditorAction, LineEditor};
use ble_engine::Engine;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};

const INIT_BASH: &str = include_str!("../../../shell/init.bash");

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellMode {
    Passthrough = 0,
    PromptEditing = 1,
}

impl ShellMode {
    #[inline]
    fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::PromptEditing,
            _ => Self::Passthrough,
        }
    }
}

struct SharedState {
    pwd: String,
    pending_cmd: Option<(String, String)>, // (pwd, cmd) aguardando exit_code em OSC 133;D
}

enum LoopEvent {
    Input(Event),
    InputError(std::io::Error),
    PtyClosed,
}

/// Roda a sessão interativa do Bash envolvida pelo PTY wrapper em Rust.
pub fn run_pty_session(engine: Engine) -> std::io::Result<()> {
    let pty_system = native_pty_system();
    let (cols, rows) = terminal::size().unwrap_or((120, 40));
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    // Cria um rcfile temporário que carrega ~/.bashrc (sem ativar o ble.sh antigo) + nosso init.bash
    let rc_path = write_temp_rcfile()?;

    let mut cmd = CommandBuilder::new("bash");
    cmd.arg("--rcfile");
    cmd.arg(&rc_path);
    cmd.arg("-i");
    cmd.env("BLE_RS_ACTIVE", "1");

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    drop(pair.slave);

    let mut pty_reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut pty_writer = pair
        .master
        .take_writer()
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let initial_pwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_string());

    let engine = Arc::new(Mutex::new(engine));
    let mode = Arc::new(AtomicU8::new(ShellMode::Passthrough as u8));
    let pty_closed = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(SharedState {
        pwd: initial_pwd,
        pending_cmd: None,
    }));

    let (tx, rx) = mpsc::channel::<LoopEvent>();

    // Thread 1: lê saída do Bash PTY, processa OSC 7 / OSC 133 e repassa ao terminal
    let state_reader = Arc::clone(&state);
    let engine_reader = Arc::clone(&engine);
    let mode_reader = Arc::clone(&mode);
    let pty_closed_reader = Arc::clone(&pty_closed);
    let tx_pty = tx.clone();
    let reader_handle = std::thread::spawn(move || {
        let mut buf = [0u8; 32768];
        let mut parser = OscParser::new();
        let mut visible = Vec::with_capacity(32768);
        let mut events = Vec::new();
        let mut stdout = std::io::stdout();

        loop {
            match pty_reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    pty_closed_reader.store(true, Ordering::Release);
                    let _ = tx_pty.send(LoopEvent::PtyClosed);
                    break;
                }
                Ok(n) => {
                    parser.feed(&buf[..n], &mut visible, &mut events);
                    if !visible.is_empty() {
                        let _ = stdout.write_all(&visible);
                        let _ = stdout.flush();
                    }

                    for ev in events.drain(..) {
                        match ev {
                            OscEvent::Pwd(new_pwd) => {
                                if let Ok(mut st) = state_reader.lock() {
                                    st.pwd = new_pwd;
                                }
                            }
                            OscEvent::CommandDone(exit_code) => {
                                let pending = {
                                    let mut st = state_reader.lock().unwrap();
                                    st.pending_cmd.take()
                                };
                                if let Some((pwd, cmd_str)) = pending {
                                    if let Ok(mut eng) = engine_reader.lock() {
                                        eng.record(&pwd, &cmd_str, exit_code);
                                    }
                                }
                            }
                            OscEvent::PromptReady => {
                                // Salva posição do cursor logo após o prompt (DECSC)
                                let _ = stdout.write_all(b"\x1b7");
                                let _ = stdout.flush();
                                mode_reader.store(ShellMode::PromptEditing as u8, Ordering::Release);
                            }
                        }
                    }
                }
            }
        }
    });

    // Entra em raw mode no terminal real
    let loop_result: std::io::Result<()> = (|| {
        terminal::enable_raw_mode()?;

        // Thread dedicada de leitura bloqueante de eventos de stdin (não é joined no shutdown)
        let tx_input = tx;
        std::thread::spawn(move || loop {
            match event::read() {
                Ok(ev) => {
                    if tx_input.send(LoopEvent::Input(ev)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx_input.send(LoopEvent::InputError(err));
                    break;
                }
            }
        });

        let mut editor = LineEditor::new();
        let mut stdout = std::io::stdout();

        loop {
            if pty_closed.load(Ordering::Acquire) {
                break;
            }

            let ev = match rx.recv() {
                Ok(LoopEvent::PtyClosed) | Err(_) => break,
                Ok(LoopEvent::InputError(err)) => return Err(err),
                Ok(LoopEvent::Input(ev)) => ev,
            };

            if pty_closed.load(Ordering::Acquire) {
                break;
            }

            match ev {
                Event::Resize(new_cols, new_rows) => {
                    let _ = pair.master.resize(PtySize {
                        rows: new_rows,
                        cols: new_cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
                Event::Key(key) => {
                    match ShellMode::from_u8(mode.load(Ordering::Acquire)) {
                        ShellMode::Passthrough => {
                            if let Some(bytes) = encode_key_for_pty(key) {
                                let _ = pty_writer.write_all(&bytes);
                                let _ = pty_writer.flush();
                            }
                        }
                        ShellMode::PromptEditing => {
                            let pwd = state.lock().unwrap().pwd.clone();
                            let action = {
                                let eng = engine.lock().unwrap();
                                editor.handle_key(key, &eng, &pwd)
                            };

                            match action {
                                EditorAction::Continue => {
                                    editor.render(&mut stdout, &pwd, true)?;
                                }
                                EditorAction::Submit(line) => {
                                    // Renderiza a linha final sem ghost text e quebra linha
                                    let highlighted = editor.highlight_line(&line, &pwd);
                                    write!(stdout, "\x1b8\x1b[0J{highlighted}\r\n")?;
                                    stdout.flush()?;

                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    if !line.trim().is_empty() {
                                        let mut st = state.lock().unwrap();
                                        st.pending_cmd = Some((pwd, line.clone()));
                                    }

                                    pty_writer.write_all(line.as_bytes())?;
                                    pty_writer.write_all(b"\n")?;
                                    pty_writer.flush()?;
                                }
                                EditorAction::Interrupt => {
                                    write!(stdout, "\x1b8\x1b[0J^C\r\n")?;
                                    stdout.flush()?;
                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    pty_writer.write_all(&[0x03])?; // Ctrl+C
                                    pty_writer.flush()?;
                                }
                                EditorAction::Eof => {
                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    pty_writer.write_all(&[0x04])?; // Ctrl+D
                                    pty_writer.flush()?;
                                }
                                EditorAction::ClearScreen => {
                                    write!(stdout, "\x1b[2J\x1b[H")?;
                                    stdout.flush()?;
                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    pty_writer.write_all(b"\n")?;
                                    pty_writer.flush()?;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();

    if loop_result.is_err() {
        let _ = child.kill();
    }
    let _ = terminal::disable_raw_mode();
    let _ = child.wait();
    let _ = reader_handle.join();
    let _ = std::fs::remove_file(&rc_path);

    loop_result
}

fn write_temp_rcfile() -> std::io::Result<std::path::PathBuf> {
    let pid = std::process::id();
    let path = std::env::temp_dir().join(format!("ble-rs-rc-{pid}.bash"));
    let content = format!(
        r#"# Wrapper rcfile gerado pelo ble-rs
if [[ -f "$HOME/.bashrc" ]]; then
  # Evita carregar o ble.sh antigo quando rodando dentro do ble-rs
  source <(grep -vE 'blesh/ble\.sh|ble-attach' "$HOME/.bashrc")
fi
{INIT_BASH}
"#
    );
    std::fs::write(&path, content)?;
    Ok(path)
}

/// Eventos OSC extraídos do stream de saída do Bash.
#[derive(Debug, PartialEq, Eq)]
enum OscEvent {
    Pwd(String),
    CommandDone(i32),
    PromptReady,
}

/// Parser incremental de sequências OSC (`ESC ] ... BEL` ou `ESC ] ... ESC \`).
struct OscParser {
    state: ParserState,
    osc_buf: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    Normal,
    Esc,
    Osc,
    OscEsc,
}

impl OscParser {
    fn new() -> Self {
        Self {
            state: ParserState::Normal,
            osc_buf: Vec::new(),
        }
    }

    fn feed(&mut self, data: &[u8], visible: &mut Vec<u8>, events: &mut Vec<OscEvent>) {
        visible.clear();
        events.clear();

        let mut i = 0;
        while i < data.len() {
            match self.state {
                ParserState::Normal => {
                    if let Some(rel) = data[i..].iter().position(|&b| b == 0x1b) {
                        visible.extend_from_slice(&data[i..i + rel]);
                        i += rel + 1;
                        self.state = ParserState::Esc;
                    } else {
                        visible.extend_from_slice(&data[i..]);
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
                    } else {
                        self.osc_buf.push(0x1b);
                        self.osc_buf.push(b);
                        self.state = ParserState::Osc;
                    }
                }
            }
        }
    }

    fn finish_osc(&mut self, visible: &mut Vec<u8>, events: &mut Vec<OscEvent>) {
        let text = String::from_utf8_lossy(&self.osc_buf);
        if let Some(rest) = text.strip_prefix("133;") {
            if rest == "B" {
                events.push(OscEvent::PromptReady);
            } else if let Some(code_str) = rest.strip_prefix("D;") {
                let code = code_str.parse::<i32>().unwrap_or(0);
                events.push(OscEvent::CommandDone(code));
            } else if rest == "D" {
                events.push(OscEvent::CommandDone(0));
            }
            // Não repassa OSC 133 interno se não necessário (ou pode repassar)
            return;
        }

        if let Some(rest) = text.strip_prefix("7;") {
            if let Some(path) = parse_osc7_path(rest) {
                events.push(OscEvent::Pwd(path));
            }
            // Repassa OSC 7 ao terminal real para manter título/cwd sincronizados
        }

        visible.extend_from_slice(b"\x1b]");
        visible.extend_from_slice(&self.osc_buf);
        visible.push(0x07);
    }
}

fn parse_osc7_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    Some(percent_decode(&rest[slash..]))
}

fn percent_decode(s: &str) -> String {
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

/// Converte um `KeyEvent` do crossterm em bytes VT100/xterm para enviar no modo Passthrough.
fn encode_key_for_pty(key: KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    let mut out = Vec::new();
    if alt {
        out.push(0x1b);
    }

    match key.code {
        KeyCode::Char(c) if ctrl => {
            let b = (c.to_ascii_lowercase() as u8).wrapping_sub(b'a').wrapping_add(1);
            out.push(b);
        }
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
        KeyCode::Enter => out.push(b'\r'),
        KeyCode::Backspace => out.push(0x7f),
        KeyCode::Tab => out.push(b'\t'),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => out.extend_from_slice(b"\x1b[A"),
        KeyCode::Down => out.extend_from_slice(b"\x1b[B"),
        KeyCode::Right => out.extend_from_slice(b"\x1b[C"),
        KeyCode::Left => out.extend_from_slice(b"\x1b[D"),
        KeyCode::Home => out.extend_from_slice(b"\x1b[H"),
        KeyCode::End => out.extend_from_slice(b"\x1b[F"),
        KeyCode::Delete => out.extend_from_slice(b"\x1b[3~"),
        KeyCode::PageUp => out.extend_from_slice(b"\x1b[5~"),
        KeyCode::PageDown => out.extend_from_slice(b"\x1b[6~"),
        _ => return None,
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{OscEvent, OscParser};

    #[test]
    fn osc_parser_plain_passthrough_without_esc() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        parser.feed(b"hello world\nline 2", &mut visible, &mut events);
        assert_eq!(visible, b"hello world\nline 2");
        assert!(events.is_empty());

        // Subsequent call clears and reuses buffers
        parser.feed(b"next chunk", &mut visible, &mut events);
        assert_eq!(visible, b"next chunk");
        assert!(events.is_empty());
    }

    #[test]
    fn osc_parser_plain_passthrough_with_non_osc_esc() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        let input = b"pre \x1b[32mgreen\x1b[0m \x1b7post";
        parser.feed(input, &mut visible, &mut events);
        assert_eq!(visible, input);
        assert!(events.is_empty());

        // Non-OSC ESC split across chunk boundary
        parser.feed(b"abc\x1b", &mut visible, &mut events);
        assert_eq!(visible, b"abc");
        assert!(events.is_empty());

        parser.feed(b"[1mbold", &mut visible, &mut events);
        assert_eq!(visible, b"\x1b[1mbold");
        assert!(events.is_empty());
    }

    #[test]
    fn osc_parser_133_b_and_d_with_and_without_exit_code() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        parser.feed(
            b"prompt> \x1b]133;B\x07\x1b]133;D\x07\x1b]133;D;42\x1b\\\x1b]133;D;-1\x07",
            &mut visible,
            &mut events,
        );
        assert_eq!(visible, b"prompt> ");
        assert_eq!(
            events,
            vec![
                OscEvent::PromptReady,
                OscEvent::CommandDone(0),
                OscEvent::CommandDone(42),
                OscEvent::CommandDone(-1),
            ]
        );
    }

    #[test]
    fn osc_parser_split_across_chunks() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        // Split right after ESC and mid-payload, plus BEL at end
        parser.feed(b"before\x1b", &mut visible, &mut events);
        assert_eq!(visible, b"before");
        assert!(events.is_empty());

        parser.feed(b"]133;", &mut visible, &mut events);
        assert!(visible.is_empty());
        assert!(events.is_empty());

        parser.feed(b"D;127\x07mid", &mut visible, &mut events);
        assert_eq!(visible, b"mid");
        assert_eq!(events, vec![OscEvent::CommandDone(127)]);

        // Split inside ST terminator (\x1b\\)
        parser.feed(b"\x1b]133;B\x1b", &mut visible, &mut events);
        assert!(visible.is_empty());
        assert!(events.is_empty());

        parser.feed(b"\\after", &mut visible, &mut events);
        assert_eq!(visible, b"after");
        assert_eq!(events, vec![OscEvent::PromptReady]);

        // Non-ST ESC inside OSC payload stays in payload
        parser.feed(b"\x1b]0;a\x1bx\x07", &mut visible, &mut events);
        assert_eq!(visible, b"\x1b]0;a\x1bx\x07");
        assert!(events.is_empty());
    }

    #[test]
    fn osc_parser_7_percent_decoding() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        let seq = b"\x1b]7;file://myhost/home/user/My%20Projects/a%2Bb%25c\x07";
        parser.feed(seq, &mut visible, &mut events);
        assert_eq!(visible, seq);
        assert_eq!(
            events,
            vec![OscEvent::Pwd("/home/user/My Projects/a+b%c".to_string())]
        );

        // ST-terminated OSC 7 + malformed/trailing % fallback
        parser.feed(
            b"\x1b]7;file://localhost/tmp/bad%ZZ%2\x1b\\",
            &mut visible,
            &mut events,
        );
        assert_eq!(visible, b"\x1b]7;file://localhost/tmp/bad%ZZ%2\x07");
        assert_eq!(
            events,
            vec![OscEvent::Pwd("/tmp/bad%ZZ%2".to_string())]
        );
    }
}

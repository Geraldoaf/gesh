mod guards;
pub(crate) mod keys;
mod osc;
mod rcfile;
#[cfg(test)]
mod tests;

use crate::cli_io::{sanitize_terminal_text, shell_quote};
use crate::editor::{EditorAction, LineEditor};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use gesh_engine::{config::EngineConfig, write_prepared_snapshot, Engine, PreparedSnapshot};
use guards::{RawTerminalGuard, ReaderShutdownGuard, TerminalPanicHookGuard};
use keys::encode_key_for_pty;
use osc::{OscEvent, OscParser};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use rcfile::{generate_osc_token, write_temp_rcfile_with_token};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};

const MAX_DIR_HISTORY: usize = 256;
const MAX_SHELL_COMMANDS: usize = 4096;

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

struct DirHistory {
    current: String,
    back: Vec<String>,
    forward: Vec<String>,
    pending_nav: Option<String>,
}

impl DirHistory {
    fn new(initial: String) -> Self {
        Self {
            current: initial,
            back: Vec::new(),
            forward: Vec::new(),
            pending_nav: None,
        }
    }

    fn on_pwd(&mut self, new_pwd: String) {
        if new_pwd == self.current {
            return;
        }
        if self.pending_nav.as_deref() == Some(new_pwd.as_str()) {
            self.pending_nav = None;
            self.current = new_pwd;
            return;
        }
        self.pending_nav = None;
        if !self.current.is_empty() {
            if self.back.len() >= MAX_DIR_HISTORY {
                self.back.remove(0);
            }
            self.back
                .push(std::mem::replace(&mut self.current, new_pwd));
        } else {
            self.current = new_pwd;
        }
        self.forward.clear();
    }

    fn go_back(&mut self) -> Option<String> {
        let target = self.back.pop()?;
        if !self.current.is_empty() {
            self.forward
                .push(std::mem::replace(&mut self.current, target.clone()));
        } else {
            self.current = target.clone();
        }
        self.pending_nav = Some(target.clone());
        Some(target)
    }

    fn go_forward(&mut self) -> Option<String> {
        let target = self.forward.pop()?;
        if !self.current.is_empty() {
            self.back
                .push(std::mem::replace(&mut self.current, target.clone()));
        } else {
            self.current = target.clone();
        }
        self.pending_nav = Some(target.clone());
        Some(target)
    }
}

struct SharedState {
    pwd: String,
    dir_history: DirHistory,
    prev_cmd: Option<String>,
    pending_cmd: Option<(String, String)>, // (pwd, cmd) aguardando exit_code em OSC 133;D
}

pub(super) enum LoopEvent {
    Input(Event),
    InputError(std::io::Error),
    ShellCommands(Vec<String>),
    ShellPath(String),
    PromptReady {
        prompt_col: usize,
        prev_cmd: Option<String>,
    },
    PtyClosed,
}

struct EngineSlot {
    inner: Mutex<Option<Arc<RwLock<Engine>>>>,
    ready: Condvar,
}

impl EngineSlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn resolve(&self, engine: Arc<RwLock<Engine>>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(engine);
        self.ready.notify_all();
    }

    fn get_or_wait(&self) -> Arc<RwLock<Engine>> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(eng) = guard.as_ref() {
                return Arc::clone(eng);
            }
            guard = self.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Roda a sessão interativa do Bash iniciando o PTY/Bash imediatamente em paralelo
/// ao carregamento do histórico em disco (`Engine::open_default`).
pub fn run_pty_session_parallel() -> std::io::Result<()> {
    let engine_slot = Arc::new(EngineSlot::new());
    run_pty_session_with_slot(engine_slot)
}

fn run_pty_session_with_slot(engine_slot: Arc<EngineSlot>) -> std::io::Result<()> {
    let (cols, rows) = terminal::size().unwrap_or((120, 40));
    let (mut child, master, osc_token, rc_file) = spawn_pty_child(cols, rows)?;
    let loader_handle = spawn_engine_loader(Arc::clone(&engine_slot));

    let pty_reader = master
        .try_clone_reader()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut pty_writer = master
        .take_writer()
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let initial_pwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_string());

    let mode = Arc::new(AtomicU8::new(ShellMode::Passthrough as u8));
    let pty_closed = Arc::new(AtomicBool::new(false));
    let reader_panicked = Arc::new(AtomicBool::new(false));
    let prompt_col_atomic = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(SharedState {
        dir_history: DirHistory::new(initial_pwd.clone()),
        pwd: initial_pwd,
        prev_cmd: None,
        pending_cmd: None,
    }));

    let (tx, rx) = mpsc::channel::<LoopEvent>();
    let (compact_tx, compact_rx) = mpsc::sync_channel::<PreparedSnapshot>(2);

    // Thread dedicada de persistência/compactação em background (sem lock de Engine durante I/O)
    let compact_slot = Arc::clone(&engine_slot);
    let compact_handle = std::thread::spawn(move || {
        while let Ok(snap) = compact_rx.recv() {
            let res = write_prepared_snapshot(&snap);
            let eng_arc = compact_slot.get_or_wait();
            let mut eng = eng_arc.write().unwrap_or_else(|e| e.into_inner());
            if res.is_ok() {
                eng.confirm_snapshot_written(&snap);
            } else {
                eng.abort_pending_snapshot();
            }
        }
    });

    let _panic_hook_guard = TerminalPanicHookGuard::install();
    let reader_handle = spawn_pty_reader(
        pty_reader,
        osc_token,
        Arc::clone(&state),
        Arc::clone(&engine_slot),
        Arc::clone(&mode),
        Arc::clone(&pty_closed),
        Arc::clone(&reader_panicked),
        Arc::clone(&prompt_col_atomic),
        tx.clone(),
        compact_tx,
    );

    // Entra em raw mode no terminal real (guardado por RawTerminalGuard)
    let mut _raw_guard: Option<RawTerminalGuard> = None;
    let input_stop = Arc::new(AtomicBool::new(false));
    let mut input_handle: Option<std::thread::JoinHandle<()>> = None;
    let loop_result: std::io::Result<()> = (|| {
        terminal::enable_raw_mode()?;
        _raw_guard = Some(RawTerminalGuard);
        input_handle = Some(spawn_input_reader(tx, Arc::clone(&input_stop)));

        let mut editor = LineEditor::new();
        editor.set_terminal_size(cols, rows);
        let mut stdout = std::io::stdout();
        let mut cached_engine: Option<Arc<RwLock<Engine>>> = None;

        loop {
            if pty_closed.load(Ordering::Acquire) {
                break;
            }

            let ev = match rx.recv() {
                Ok(LoopEvent::PtyClosed) | Err(_) => break,
                Ok(LoopEvent::InputError(err)) => return Err(err),
                Ok(LoopEvent::ShellCommands(cmds)) => {
                    editor.add_shell_commands(cmds);
                    continue;
                }
                Ok(LoopEvent::ShellPath(path_var)) => {
                    editor.update_shell_path(&path_var);
                    continue;
                }
                Ok(LoopEvent::PromptReady {
                    prompt_col,
                    prev_cmd,
                }) => {
                    editor.set_prompt_col(prompt_col);
                    editor.set_prev_cmd(prev_cmd);
                    continue;
                }
                Ok(LoopEvent::Input(ev)) => ev,
            };

            if pty_closed.load(Ordering::Acquire) {
                break;
            }

            match ev {
                Event::Resize(new_cols, new_rows) => {
                    let _ = master.resize(PtySize {
                        rows: new_rows,
                        cols: new_cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                    editor.set_terminal_size(new_cols, new_rows);
                    if ShellMode::from_u8(mode.load(Ordering::Acquire)) == ShellMode::PromptEditing
                    {
                        let pwd = state.lock().unwrap_or_else(|e| e.into_inner()).pwd.clone();
                        editor.render(&mut stdout, &pwd, true)?;
                    }
                }
                Event::Paste(text) => match ShellMode::from_u8(mode.load(Ordering::Acquire)) {
                    ShellMode::Passthrough => {
                        let _ = pty_writer.write_all(text.as_bytes());
                        let _ = pty_writer.flush();
                    }
                    ShellMode::PromptEditing => {
                        let pwd = state.lock().unwrap_or_else(|e| e.into_inner()).pwd.clone();
                        let eng_arc =
                            cached_engine.get_or_insert_with(|| engine_slot.get_or_wait());
                        {
                            let eng = eng_arc.read().unwrap_or_else(|e| e.into_inner());
                            editor.handle_paste(&text, &eng, &pwd);
                        }
                        editor.render(&mut stdout, &pwd, true)?;
                    }
                },
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    match ShellMode::from_u8(mode.load(Ordering::Acquire)) {
                        ShellMode::Passthrough => {
                            if let Some((bytes, len)) = encode_key_for_pty(key) {
                                let _ = pty_writer.write_all(&bytes[..len]);
                                let _ = pty_writer.flush();
                            }
                        }
                        ShellMode::PromptEditing => {
                            handle_prompt_key(
                                key,
                                &mut editor,
                                &mut stdout,
                                &mut pty_writer,
                                &state,
                                &mode,
                                &prompt_col_atomic,
                                &engine_slot,
                                &mut cached_engine,
                            )?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();

    input_stop.store(true, Ordering::Release);
    let panicked = reader_panicked.load(Ordering::Acquire);
    if loop_result.is_err() || panicked {
        let _ = child.kill();
    }
    let child_exit = child.wait().ok().map(|s| s.exit_code()).unwrap_or(0);
    if let Some(handle) = input_handle {
        let _ = handle.join();
    }
    let _ = reader_handle.join();
    let _ = compact_handle.join();
    let _ = loader_handle.join();
    drop(rc_file);
    drop(_raw_guard);
    drop(_panic_hook_guard);

    if panicked {
        return Err(std::io::Error::other("PTY reader thread panicked"));
    }
    if loop_result.is_ok() && child_exit != 0 {
        std::process::exit(i32::try_from(child_exit).unwrap_or(1));
    }

    loop_result
}

type SpawnedPty = (
    Box<dyn portable_pty::Child + Send + Sync>,
    Box<dyn portable_pty::MasterPty + Send>,
    String,
    rcfile::TempRcFile,
);

fn spawn_pty_child(cols: u16, rows: u16) -> std::io::Result<SpawnedPty> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    // Gera token por sessão e grava rcfile temporário privado (0o700 dir, 0o600 file)
    let osc_token = generate_osc_token()?;
    let rc_file = write_temp_rcfile_with_token(&osc_token)?;

    let mut cmd = CommandBuilder::new("bash");
    cmd.arg("--rcfile");
    cmd.arg(rc_file.path());
    cmd.arg("-i");
    if let Ok(cwd) = std::env::current_dir() {
        cmd.cwd(cwd);
    }
    cmd.env("GESH_ACTIVE", "1");
    if let Ok(exe) = std::env::current_exe() {
        cmd.env("GESH_BIN", &exe);
    }

    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    drop(pair.slave);
    Ok((child, pair.master, osc_token, rc_file))
}

fn spawn_engine_loader(slot_loader: Arc<EngineSlot>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let engine = match Engine::open_default() {
            Ok(e) => e,
            Err(err) => {
                let err_msg = err.to_string();
                let safe_err = sanitize_terminal_text(&err_msg);
                eprintln!(
                    "gesh: aviso: erro ao abrir banco de histórico ({safe_err}); iniciando em memória."
                );
                Engine::in_memory(EngineConfig::default())
            }
        };
        slot_loader.resolve(Arc::new(RwLock::new(engine)));
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_pty_reader(
    mut pty_reader: Box<dyn Read + Send>,
    osc_token: String,
    state_reader: Arc<Mutex<SharedState>>,
    slot_reader: Arc<EngineSlot>,
    mode_reader: Arc<AtomicU8>,
    pty_closed_reader: Arc<AtomicBool>,
    reader_panicked_flag: Arc<AtomicBool>,
    prompt_col_reader: Arc<AtomicUsize>,
    tx_pty: mpsc::Sender<LoopEvent>,
    compact_tx: mpsc::SyncSender<PreparedSnapshot>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _shutdown_guard = ReaderShutdownGuard {
            pty_closed: pty_closed_reader,
            panicked: reader_panicked_flag,
            tx: tx_pty.clone(),
        };
        let mut buf = [0u8; 32768];
        let mut parser = OscParser::with_token(osc_token);
        let mut visible = Vec::with_capacity(32768);
        let mut events = Vec::new();
        let mut stdout = std::io::stdout();
        let mut cached_engine: Option<Arc<RwLock<Engine>>> = None;

        loop {
            match pty_reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    parser.feed(&buf[..n], &mut visible, &mut events);
                    if !visible.is_empty() {
                        let _ = stdout.write_all(&visible);
                        let _ = stdout.flush();
                    }
                    for ev in events.drain(..) {
                        handle_osc_event(
                            ev,
                            &parser,
                            &mut stdout,
                            &state_reader,
                            &slot_reader,
                            &mode_reader,
                            &prompt_col_reader,
                            &tx_pty,
                            &compact_tx,
                            &mut cached_engine,
                        );
                    }
                }
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_osc_event(
    ev: OscEvent,
    parser: &OscParser,
    stdout: &mut std::io::Stdout,
    state_reader: &Mutex<SharedState>,
    slot_reader: &EngineSlot,
    mode_reader: &AtomicU8,
    prompt_col_reader: &AtomicUsize,
    tx_pty: &mpsc::Sender<LoopEvent>,
    compact_tx: &mpsc::SyncSender<PreparedSnapshot>,
    cached_engine: &mut Option<Arc<RwLock<Engine>>>,
) {
    match ev {
        OscEvent::Pwd(new_pwd) => {
            let mut st = state_reader.lock().unwrap_or_else(|e| e.into_inner());
            st.pwd = new_pwd.clone();
            st.dir_history.on_pwd(new_pwd);
        }
        OscEvent::ShellCommands(cmds) => {
            let _ = tx_pty.send(LoopEvent::ShellCommands(cmds));
        }
        OscEvent::ShellPath(path_var) => {
            let _ = tx_pty.send(LoopEvent::ShellPath(path_var));
        }
        OscEvent::CommandDone(exit_code) => {
            let record_data = {
                let mut st = state_reader.lock().unwrap_or_else(|e| e.into_inner());
                st.pending_cmd.take().map(|(pwd, cmd_str)| {
                    let prev = if cmd_str.starts_with(' ') {
                        None
                    } else {
                        st.prev_cmd.replace(cmd_str.clone())
                    };
                    (pwd, prev, cmd_str)
                })
            };
            if let Some((pwd, prev, cmd_str)) = record_data {
                let eng_arc = cached_engine.get_or_insert_with(|| slot_reader.get_or_wait());
                let snap = {
                    let mut eng = eng_arc.write().unwrap_or_else(|e| e.into_inner());
                    eng.record_with_prev_deferred_compact(
                        &pwd,
                        prev.as_deref(),
                        &cmd_str,
                        exit_code,
                    )
                };
                if let Some(snap) = snap {
                    if compact_tx.try_send(snap).is_err() {
                        let mut eng = eng_arc.write().unwrap_or_else(|e| e.into_inner());
                        eng.abort_pending_snapshot();
                    }
                }
            }
        }
        OscEvent::PromptReady => {
            let eng_arc = cached_engine.get_or_insert_with(|| slot_reader.get_or_wait());
            {
                let mut eng = eng_arc.write().unwrap_or_else(|e| e.into_inner());
                let _ = eng.reload_tail();
            }
            let p_col = parser.prompt_col();
            prompt_col_reader.store(p_col, Ordering::Release);
            let prev = state_reader
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prev_cmd
                .clone();

            // Salva posição do cursor logo após o prompt (DECSC) e ativa bracketed paste
            let _ = stdout.write_all(b"\x1b7\x1b[?2004h");
            let _ = stdout.flush();
            mode_reader.store(ShellMode::PromptEditing as u8, Ordering::Release);
            let _ = tx_pty.send(LoopEvent::PromptReady {
                prompt_col: p_col,
                prev_cmd: prev,
            });
        }
    }
}

fn spawn_input_reader(
    tx_input: mpsc::Sender<LoopEvent>,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    const MAX_CONSECUTIVE_INPUT_ERRORS: u32 = 32;
    std::thread::spawn(move || {
        let mut consecutive_errors = 0u32;
        while !stop_flag.load(Ordering::Acquire) {
            match event::poll(std::time::Duration::from_millis(50)) {
                Ok(true) => match event::read() {
                    Ok(ev) => {
                        consecutive_errors = 0;
                        if tx_input.send(LoopEvent::Input(ev)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        if consecutive_errors >= MAX_CONSECUTIVE_INPUT_ERRORS {
                            let _ = tx_input.send(LoopEvent::InputError(err));
                            break;
                        }
                    }
                },
                Ok(false) => {
                    consecutive_errors = 0;
                    continue;
                }
                Err(err) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= MAX_CONSECUTIVE_INPUT_ERRORS {
                        let _ = tx_input.send(LoopEvent::InputError(err));
                        break;
                    }
                }
            }
        }
    })
}

fn exit_prompt_mode(
    stdout: &mut std::io::Stdout,
    mode: &AtomicU8,
    pty_writer: &mut dyn Write,
    term_seq: &[u8],
    pty_bytes: &[u8],
    append_newline: bool,
) -> std::io::Result<()> {
    stdout.write_all(term_seq)?;
    stdout.flush()?;
    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
    pty_writer.write_all(pty_bytes)?;
    if append_newline {
        pty_writer.write_all(b"\n")?;
    }
    pty_writer.flush()
}

#[allow(clippy::too_many_arguments)]
fn handle_prompt_key(
    key: crossterm::event::KeyEvent,
    editor: &mut LineEditor,
    stdout: &mut std::io::Stdout,
    pty_writer: &mut dyn Write,
    state: &Mutex<SharedState>,
    mode: &AtomicU8,
    prompt_col_atomic: &AtomicUsize,
    engine_slot: &EngineSlot,
    cached_engine: &mut Option<Arc<RwLock<Engine>>>,
) -> std::io::Result<()> {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if alt && matches!(key.code, KeyCode::Left | KeyCode::Right) {
        let (pwd, nav_target) = {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            let target = if key.code == KeyCode::Left {
                st.dir_history.go_back()
            } else {
                st.dir_history.go_forward()
            };
            (st.pwd.clone(), target)
        };
        if let Some(target_dir) = nav_target {
            let cd_cmd = format!("cd -- {}", shell_quote(&target_dir));
            editor.set_prompt_col(prompt_col_atomic.load(Ordering::Acquire));
            editor.render_exit(stdout, &pwd, Some(&cd_cmd), true)?;
            exit_prompt_mode(
                stdout,
                mode,
                pty_writer,
                b"\x1b[?2004l",
                cd_cmd.as_bytes(),
                true,
            )?;
        }
        return Ok(());
    }

    let pwd = state.lock().unwrap_or_else(|e| e.into_inner()).pwd.clone();
    let eng_arc = cached_engine.get_or_insert_with(|| engine_slot.get_or_wait());
    let action = {
        let eng = eng_arc.read().unwrap_or_else(|e| e.into_inner());
        editor.handle_key(key, &eng, &pwd)
    };

    match action {
        EditorAction::Continue => editor.render(stdout, &pwd, true),
        EditorAction::Submit(line) => {
            editor.render_exit(stdout, &pwd, Some(&line), true)?;
            if !line.trim().is_empty() {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.pending_cmd = Some((pwd, line.clone()));
            }
            exit_prompt_mode(
                stdout,
                mode,
                pty_writer,
                b"\x1b[?2004l",
                line.as_bytes(),
                true,
            )
        }
        EditorAction::Interrupt => {
            editor.render_exit(stdout, &pwd, Some("^C"), false)?;
            exit_prompt_mode(stdout, mode, pty_writer, b"\x1b[?2004l", &[0x03], false)
        }
        EditorAction::Eof => {
            exit_prompt_mode(stdout, mode, pty_writer, b"\x1b[?2004l", &[0x04], false)
        }
        EditorAction::ClearScreen => exit_prompt_mode(
            stdout,
            mode,
            pty_writer,
            b"\x1b[2J\x1b[H\x1b[?2004l",
            b"",
            true,
        ),
    }
}

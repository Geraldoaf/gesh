use crate::editor::{EditorAction, LineEditor};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal;
use gesh_engine::{
    config::EngineConfig, write_prepared_snapshot, Engine, PreparedSnapshot,
};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, RwLock};
use unicode_width::UnicodeWidthChar;

const INIT_BASH: &str = include_str!("../../../shell/init.bash");
const MAX_DIR_HISTORY: usize = 256;
const MAX_OSC_BYTES: usize = 64 * 1024;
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

enum LoopEvent {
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

fn restore_terminal_modes() {
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(b"\x1b[?2004l\x1b[?2026l");
    let _ = stdout.flush();
    let _ = terminal::disable_raw_mode();
}

struct RawTerminalGuard;

impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        restore_terminal_modes();
    }
}

struct ReaderShutdownGuard {
    pty_closed: Arc<AtomicBool>,
    panicked: Arc<AtomicBool>,
    tx: mpsc::Sender<LoopEvent>,
}

impl Drop for ReaderShutdownGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.panicked.store(true, Ordering::Release);
        }
        self.pty_closed.store(true, Ordering::Release);
        let _ = self.tx.send(LoopEvent::PtyClosed);
    }
}

type PanicHookFn = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

struct PanicHookSlot {
    depth: usize,
    prev: Option<Arc<Mutex<Option<PanicHookFn>>>>,
}

static PANIC_HOOK_SLOT: Mutex<PanicHookSlot> = Mutex::new(PanicHookSlot {
    depth: 0,
    prev: None,
});

struct TerminalPanicHookGuard;

impl TerminalPanicHookGuard {
    fn install() -> Self {
        let mut slot = PANIC_HOOK_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        if slot.depth == 0 {
            let prev_hook = std::panic::take_hook();
            let prev_cell = Arc::new(Mutex::new(Some(prev_hook)));
            let prev_for_hook = Arc::clone(&prev_cell);
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal_modes();
                if let Some(ref prev) = *prev_for_hook.lock().unwrap_or_else(|e| e.into_inner()) {
                    prev(info);
                }
            }));
            slot.prev = Some(prev_cell);
        }
        slot.depth += 1;
        Self
    }
}

impl Drop for TerminalPanicHookGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            restore_terminal_modes();
            let mut slot = PANIC_HOOK_SLOT.lock().unwrap_or_else(|e| e.into_inner());
            slot.depth = slot.depth.saturating_sub(1);
            return;
        }
        let mut slot = PANIC_HOOK_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        slot.depth = slot.depth.saturating_sub(1);
        if slot.depth == 0 {
            let _wrapper = std::panic::take_hook();
            if let Some(prev_cell) = slot.prev.take() {
                if let Some(prev_hook) =
                    prev_cell.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    std::panic::set_hook(prev_hook);
                }
            }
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

    // Gera token por sessão e grava rcfile temporário privado (0o700 dir, 0o600 file)
    let osc_token = generate_osc_token()?;
    let rc_file = write_temp_rcfile_with_token(&osc_token)?;

    let mut cmd = CommandBuilder::new("bash");
    cmd.arg("--rcfile");
    cmd.arg(rc_file.path());
    cmd.arg("-i");
    cmd.env("GESH_ACTIVE", "1");
    if let Ok(exe) = std::env::current_exe() {
        cmd.env("GESH_BIN", &exe);
    }

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    drop(pair.slave);

    // Inicia o carregamento do motor em paralelo imediatamente após disparar o processo bash
    let slot_loader = Arc::clone(&engine_slot);
    let loader_handle = std::thread::spawn(move || {
        let engine = match Engine::open_default() {
            Ok(e) => e,
            Err(err) => {
                let err_msg = err.to_string();
                let safe_err = crate::shell_env::sanitize_terminal_text(&err_msg);
                eprintln!(
                    "gesh: aviso: erro ao abrir banco de histórico ({safe_err}); iniciando em memória."
                );
                Engine::in_memory(EngineConfig::default())
            }
        };
        slot_loader.resolve(Arc::new(RwLock::new(engine)));
    });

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

    // Thread dedicada de persistência/compactação em background (sem lock de Engine)
    let compact_handle = std::thread::spawn(move || {
        while let Ok(snap) = compact_rx.recv() {
            let _ = write_prepared_snapshot(&snap);
        }
    });

    let _panic_hook_guard = TerminalPanicHookGuard::install();

    // Thread 1: lê saída do Bash PTY, processa OSC 7 / 133 / 1337 e repassa ao terminal
    let state_reader = Arc::clone(&state);
    let slot_reader = Arc::clone(&engine_slot);
    let mode_reader = Arc::clone(&mode);
    let pty_closed_reader = Arc::clone(&pty_closed);
    let reader_panicked_flag = Arc::clone(&reader_panicked);
    let prompt_col_reader = Arc::clone(&prompt_col_atomic);
    let tx_pty = tx.clone();
    let reader_handle = std::thread::spawn(move || {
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
                        match ev {
                            OscEvent::Pwd(new_pwd) => {
                                let mut st =
                                    state_reader.lock().unwrap_or_else(|e| e.into_inner());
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
                                    let mut st =
                                        state_reader.lock().unwrap_or_else(|e| e.into_inner());
                                    st.pending_cmd.take().map(|(pwd, cmd_str)| {
                                        let prev = st.prev_cmd.replace(cmd_str.clone());
                                        (pwd, prev, cmd_str)
                                    })
                                };
                                if let Some((pwd, prev, cmd_str)) = record_data {
                                    let eng_arc = cached_engine
                                        .get_or_insert_with(|| slot_reader.get_or_wait());
                                    let snap = {
                                        let mut eng =
                                            eng_arc.write().unwrap_or_else(|e| e.into_inner());
                                        eng.record_with_prev_deferred_compact(
                                            &pwd,
                                            prev.as_deref(),
                                            &cmd_str,
                                            exit_code,
                                        )
                                    };
                                    if let Some(snap) = snap {
                                        let _ = compact_tx.try_send(snap);
                                    }
                                }
                            }
                            OscEvent::PromptReady => {
                                let eng_arc = cached_engine
                                    .get_or_insert_with(|| slot_reader.get_or_wait());
                                {
                                    let mut eng =
                                        eng_arc.write().unwrap_or_else(|e| e.into_inner());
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
                                mode_reader
                                    .store(ShellMode::PromptEditing as u8, Ordering::Release);
                                let _ = tx_pty.send(LoopEvent::PromptReady {
                                    prompt_col: p_col,
                                    prev_cmd: prev,
                                });
                            }
                        }
                    }
                }
            }
        }
    });

    // Entra em raw mode no terminal real (guardado por RawTerminalGuard)
    let mut _raw_guard: Option<RawTerminalGuard> = None;
    let input_stop = Arc::new(AtomicBool::new(false));
    let mut input_handle: Option<std::thread::JoinHandle<()>> = None;
    let loop_result: std::io::Result<()> = (|| {
        terminal::enable_raw_mode()?;
        _raw_guard = Some(RawTerminalGuard);

        // Thread dedicada de leitura de eventos de stdin com poll periódico para shutdown limpo
        let tx_input = tx;
        let stop_flag = Arc::clone(&input_stop);
        input_handle = Some(std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                match event::poll(std::time::Duration::from_millis(50)) {
                    Ok(true) => match event::read() {
                        Ok(ev) => {
                            if tx_input.send(LoopEvent::Input(ev)).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx_input.send(LoopEvent::InputError(err));
                            break;
                        }
                    },
                    Ok(false) => continue,
                    Err(err) => {
                        let _ = tx_input.send(LoopEvent::InputError(err));
                        break;
                    }
                }
            }
        }));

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
                    let _ = pair.master.resize(PtySize {
                        rows: new_rows,
                        cols: new_cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                    editor.set_terminal_size(new_cols, new_rows);
                    if ShellMode::from_u8(mode.load(Ordering::Acquire)) == ShellMode::PromptEditing
                    {
                        let pwd = state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .pwd
                            .clone();
                        editor.render(&mut stdout, &pwd, true)?;
                    }
                }
                Event::Paste(text) => {
                    match ShellMode::from_u8(mode.load(Ordering::Acquire)) {
                        ShellMode::Passthrough => {
                            let _ = pty_writer.write_all(text.as_bytes());
                            let _ = pty_writer.flush();
                        }
                        ShellMode::PromptEditing => {
                            let pwd = state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .pwd
                                .clone();
                            let eng_arc =
                                cached_engine.get_or_insert_with(|| engine_slot.get_or_wait());
                            {
                                let eng = eng_arc.read().unwrap_or_else(|e| e.into_inner());
                                editor.handle_paste(&text, &eng, &pwd);
                            }
                            editor.render(&mut stdout, &pwd, true)?;
                        }
                    }
                }
                Event::Key(key) => {
                    match ShellMode::from_u8(mode.load(Ordering::Acquire)) {
                        ShellMode::Passthrough => {
                            if let Some((bytes, len)) = encode_key_for_pty(key) {
                                let _ = pty_writer.write_all(&bytes[..len]);
                                let _ = pty_writer.flush();
                            }
                        }
                        ShellMode::PromptEditing => {
                            let alt = key.modifiers.contains(KeyModifiers::ALT);
                            if alt && matches!(key.code, KeyCode::Left | KeyCode::Right) {
                                let (pwd, nav_target) = {
                                    let mut st =
                                        state.lock().unwrap_or_else(|e| e.into_inner());
                                    let target = if key.code == KeyCode::Left {
                                        st.dir_history.go_back()
                                    } else {
                                        st.dir_history.go_forward()
                                    };
                                    (st.pwd.clone(), target)
                                };
                                if let Some(target_dir) = nav_target {
                                    let cd_cmd =
                                        format!("cd -- {}", shell_escape_arg(&target_dir));
                                    editor.set_prompt_col(
                                        prompt_col_atomic.load(Ordering::Acquire),
                                    );
                                    editor.render_exit(&mut stdout, &pwd, Some(&cd_cmd), true)?;
                                    stdout.write_all(b"\x1b[?2004l")?;
                                    stdout.flush()?;
                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    pty_writer.write_all(cd_cmd.as_bytes())?;
                                    pty_writer.write_all(b"\n")?;
                                    pty_writer.flush()?;
                                }
                                continue;
                            }

                            let pwd = state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .pwd
                                .clone();
                            let eng_arc =
                                cached_engine.get_or_insert_with(|| engine_slot.get_or_wait());
                            let action = {
                                let eng = eng_arc.read().unwrap_or_else(|e| e.into_inner());
                                editor.handle_key(key, &eng, &pwd)
                            };

                            match action {
                                EditorAction::Continue => {
                                    editor.render(&mut stdout, &pwd, true)?;
                                }
                                EditorAction::Submit(line) => {
                                    editor.render_exit(&mut stdout, &pwd, Some(&line), true)?;
                                    stdout.write_all(b"\x1b[?2004l")?;
                                    stdout.flush()?;

                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    if !line.trim().is_empty() {
                                        let mut st =
                                            state.lock().unwrap_or_else(|e| e.into_inner());
                                        st.pending_cmd = Some((pwd, line.clone()));
                                    }

                                    pty_writer.write_all(line.as_bytes())?;
                                    pty_writer.write_all(b"\n")?;
                                    pty_writer.flush()?;
                                }
                                EditorAction::Interrupt => {
                                    editor.render_exit(&mut stdout, &pwd, Some("^C"), false)?;
                                    stdout.write_all(b"\x1b[?2004l")?;
                                    stdout.flush()?;
                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    pty_writer.write_all(&[0x03])?; // Ctrl+C
                                    pty_writer.flush()?;
                                }
                                EditorAction::Eof => {
                                    stdout.write_all(b"\x1b[?2004l")?;
                                    stdout.flush()?;
                                    mode.store(ShellMode::Passthrough as u8, Ordering::Release);
                                    pty_writer.write_all(&[0x04])?; // Ctrl+D
                                    pty_writer.flush()?;
                                }
                                EditorAction::ClearScreen => {
                                    write!(stdout, "\x1b[2J\x1b[H\x1b[?2004l")?;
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

struct TempRcFile(PathBuf);

impl TempRcFile {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRcFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn current_uid_or_pid() -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata("/proc/self") {
            return meta.uid();
        }
    }
    std::process::id()
}

fn pick_runtime_rc_dir_from(
    xdg_runtime_dir: Option<&str>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
    uid_or_pid: u32,
) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join("gesh");
    }
    if let Some(dir) = xdg_data_home.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join("gesh").join("run");
    }
    if let Some(dir) = home.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir)
            .join(".local")
            .join("share")
            .join("gesh")
            .join("run");
    }
    std::env::temp_dir().join(format!("gesh-run-{uid_or_pid}"))
}

fn generate_osc_token() -> std::io::Result<String> {
    let mut raw = [0u8; 16];
    #[cfg(unix)]
    {
        let mut file = std::fs::File::open("/dev/urandom")?;
        file.read_exact(&mut raw)?;
    }
    #[cfg(not(unix))]
    {
        static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let pid = std::process::id() as u64;
        let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
        let hi = (now.as_nanos() as u64)
            ^ pid.rotate_left(17)
            ^ seq.wrapping_mul(0x9e3779b97f4a7c15);
        let lo = ((now.as_nanos() >> 64) as u64) ^ now.as_secs().rotate_left(31) ^ seq;
        raw[..8].copy_from_slice(&hi.to_le_bytes());
        raw[8..].copy_from_slice(&lo.to_le_bytes());
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in &raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        if let Ok(meta) = std::fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "diretório privado inválido ou symlink inesperado: {}",
                        dir.display()
                    ),
                ));
            }
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let meta = std::fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "diretório privado inválido ou symlink inesperado: {}",
                    dir.display()
                ),
            ));
        }
        if let Ok(self_meta) = std::fs::metadata("/proc/self") {
            if meta.uid() != self_meta.uid() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "diretório privado não pertence ao usuário atual: {}",
                        dir.display()
                    ),
                ));
            }
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn write_temp_rcfile_with_token(token: &str) -> std::io::Result<TempRcFile> {
    let xdg_runtime = std::env::var("XDG_RUNTIME_DIR").ok();
    let xdg_data = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    let dir = pick_runtime_rc_dir_from(
        xdg_runtime.as_deref(),
        xdg_data.as_deref(),
        home.as_deref(),
        current_uid_or_pid(),
    );
    write_temp_rcfile_in_with_token(&dir, Some(token))
}

#[cfg(test)]
fn write_temp_rcfile_in(dir: &Path) -> std::io::Result<TempRcFile> {
    write_temp_rcfile_in_with_token(dir, None)
}

fn write_temp_rcfile_in_with_token(
    dir: &Path,
    token: Option<&str>,
) -> std::io::Result<TempRcFile> {
    static RC_SEQ: AtomicU64 = AtomicU64::new(0);
    ensure_private_dir(dir)?;

    let pid = std::process::id();
    let seq = RC_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("gesh-rc-{pid}-{seq}.bash"));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(&path)?;
    let guard = TempRcFile(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }

    let token_line = match token {
        Some(tok) if !tok.is_empty() => {
            let escaped = tok.replace('\'', "'\\''");
            format!("_GESH_OSC_TOKEN='{escaped}'\n")
        }
        _ => String::new(),
    };

    let content = format!(
        r#"# Wrapper rcfile gerado pelo gesh
{token_line}if [[ -f "$HOME/.bashrc" ]]; then
  # Evita carregar o ble.sh antigo quando rodando dentro do gesh
  if command grep -qE 'blesh/ble\.sh|ble-attach' "$HOME/.bashrc" 2>/dev/null; then
    source <(command sed -E '/blesh\/ble\.sh|ble-attach/c\:' "$HOME/.bashrc")
  else
    source "$HOME/.bashrc"
  fi
fi
{INIT_BASH}
unset _GESH_OSC_TOKEN
command rm -f -- "${{BASH_SOURCE[0]}}" 2>/dev/null || true
"#
    );
    file.write_all(content.as_bytes())?;
    file.flush()?;
    Ok(guard)
}

fn shell_escape_arg(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-' | b'+'))
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Rastreia a largura visual da última linha visível (ignorando sequências ANSI/OSC)
/// para calcular `prompt_col` quando `OSC 133;B` dispara sem precisar de query CPR.
struct PromptLineTracker {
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
    fn new() -> Self {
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
enum OscEvent {
    Pwd(String),
    CommandDone(i32),
    PromptReady,
    ShellCommands(Vec<String>),
    ShellPath(String),
}

/// Compara duas fatias de bytes em tempo constante.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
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
struct OscParser {
    state: ParserState,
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
    fn new() -> Self {
        Self {
            state: ParserState::Normal,
            osc_buf: Vec::new(),
            line_tracker: PromptLineTracker::new(),
            last_prompt_col: 0,
            auth_token: None,
        }
    }

    fn with_token(token: String) -> Self {
        Self {
            state: ParserState::Normal,
            osc_buf: Vec::new(),
            line_tracker: PromptLineTracker::new(),
            last_prompt_col: 0,
            auth_token: Some(token),
        }
    }

    fn prompt_col(&self) -> usize {
        self.last_prompt_col
    }

    fn feed(&mut self, data: &[u8], visible: &mut Vec<u8>, events: &mut Vec<OscEvent>) {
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
fn encode_key_for_pty(key: KeyEvent) -> Option<([u8; 8], usize)> {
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

#[cfg(test)]
mod tests {
    use super::{
        mpsc, shell_escape_arg, write_prepared_snapshot, Arc, DirHistory, Engine, EngineConfig,
        EngineSlot, OscEvent, OscParser, PreparedSnapshot, RwLock,
    };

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
        assert_eq!(parser.prompt_col(), 8);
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

    #[test]
    fn osc_parser_1337_gesh_cmds_and_prompt_col_with_ansi_and_unicode() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        parser.feed(
            b"\x1b]1337;gesh_cmds=ll,gst,my_fn\x07line1\r\n\x1b[32m~/ble\x1b[0m \xF0\x9F\xA6\x80 > \x1b]133;B\x07",
            &mut visible,
            &mut events,
        );
        // OSC 1337 and OSC 133 are stripped from visible output
        assert_eq!(visible, b"line1\r\n\x1b[32m~/ble\x1b[0m \xF0\x9F\xA6\x80 > ");
        // Visual width after `\r\n`: "~/ble" (5) + " " (1) + "🦀" (2) + " > " (3) = 11
        assert_eq!(parser.prompt_col(), 11);
        assert_eq!(
            events,
            vec![
                OscEvent::ShellCommands(vec![
                    "ll".to_string(),
                    "gst".to_string(),
                    "my_fn".to_string(),
                ]),
                OscEvent::PromptReady,
            ]
        );
    }

    #[test]
    fn dir_history_back_forward_and_escaping() {
        let mut hist = DirHistory::new("/a".to_string());
        hist.on_pwd("/b".to_string());
        hist.on_pwd("/c".to_string());
        // Same pwd is ignored
        hist.on_pwd("/c".to_string());

        // Go back to /b and /a
        assert_eq!(hist.go_back().as_deref(), Some("/b"));
        hist.on_pwd("/b".to_string());
        assert_eq!(hist.go_back().as_deref(), Some("/a"));
        hist.on_pwd("/a".to_string());
        assert_eq!(hist.go_back(), None);

        // Forward back to /b
        assert_eq!(hist.go_forward().as_deref(), Some("/b"));
        hist.on_pwd("/b".to_string());

        // Manual cd to /d clears forward stack
        hist.on_pwd("/d".to_string());
        assert_eq!(hist.go_forward(), None);
        assert_eq!(hist.go_back().as_deref(), Some("/b"));

        assert_eq!(shell_escape_arg("/tmp/foo"), "/tmp/foo");
        assert_eq!(shell_escape_arg("/tmp/my dir's"), "'/tmp/my dir'\\''s'");
    }

    #[test]
    fn osc_parser_1337_gesh_path_consumed_internally() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        parser.feed(
            b"ok\x1b]1337;gesh_path=/a:/b\x07!",
            &mut visible,
            &mut events,
        );
        assert_eq!(visible, b"ok!");
        assert_eq!(events, vec![OscEvent::ShellPath("/a:/b".to_string())]);
    }

    #[test]
    fn private_temp_rcfile_has_strict_perms_unique_names_and_raii_cleanup() {
        use std::path::PathBuf;

        // Verify fallback directory priority
        assert_eq!(
            super::pick_runtime_rc_dir_from(Some("/run/u1000"), Some("/data"), Some("/home/u"), 1000),
            PathBuf::from("/run/u1000/gesh")
        );
        assert_eq!(
            super::pick_runtime_rc_dir_from(None, Some("/data"), Some("/home/u"), 1000),
            PathBuf::from("/data/gesh/run")
        );
        assert_eq!(
            super::pick_runtime_rc_dir_from(None, Some(""), Some("/home/u"), 1000),
            PathBuf::from("/home/u/.local/share/gesh/run")
        );
        assert_eq!(
            super::pick_runtime_rc_dir_from(None, None, None, 1000),
            std::env::temp_dir().join("gesh-run-1000")
        );

        let base = tempfile::tempdir().unwrap();
        let run_dir = base.path().join("private/gesh");

        let rc1 = super::write_temp_rcfile_in(&run_dir).unwrap();
        let rc2 = super::write_temp_rcfile_in(&run_dir).unwrap();

        let p1 = rc1.path().to_path_buf();
        let p2 = rc2.path().to_path_buf();
        assert_ne!(p1, p2);
        assert!(p1.exists());
        assert!(p2.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777;
            let f1_mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
            let f2_mode = std::fs::metadata(&p2).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(f1_mode, 0o600);
            assert_eq!(f2_mode, 0o600);
        }

        drop(rc1);
        assert!(!p1.exists());
        assert!(p2.exists());

        drop(rc2);
        assert!(!p2.exists());
    }

    #[test]
    fn engine_slot_resolves_across_threads_and_caches_locally() {
        let slot = Arc::new(EngineSlot::new());
        let slot_loader = Arc::clone(&slot);

        let loader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(15));
            let engine = Arc::new(RwLock::new(Engine::in_memory(EngineConfig::default())));
            slot_loader.resolve(engine);
        });

        let first = slot.get_or_wait();
        let second = slot.get_or_wait();
        assert!(Arc::ptr_eq(&first, &second));

        {
            let guard = first.read().unwrap_or_else(|e| e.into_inner());
            assert!(guard.suggest_with_prev("/tmp", None, "echo", 5).is_empty());
        }

        loader.join().unwrap();
    }

    #[test]
    fn background_compaction_channel_writes_prepared_snapshot_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");
        let mut engine = Engine::open(db_path.clone(), EngineConfig::default()).unwrap();

        let (tx, rx) = mpsc::sync_channel::<PreparedSnapshot>(2);
        let compact_handle = std::thread::spawn(move || {
            while let Ok(snap) = rx.recv() {
                write_prepared_snapshot(&snap).unwrap();
            }
        });

        // Seed both an exact command and a Markov transition before triggering compaction.
        assert!(engine
            .record_with_prev_deferred_compact(
                "/tmp/proj",
                None,
                "cargo test --workspace --locked",
                0,
            )
            .is_none());
        assert!(engine
            .record_with_prev_deferred_compact(
                "/tmp/proj",
                Some("git checkout main"),
                "cargo clippy --all-targets",
                0,
            )
            .is_none());

        let pad = "x".repeat(120);
        let mut compacted = false;
        for i in 0..4000 {
            let cmd = format!("echo filler_{i}_{pad}");
            if let Some(snap) =
                engine.record_with_prev_deferred_compact("/tmp/filler", None, &cmd, 0)
            {
                tx.send(snap).unwrap();
                compacted = true;
                break;
            }
        }
        assert!(compacted, "expected WAL delta to trigger prepared snapshot");

        drop(tx);
        compact_handle.join().unwrap();
        drop(engine);

        let snap_path = dir.path().join("snapshot.bin");
        assert!(snap_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&snap_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reopened = Engine::open(db_path, EngineConfig::default()).unwrap();
        let exact = reopened.suggest_with_prev("/tmp/proj", None, "cargo test", 5);
        assert!(
            exact
                .iter()
                .any(|s| s.command == "cargo test --workspace --locked"),
            "expected exact suggestion to survive prepared snapshot roundtrip"
        );
        let markov =
            reopened.suggest_with_prev("/tmp/proj", Some("git checkout main"), "cargo c", 5);
        assert!(
            markov.iter().any(|s| {
                s.command == "cargo clippy --all-targets"
                    && s.source == gesh_engine::SuggestionSource::Markov
            }),
            "expected Markov suggestion to survive prepared snapshot roundtrip"
        );
        // Under default strict_dir = true, unrelated directories remain isolated empty.
        assert!(reopened
            .suggest_with_prev("/tmp/other", Some("git checkout main"), "cargo c", 5)
            .is_empty());
    }

    #[test]
    fn osc_parser_enforces_max_osc_bytes_cap_and_recovers() {
        let mut parser = OscParser::new();
        let mut visible = Vec::new();
        let mut events = Vec::new();

        // Exceed MAX_OSC_BYTES in ParserState::Osc
        let mut payload = Vec::with_capacity(super::MAX_OSC_BYTES + 64);
        payload.extend_from_slice(b"\x1b]133;B");
        payload.resize(payload.len() + super::MAX_OSC_BYTES + 10, b'x');
        payload.push(0x07);
        // Subsequent valid OSC must still work after parser resets to Normal
        payload.extend_from_slice(b"\x1b]133;D;7\x07");

        parser.feed(&payload, &mut visible, &mut events);
        assert_eq!(events, vec![OscEvent::CommandDone(7)]);
        assert!(visible.starts_with(b"\x1b]133;B"));
        assert!(visible.ends_with(b"\x07"));

        // Exceed MAX_OSC_BYTES in ParserState::OscEsc (non-ST ESC inside capped payload)
        let mut esc_payload = Vec::with_capacity(super::MAX_OSC_BYTES + 16);
        esc_payload.extend_from_slice(b"\x1b]");
        esc_payload.resize(2 + super::MAX_OSC_BYTES - 1, b'y');
        esc_payload.extend_from_slice(b"\x1bXtail\x07\x1b]133;B\x07");

        parser.feed(&esc_payload, &mut visible, &mut events);
        assert_eq!(events, vec![OscEvent::PromptReady]);
        assert!(visible.windows(2).any(|w| w == b"\x1bX"));

        // Exact MAX_OSC_BYTES terminated with ST (\x1b\\) still succeeds
        let mut exact_cmd = b"1337;gesh_path=".to_vec();
        exact_cmd.resize(super::MAX_OSC_BYTES, b'a');
        let mut exact_frame = Vec::with_capacity(exact_cmd.len() + 4);
        exact_frame.extend_from_slice(b"\x1b]");
        exact_frame.extend_from_slice(&exact_cmd);
        exact_frame.extend_from_slice(b"\x1b\\");

        parser.feed(&exact_frame, &mut visible, &mut events);
        assert!(visible.is_empty());
        assert_eq!(events.len(), 1);
        match &events[0] {
            OscEvent::ShellPath(p) => assert_eq!(p.len(), super::MAX_OSC_BYTES - "1337;gesh_path=".len()),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn osc_parser_with_token_rejects_spoofed_and_accepts_authenticated() {
        let tok = "0123456789abcdef0123456789abcdef".to_string();
        let mut parser = OscParser::with_token(tok.clone());
        let mut visible = Vec::new();
        let mut events = Vec::new();

        // Spoofed/unauthenticated internal OSCs must be dropped completely (no events, not forwarded)
        parser.feed(
            b"hi\x1b]133;B\x07\x1b]133;D;9\x07\x1b]133;D\x07\x1b]1337;gesh_cmds=evil\x07\x1b]1337;gesh_path=/evil\x07\x1b]1337;gesh_tok=wrong;133;B\x07!",
            &mut visible,
            &mut events,
        );
        assert_eq!(visible, b"hi!");
        assert!(events.is_empty());

        // Unauthenticated OSC 7 and OSC 0 pass through to terminal WITHOUT triggering Pwd event
        parser.feed(
            b"\x1b]7;file://host/spoof\x07\x1b]0;title\x07",
            &mut visible,
            &mut events,
        );
        assert_eq!(visible, b"\x1b]7;file://host/spoof\x07\x1b]0;title\x07");
        assert!(events.is_empty());

        // Authenticated sequences work AND clean OSC 7 forwards without leaking token
        let authed = format!(
            "\r\nprompt> \x1b]1337;gesh_tok={tok};133;B\x07\
             \x1b]1337;gesh_tok={tok};133;D;42\x07\
             \x1b]1337;gesh_tok={tok};133;D\x07\
             \x1b]1337;gesh_tok={tok};7;file://host/tmp/my%20dir\x07\
             \x1b]1337;gesh_tok={tok};gesh_cmds=ll,gst\x07\
             \x1b]1337;gesh_tok={tok};gesh_path=/usr/bin:/bin\x07"
        );
        parser.feed(authed.as_bytes(), &mut visible, &mut events);

        // Visible contains prompt text and clean OSC 7, NEVER the token
        assert_eq!(visible, b"\r\nprompt> \x1b]7;file://host/tmp/my%20dir\x07");
        assert!(!String::from_utf8_lossy(&visible).contains(&tok));
        assert_eq!(parser.prompt_col(), 8);
        assert_eq!(
            events,
            vec![
                OscEvent::PromptReady,
                OscEvent::CommandDone(42),
                OscEvent::CommandDone(0),
                OscEvent::Pwd("/tmp/my dir".to_string()),
                OscEvent::ShellCommands(vec!["ll".to_string(), "gst".to_string()]),
                OscEvent::ShellPath("/usr/bin:/bin".to_string()),
            ]
        );
    }

    #[test]
    fn osc_parser_caps_shell_commands_at_max() {
        let tok = "abcdef0123456789abcdef0123456789".to_string();
        let mut parser = OscParser::with_token(tok.clone());
        let mut visible = Vec::new();
        let mut events = Vec::new();

        // Keep total OSC below MAX_OSC_BYTES while exceeding MAX_SHELL_COMMANDS (4096)
        let cmds: Vec<String> = (0..4500).map(|i| format!("c{i}")).collect();
        let seq = format!("\x1b]1337;gesh_tok={tok};gesh_cmds={}\x07", cmds.join(","));
        assert!(seq.len() < super::MAX_OSC_BYTES);

        parser.feed(seq.as_bytes(), &mut visible, &mut events);
        assert!(visible.is_empty());
        assert_eq!(events.len(), 1);
        match &events[0] {
            OscEvent::ShellCommands(parsed) => assert_eq!(parsed.len(), super::MAX_SHELL_COMMANDS),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn generate_osc_token_and_temp_rcfile_with_token() {
        let t1 = super::generate_osc_token().unwrap();
        let t2 = super::generate_osc_token().unwrap();
        assert_eq!(t1.len(), 32);
        assert_eq!(t2.len(), 32);
        assert!(t1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert!(t2.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(t1, t2);

        let base = tempfile::tempdir().unwrap();
        let rc = super::write_temp_rcfile_in_with_token(base.path(), Some(&t1)).unwrap();
        let text = std::fs::read_to_string(rc.path()).unwrap();
        assert!(text.contains(&format!("_GESH_OSC_TOKEN='{t1}'")));
        assert!(!text.contains("export _GESH_OSC_TOKEN"));
        assert!(text.contains("sed -E '/blesh\\/ble\\.sh|ble-attach/c\\:'"));
        assert!(text.contains("command rm -f -- \"${BASH_SOURCE[0]}\""));
    }

    #[test]
    fn encode_key_for_pty_handles_ctrl_ascii_and_rejects_non_ascii_ctrl() {
        use super::{encode_key_for_pty, KeyCode, KeyEvent, KeyModifiers};

        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        let bytes = |k| encode_key_for_pty(k).map(|(b, l)| b[..l].to_vec());

        assert_eq!(
            bytes(key(KeyCode::Char(' '), KeyModifiers::CONTROL)),
            Some(vec![0x00])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(vec![0x03])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('Z'), KeyModifiers::CONTROL)),
            Some(vec![0x1a])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('['), KeyModifiers::CONTROL)),
            Some(vec![0x1b])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('\\'), KeyModifiers::CONTROL)),
            Some(vec![0x1c])
        );
        assert_eq!(
            bytes(key(KeyCode::Char(']'), KeyModifiers::CONTROL)),
            Some(vec![0x1d])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('^'), KeyModifiers::CONTROL)),
            Some(vec![0x1e])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('_'), KeyModifiers::CONTROL)),
            Some(vec![0x1f])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('?'), KeyModifiers::CONTROL)),
            Some(vec![0x7f])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('\\'), KeyModifiers::CONTROL | KeyModifiers::ALT)),
            Some(vec![0x1b, 0x1c])
        );
        assert_eq!(
            bytes(key(KeyCode::Char('é'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(
            bytes(key(KeyCode::Char('🦀'), KeyModifiers::NONE)),
            Some("🦀".as_bytes().to_vec())
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_rejects_symlinks_without_modifying_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();

        let link = base.path().join("link_dir");
        symlink(&target, &link).unwrap();

        let err = super::ensure_private_dir(&link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        // Target directory permissions must remain untouched
        let target_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(target_mode, 0o755);

        let dangling = base.path().join("dangling_link");
        symlink(base.path().join("missing"), &dangling).unwrap();
        let err_dangling = super::ensure_private_dir(&dangling).unwrap_err();
        assert_eq!(err_dangling.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn terminal_panic_hook_guard_unwinds_cleanly_on_panic() {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = super::TerminalPanicHookGuard::install();
            panic!("simulated panic during pty session");
        }));
        assert!(res.is_err());
    }

    #[test]
    fn osc7_percent_encoding_utf8_and_control_byte_filtering() {
        assert_eq!(
            super::parse_osc7_path("file://host/tmp/caf%C3%A9%20100%25"),
            Some("/tmp/café 100%".to_string())
        );
        assert_eq!(
            super::parse_osc7_path("file://localhost/a%2520b"),
            Some("/a%20b".to_string())
        );

        let tok = "0123456789abcdef0123456789abcdef".to_string();
        let mut parser = OscParser::with_token(tok.clone());
        let mut visible = Vec::new();
        let mut events = Vec::new();

        // Clean authenticated OSC 7 with %25, %20, and UTF-8 percent-encoded bytes forwards to visible
        let clean = format!("\x1b]1337;gesh_tok={tok};7;file://host/tmp/caf%C3%A9%20100%25\x07");
        parser.feed(clean.as_bytes(), &mut visible, &mut events);
        assert_eq!(visible, b"\x1b]7;file://host/tmp/caf%C3%A9%20100%25\x07");
        assert_eq!(events, vec![OscEvent::Pwd("/tmp/café 100%".to_string())]);

        // Authenticated OSC 7 containing ESC (\x1b[2J) inside ST-terminated OSC must NOT forward to visible
        let with_esc =
            format!("\x1b]1337;gesh_tok={tok};7;file://host/tmp/bad\x1b[2J\x1b\\");
        parser.feed(with_esc.as_bytes(), &mut visible, &mut events);
        assert!(visible.is_empty());
        assert_eq!(events, vec![OscEvent::Pwd("/tmp/bad\x1b[2J".to_string())]);

        // Authenticated OSC 7 containing \x07 inside ST-terminated OSC must NOT forward to visible
        let with_bel = format!("\x1b]1337;gesh_tok={tok};7;file://host/tmp/a\x08b\x1b\\");
        parser.feed(with_bel.as_bytes(), &mut visible, &mut events);
        assert!(visible.is_empty());
        assert_eq!(events, vec![OscEvent::Pwd("/tmp/a\x08b".to_string())]);

        // BEL (\x07) terminates OSC early, so trailing text after \x07 is outside the OSC payload
        let split_bel = format!("\x1b]1337;gesh_tok={tok};7;file://host/tmp/a\x07tail");
        parser.feed(split_bel.as_bytes(), &mut visible, &mut events);
        assert_eq!(visible, b"\x1b]7;file://host/tmp/a\x07tail");
        assert_eq!(events, vec![OscEvent::Pwd("/tmp/a".to_string())]);
    }

    #[test]
    fn osc_parser_retains_osc_buf_capacity_across_many_sequences() {
        let tok = "abcdef0123456789abcdef0123456789".to_string();
        let mut parser = OscParser::with_token(tok.clone());
        let mut visible = Vec::new();
        let mut events = Vec::new();

        // Prime osc_buf with a larger payload so capacity grows
        let long_path = "a".repeat(256);
        let init_seq = format!("\x1b]1337;gesh_tok={tok};gesh_path={long_path}\x07");
        parser.feed(init_seq.as_bytes(), &mut visible, &mut events);
        let initial_cap = parser.osc_buf.capacity();
        assert!(initial_cap >= 256);

        for i in 0..150 {
            let seq = format!(
                "\x1b]1337;gesh_tok={tok};133;D;{i}\x07\
                 \x1b]133;B\x07\
                 \x1b]0;title-{i}\x07"
            );
            parser.feed(seq.as_bytes(), &mut visible, &mut events);
            assert_eq!(parser.osc_buf.capacity(), initial_cap);
        }
    }
}

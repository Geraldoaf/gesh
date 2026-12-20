use super::render::{advance_cursor_pos, normalize_cursor_target};
use super::text::prev_word_boundary;
use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gesh_engine::{config::EngineConfig, Engine, Suggestion, SuggestionSource};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("gesh-editor-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct CountingWriter {
    buf: Vec<u8>,
    write_calls: usize,
    flush_calls: usize,
}

impl Write for CountingWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.write_calls += 1;
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_calls += 1;
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_calls += 1;
        Ok(())
    }
}

#[test]
fn render_uses_synchronized_output_single_write_and_reuses_buffer() {
    let mut editor = LineEditor::new();
    editor.buffer = "echo hi".to_string();
    editor.cursor = editor.buffer.len();
    editor.suggestions = vec![
        Suggestion {
            command: "echo hi world".to_string(),
            score: 10.0,
            count: 2,
            last_used: 100,
            source: SuggestionSource::ExactDir,
        },
        Suggestion {
            command: "echo hi there".to_string(),
            score: 5.0,
            count: 1,
            last_used: 50,
            source: SuggestionSource::Global,
        },
    ];
    editor.suggestion_idx = 0;

    let mut writer = CountingWriter::default();
    editor.render(&mut writer, "/", true).unwrap();

    assert_eq!(writer.write_calls, 1);
    assert_eq!(writer.flush_calls, 1);

    let output = String::from_utf8(writer.buf.clone()).unwrap();
    assert!(output.starts_with("\x1b[?2026h\x1b8\x1b[0J"));
    assert!(output.ends_with("\x1b8\x1b[7C\x1b[?2026l"));
    assert!(output.contains("\x1b[90m world\x1b[0m"));
    assert!(output.contains("\x1b[2;90m [1/2]\x1b[0m"));

    // Second render clears previous contents rather than appending.
    writer.buf.clear();
    writer.write_calls = 0;
    writer.flush_calls = 0;
    editor.buffer = "ls".to_string();
    editor.cursor = 2;
    editor.suggestions.clear();
    editor.render(&mut writer, "/", false).unwrap();

    assert_eq!(writer.write_calls, 1);
    assert_eq!(writer.flush_calls, 1);
    let output2 = String::from_utf8(writer.buf).unwrap();
    assert!(!output2.contains("echo"));
    assert!(output2.starts_with("\x1b[?2026h\x1b8\x1b[0J"));
    assert!(output2.ends_with("\x1b8\x1b[2C\x1b[?2026l"));
}

#[test]
fn multiline_cursor_math_and_wide_utf8_render() {
    // 10-col terminal, prompt ends at col 4, emoji width 2
    assert_eq!(advance_cursor_pos(0, 4, "abcdef", 10), (0, 10));
    assert_eq!(normalize_cursor_target(0, 10, true, 10), (1, 0));
    assert_eq!(normalize_cursor_target(0, 10, false, 10), (0, 9));
    // Wide char at col 9 wraps to row 1 col 2
    assert_eq!(advance_cursor_pos(0, 9, "🦀", 10), (1, 2));

    let mut editor = LineEditor::new();
    editor.set_terminal_size(10, 24);
    editor.set_prompt_col(4);
    editor.buffer = "abcdef🦀xy".to_string();
    editor.cursor = "abcdef🦀".len(); // lands on (1, 2)

    let mut writer = CountingWriter::default();
    editor.render(&mut writer, "/", false).unwrap();
    let out = String::from_utf8(writer.buf).unwrap();
    // End is at row 1 col 4 ("xy"), cursor is at row 1 col 2 -> `\r\x1b[2C`
    assert!(out.ends_with("\r\x1b[2C\x1b[?2026l"));
}

#[test]
fn empty_line_up_down_uses_recent() {
    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at("/proj", "cargo check", 100, 0);
    engine.record_at("/proj", "git status", 200, 0);

    let mut editor = LineEditor::new();
    editor.handle_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "git status");

    editor.handle_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "cargo check");

    editor.handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "git status");

    editor.handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "");
}

#[test]
fn cascade_history_then_inline_path_completion() {
    let tmp = TempDir::new("cascade");
    fs::write(tmp.0.join("report_final.txt"), b"ok").unwrap();

    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at(tmp.path(), "cargo test", 100, 0);

    let mut editor = LineEditor::new();
    // History match wins first
    for ch in "cargo".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some(" test"));

    // Clear and type path with no history match -> cascade suggests inline path suffix
    editor.reset();
    for ch in "cat repo".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("rt_final.txt"));

    // Right arrow accepts inline path ghost text
    editor.handle_key(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &engine,
        tmp.path(),
    );
    assert_eq!(editor.buffer, "cat report_final.txt");
}

#[test]
fn abbreviation_expansion_with_placeholder_on_space_and_enter() {
    let mut cfg = EngineConfig::default();
    cfg.abbreviations
        .insert("gst".to_string(), "git status".to_string());
    cfg.abbreviations
        .insert("gc".to_string(), "git commit -m '{}'".to_string());
    let engine = Engine::in_memory(cfg);

    // Space after `gc` places cursor inside `{}`
    let mut editor = LineEditor::new();
    for ch in "gc ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            "/",
        );
    }
    assert_eq!(editor.buffer, "git commit -m ''");
    assert_eq!(editor.cursor, "git commit -m '".len());

    // Enter after `gst` expands before submitting
    editor.reset();
    for ch in "gst".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            "/",
        );
    }
    match editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/",
    ) {
        EditorAction::Submit(cmd) => assert_eq!(cmd, "git status"),
        _ => panic!("expected Submit"),
    }
}

#[test]
fn token_search_alt_up_down_cycles_recent_tokens() {
    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at("/proj", "cat alpha.rs beta.rs", 100, 0);
    engine.record_at("/proj", "cargo test --release", 200, 0);

    let mut editor = LineEditor::new();
    for ch in "echo ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            "/proj",
        );
    }

    editor.handle_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "echo --release");

    editor.handle_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "echo test");

    editor.handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "echo --release");

    editor.handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
        &engine,
        "/proj",
    );
    assert_eq!(editor.buffer, "echo ");
}

#[test]
fn auto_cd_and_suffix_aliases_are_opt_in() {
    let tmp = TempDir::new("autocd");
    fs::create_dir_all(tmp.0.join("sub dir")).unwrap();
    fs::write(tmp.0.join("main.rs"), b"fn main() {}").unwrap();

    // Off by default
    let default_engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    for ch in "sub dir".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &default_engine,
            tmp.path(),
        );
    }
    // Note: "sub dir" contains space anyway; test single-token dir `sub_dir`
    fs::create_dir_all(tmp.0.join("sub_dir")).unwrap();
    editor.reset();
    for ch in "sub_dir".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &default_engine,
            tmp.path(),
        );
    }
    match editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &default_engine,
        tmp.path(),
    ) {
        EditorAction::Submit(cmd) => assert_eq!(cmd, "sub_dir"),
        _ => panic!("expected Submit"),
    }

    // Enabled opt-in
    let mut cfg = EngineConfig {
        auto_cd: true,
        ..Default::default()
    };
    cfg.suffix_aliases
        .insert("rs".to_string(), "nvim".to_string());
    let opt_engine = Engine::in_memory(cfg);

    for ch in "sub_dir".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &opt_engine,
            tmp.path(),
        );
    }
    match editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &opt_engine,
        tmp.path(),
    ) {
        EditorAction::Submit(cmd) => assert_eq!(cmd, "cd -- sub_dir"),
        _ => panic!("expected Submit"),
    }

    for ch in "main.rs".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &opt_engine,
            tmp.path(),
        );
    }
    match editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &opt_engine,
        tmp.path(),
    ) {
        EditorAction::Submit(cmd) => assert_eq!(cmd, "nvim main.rs"),
        _ => panic!("expected Submit"),
    }
}

#[test]
fn tab_pager_opens_navigates_and_accepts() {
    let tmp = TempDir::new("pager");
    fs::write(tmp.0.join("file_a.txt"), b"").unwrap();
    fs::write(tmp.0.join("file_b.txt"), b"").unwrap();

    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    for ch in "cat file_".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
    }

    // Tab opens pager because already at LCP ("file_") with 2 candidates
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        tmp.path(),
    );
    assert!(editor.pager.is_active());

    // Render shows pager below command line
    let mut writer = CountingWriter::default();
    editor.render(&mut writer, tmp.path(), true).unwrap();
    let out = String::from_utf8(writer.buf).unwrap();
    assert!(out.contains("file_a.txt"));
    assert!(out.contains("file_b.txt"));

    // Tab moves to second item, Enter accepts it into buffer
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        tmp.path(),
    );
    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        tmp.path(),
    );
    assert!(!editor.pager.is_active());
    assert_eq!(editor.buffer, "cat file_b.txt ");
}

#[test]
fn ctrl_r_search_overlay_and_markov_prev_cmd_integration() {
    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at_with_prev("/proj", Some("git add -A"), "git commit -m fix", 100, 0);
    engine.record_at_with_prev("/proj", Some("ls"), "git status", 100, 0);

    let mut editor = LineEditor::new();
    editor.set_prev_cmd(Some("git add -A".to_string()));
    for ch in "git ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            "/proj",
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("commit -m fix"));

    // Ctrl+R opens interactive search overlay, renders below prompt, and Enter accepts
    editor.reset();
    editor.handle_key(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &engine,
        "/proj",
    );
    assert!(editor.search_ui.is_active());
    editor.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
        &engine,
        "/proj",
    );
    editor.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
        &engine,
        "/proj",
    );

    let mut writer = CountingWriter::default();
    editor.render(&mut writer, "/proj", true).unwrap();
    let out = String::from_utf8(writer.buf).unwrap();
    assert!(out.contains("busca>"));
    assert!(out.contains("co"));
    assert!(out.contains("git commit -m fix"));

    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/proj",
    );
    assert!(!editor.search_ui.is_active());
    assert_eq!(editor.buffer, "git commit -m fix");
}

#[test]
fn strict_dir_with_stack_command_fallback_suggests_cargo_over_global_cat() {
    let global_dir = TempDir::new("global_other");
    let rust_dir = TempDir::new("fresh_rust");
    fs::write(rust_dir.0.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
    fs::create_dir_all(rust_dir.0.join("src")).unwrap();

    let mut engine = Engine::in_memory(EngineConfig::default()); // strict_dir = true
    engine.record_at(global_dir.path(), "cat /etc/fstab", 100, 0);

    let mut editor = LineEditor::new();
    editor.add_shell_commands(["cargo", "cat"]);

    for ch in "ca".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            rust_dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("rgo"));

    // Tab accepts `cargo` rather than path-completing `Cargo.toml`.
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        rust_dir.path(),
    );
    assert_eq!(editor.buffer, "cargo");

    // Right arrow also accepts inline command fallback.
    editor.reset();
    for ch in "ca".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            rust_dir.path(),
        );
    }
    editor.handle_key(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &engine,
        rust_dir.path(),
    );
    assert_eq!(editor.buffer, "cargo");

    // `cd ` still cascades to local path completion (`src/`).
    editor.reset();
    for ch in "cd s".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            rust_dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("rc/"));
}

#[test]
fn empty_space_after_cat_and_cd_shows_context_filtered_inline_paths_and_badge() {
    let dir = TempDir::new("inline_badge");
    fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
    fs::write(dir.0.join("Cargo.toml"), b"").unwrap();
    fs::write(dir.0.join("README.md"), b"").unwrap();
    fs::create_dir_all(dir.0.join("bindings")).unwrap();
    fs::create_dir_all(dir.0.join("crates")).unwrap();

    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.add_shell_commands(["cargo", "cat"]);

    // 1) `cat ` suggests files only (`Cargo.lock`, `Cargo.toml`, `README.md`) with `[1/3]`.
    for ch in "cat ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("Cargo.lock"));
    let mut writer = CountingWriter::default();
    editor.render(&mut writer, dir.path(), true).unwrap();
    let out = String::from_utf8_lossy(&writer.buf);
    assert!(out.contains("Cargo.lock"));
    assert!(out.contains(" [1/3]"));

    // Alt+N cycles to `Cargo.toml` (`[2/3]`), and Tab after cycling accepts `Cargo.toml`.
    editor.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.current_ghost_suffix(), Some("Cargo.toml"));
    writer.buf.clear();
    editor.render(&mut writer, dir.path(), true).unwrap();
    let out2 = String::from_utf8_lossy(&writer.buf);
    assert!(out2.contains(" [2/3]"));

    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.buffer, "cat Cargo.toml");

    // 2) `cd ` suggests dirs only (`bindings/`, `crates/`) with `[1/2]` and cycles via Alt+N/Alt+P.
    editor.reset();
    for ch in "cd ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("bindings/"));
    writer.buf.clear();
    editor.render(&mut writer, dir.path(), true).unwrap();
    assert!(String::from_utf8_lossy(&writer.buf).contains(" [1/2]"));

    editor.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.current_ghost_suffix(), Some("crates/"));
    editor.handle_key(
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.current_ghost_suffix(), Some("bindings/"));

    // 3) `ca` in Rust dir shows `rgo` + `[1/N]` badge, and Alt+N cycles to another `ca*` command (`cat`).
    editor.reset();
    for ch in "ca".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("rgo"));
    assert!(editor.inline_candidates.len() >= 2);
    writer.buf.clear();
    editor.render(&mut writer, dir.path(), true).unwrap();
    assert!(String::from_utf8_lossy(&writer.buf).contains(" [1/"));

    editor.handle_key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.current_ghost_suffix(), Some("t"));

    // 4) Smart-case `cat r` shows `EADME.md` and Right arrow replaces `r` with `README.md`.
    editor.reset();
    for ch in "cat r".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("EADME.md"));
    editor.handle_key(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.buffer, "cat README.md");
}

#[test]
fn double_tab_after_tree_accept_reverts_and_opens_file_pager() {
    let dir = TempDir::new("double_tab");
    fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
    fs::write(dir.0.join("Cargo.toml"), b"").unwrap();
    fs::write(dir.0.join("README.md"), b"").unwrap();
    fs::create_dir_all(dir.0.join("crates")).unwrap();

    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at(dir.path(), "cat README.md", 100, 0);

    let mut editor = LineEditor::new();
    for ch in "cat ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("README.md"));

    // 1st Tab accepts the history suggestion.
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.buffer, "cat README.md");
    assert!(!editor.pager.is_active());

    // Quick 2nd Tab reverts to `"cat "` and opens the interactive file pager.
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.buffer, "cat ");
    assert!(editor.pager.is_active());
    let displays: Vec<&str> = editor
        .pager
        .candidates()
        .iter()
        .map(|c| c.display.as_str())
        .collect();
    assert_eq!(
        displays,
        vec!["Cargo.lock", "Cargo.toml", "README.md", "crates/"]
    );

    // Tab selects `Cargo.toml`, Enter accepts it into buffer.
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    assert!(!editor.pager.is_active());
    assert_eq!(editor.buffer, "cat Cargo.toml ");
}

#[test]
fn double_tab_expired_window_does_not_revert() {
    let dir = TempDir::new("double_tab_expired");
    fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
    fs::write(dir.0.join("README.md"), b"").unwrap();

    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at(dir.path(), "cat README.md", 100, 0);

    let mut editor = LineEditor::new();
    for ch in "cat ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.buffer, "cat README.md");

    // Age the snapshot past DOUBLE_TAB_WINDOW (500ms).
    editor.last_tab_accept.as_mut().unwrap().accepted_at -= std::time::Duration::from_secs(1);

    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    // Normal Tab adds trailing space for the already-accepted unique file, without reverting to `"cat "` or opening pager.
    assert_eq!(editor.buffer, "cat README.md ");
    assert!(!editor.pager.is_active());
}

#[test]
fn shift_tab_opens_file_pager_directly_bypassing_tree_suggestion() {
    let dir = TempDir::new("shift_tab_pager");
    fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
    fs::write(dir.0.join("Cargo.toml"), b"").unwrap();
    fs::write(dir.0.join("README.md"), b"").unwrap();

    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at(dir.path(), "cat README.md", 100, 0);

    let mut editor = LineEditor::new();
    for ch in "cat ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some("README.md"));

    editor.handle_key(
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        &engine,
        dir.path(),
    );
    assert_eq!(editor.buffer, "cat ");
    assert!(editor.pager.is_active());
    let displays: Vec<&str> = editor
        .pager
        .candidates()
        .iter()
        .map(|c| c.display.as_str())
        .collect();
    assert_eq!(displays, vec!["Cargo.lock", "Cargo.toml", "README.md"]);
}

#[test]
fn update_shell_path_and_load_env_inline_ghost_work_in_editor() {
    let dir = TempDir::new("editor_env_path");
    let bin_dir = dir.0.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(bin_dir.join("gesh_editor_dyn_tool"), b"#!/bin/sh\n").unwrap();
    fs::write(dir.0.join(".env"), b"FOO=bar\n").unwrap();
    fs::write(dir.0.join("notes.txt"), b"hi\n").unwrap();

    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.update_shell_path(bin_dir.to_str().unwrap());

    for ch in "gesh_editor_dyn_tool".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    let mut writer = CountingWriter::default();
    editor.render(&mut writer, dir.path(), true).unwrap();
    let out = String::from_utf8_lossy(&writer.buf);
    assert!(out.contains("\x1b[32mgesh_editor_dyn_tool\x1b[0m"));

    editor.reset();
    for ch in "load_env ".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    assert_eq!(editor.current_ghost_suffix(), Some(".env"));
}

#[test]
fn bracketed_paste_sanitizes_newlines_without_submitting() {
    let dir = TempDir::new("paste");
    fs::write(dir.0.join("file_a.txt"), b"").unwrap();
    fs::write(dir.0.join("file_b.txt"), b"").unwrap();

    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();

    // Open pager first to ensure paste dismisses it cleanly
    for ch in "cat file_".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        dir.path(),
    );
    assert!(editor.pager.is_active());

    editor.reset();
    editor.handle_paste("echo oi\nrm -rf /\n", &engine, dir.path());
    assert_eq!(editor.buffer, "echo oi rm -rf /");
    assert_eq!(editor.cursor, "echo oi rm -rf /".len());
    assert!(!editor.pager.is_active());

    // Also test CRLF / CR normalization inside an existing buffer
    editor.reset();
    for ch in "prefix  suffix".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
    }
    editor.cursor = "prefix ".len();
    editor.handle_paste("a\r\nb\rc\r\n", &engine, dir.path());
    assert_eq!(editor.buffer, "prefix a b c suffix");
    assert_eq!(editor.cursor, "prefix a b c".len());
}

#[test]
fn suffix_alias_prefixes_dash_filenames_to_prevent_flag_injection() {
    let tmp = TempDir::new("suffix_dash");
    fs::write(tmp.0.join("-uNONE.rs"), b"fn main() {}").unwrap();
    fs::write(tmp.0.join("-a$b.rs"), b"fn main() {}").unwrap();

    let mut cfg = EngineConfig::default();
    cfg.suffix_aliases
        .insert("rs".to_string(), "nvim".to_string());
    let engine = Engine::in_memory(cfg);
    let mut editor = LineEditor::new();

    for ch in "-uNONE.rs".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
    }
    match editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        tmp.path(),
    ) {
        EditorAction::Submit(cmd) => assert_eq!(cmd, "nvim ./-uNONE.rs"),
        _ => panic!("expected Submit"),
    }

    for ch in "-a$b.rs".chars() {
        editor.handle_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
    }
    match editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        tmp.path(),
    ) {
        EditorAction::Submit(cmd) => assert_eq!(cmd, "nvim './-a$b.rs'"),
        _ => panic!("expected Submit"),
    }
}

#[test]
fn prev_word_boundary_handles_ascii_paths_and_unicode() {
    assert_eq!(prev_word_boundary("", 0), 0);
    assert_eq!(prev_word_boundary("   \t ", 5), 0);
    assert_eq!(prev_word_boundary("hello", 5), 0);
    assert_eq!(prev_word_boundary("  hello  ", 9), 2);
    assert_eq!(prev_word_boundary("git commit -m", 13), 11);
    assert_eq!(prev_word_boundary("git commit -m", 11), 4);
    assert_eq!(prev_word_boundary("cat src/main.rs", 15), 8);
    assert_eq!(prev_word_boundary("cat src/", 8), 8);

    let uni = "café ação";
    let space_end = "café ".len();
    assert_eq!(prev_word_boundary(uni, uni.len()), space_end);
    assert_eq!(prev_word_boundary(uni, space_end), 0);

    let emojis = "🦀 🐍";
    let after_first = "🦀 ".len();
    assert_eq!(prev_word_boundary(emojis, emojis.len()), after_first);
    assert_eq!(prev_word_boundary(emojis, after_first), 0);

    let uni_path = "dir/ação";
    assert_eq!(prev_word_boundary(uni_path, uni_path.len()), "dir/".len());
}

#[test]
fn render_sanitizes_ghost_suffix_control_chars_and_keeps_cursor_geometry_exact() {
    let mut editor = LineEditor::new();
    editor.set_terminal_size(12, 24);
    editor.set_prompt_col(0);
    editor.buffer = "echo ".to_string();
    editor.cursor = editor.buffer.len();
    editor.suggestions = vec![Suggestion {
        command: "echo \x1b[31m123456\x07\x7f\u{009b}\n!".to_string(),
        score: 10.0,
        count: 1,
        last_used: 100,
        source: SuggestionSource::ExactDir,
    }];
    editor.suggestion_idx = 0;

    let mut writer = CountingWriter::default();
    editor.render(&mut writer, "/", true).unwrap();
    let out = String::from_utf8(writer.buf).unwrap();

    // Sanitized ghost suffix: "[31m123456 !" (12 cols), zero raw \x1b[31m / \x07 / \x7f / C1 / \n
    assert!(!out.contains("\x1b[31m"));
    assert!(!out.contains('\x07'));
    assert!(!out.contains('\x7f'));
    assert!(!out.contains('\u{009b}'));
    assert!(out.contains("\x1b[90m[31m123456 !\x1b[0m"));

    // "echo " (5 cols) + "[31m123456 !" (12 cols) = 17 cols on 12-col terminal -> ends at row 1, col 5.
    // Cursor is at row 0, col 5 -> must move up 1 row (`\x1b[1A`) and to col 5 (`\r\x1b[5C`).
    assert!(out.ends_with("\x1b[1A\r\x1b[5C\x1b[?2026l"));
}

#[test]
fn refresh_suggestions_reuses_inline_candidates_capacity() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.add_shell_commands(["mycustomcmda", "mycustomcmdb", "mycustomcmdc"]);

    editor.buffer = "mycus".to_string();
    editor.cursor = editor.buffer.len();
    editor.refresh_suggestions(&engine, "/");
    assert_eq!(editor.inline_candidates.len(), 3);
    assert_eq!(editor.current_ghost_suffix(), Some("tomcmda"));

    let cap_before = editor.inline_candidates.capacity();
    let ptr_before = editor.inline_candidates.as_ptr();

    editor.buffer.push('t');
    editor.cursor = editor.buffer.len();
    editor.refresh_suggestions(&engine, "/");
    assert_eq!(editor.inline_candidates.len(), 3);
    assert_eq!(editor.current_ghost_suffix(), Some("omcmda"));
    assert_eq!(editor.inline_candidates.capacity(), cap_before);
    assert_eq!(editor.inline_candidates.as_ptr(), ptr_before);
}

#[test]
fn pasted_tab_becomes_space() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.handle_paste("col1\tcol2\tcol3", &engine, "/");
    assert_eq!(editor.buffer, "col1 col2 col3");
}

#[test]
fn render_sanitizes_esc_osc_csi_in_buffer_and_in_paste() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.handle_paste("echo \x1b]52;c;Zm9v\x07\x1b[38;5;196mX", &engine, "/");
    let mut out = Vec::new();
    editor.render(&mut out, "/", false).unwrap();
    let rendered = String::from_utf8(out).unwrap();
    assert!(!rendered.contains("\x1b]52"));
    assert!(!rendered.contains('\x07'));
    assert!(!rendered.contains("\x1b[38;5;196m"));

    editor.buffer = "echo \x1b[2Jhi".to_string();
    editor.cursor = editor.buffer.len();
    let mut out2 = Vec::new();
    editor.render(&mut out2, "/", false).unwrap();
    let rendered2 = String::from_utf8(out2).unwrap();
    assert!(!rendered2.contains("\x1b[2J"));
}

#[test]
fn ctrl_j_inserts_newline_without_submitting() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.buffer = "echo a".to_string();
    editor.cursor = editor.buffer.len();

    let act = editor.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &engine,
        "/",
    );
    assert_eq!(act, EditorAction::Continue);
    assert_eq!(editor.buffer, "echo a\n");
    editor.handle_paste("echo b", &engine, "/");
    let submit = editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/",
    );
    assert_eq!(submit, EditorAction::Submit("echo a\necho b".to_string()));

    let mut out = Vec::new();
    editor
        .render_exit(&mut out, "/", Some("echo a\necho b"), true)
        .unwrap();
    let s = String::from_utf8(out).unwrap();
    assert!(s.contains("\r\n"));
}

#[test]
fn ctrl_d_eof_delete_right_and_explicit_noop_at_end() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();

    // Vazio -> Eof
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &engine,
            "/"
        ),
        EditorAction::Eof
    );

    // Meio -> apaga caractere UTF-8 à direita
    editor.buffer = "aéb".to_string();
    editor.cursor = 1;
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &engine,
            "/"
        ),
        EditorAction::Continue
    );
    assert_eq!(editor.buffer, "ab");

    // Fim -> no-op explícito
    editor.cursor = editor.buffer.len();
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &engine,
            "/"
        ),
        EditorAction::Continue
    );
    assert_eq!(editor.buffer, "ab");
}

#[test]
fn ctrl_b_ctrl_f_move_one_char_and_accept_ghost() {
    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at("/", "cat report.txt", 100, 0);
    let mut editor = LineEditor::new();
    editor.buffer = "aéb".to_string();
    editor.cursor = editor.buffer.len();

    editor.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &engine,
        "/",
    );
    assert_eq!(editor.cursor, 3);
    editor.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
        &engine,
        "/",
    );
    assert_eq!(editor.cursor, 1);

    editor.buffer = "cat rep".to_string();
    editor.cursor = editor.buffer.len();
    editor.refresh_suggestions(&engine, "/");
    editor.handle_key(
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &engine,
        "/",
    );
    assert_eq!(editor.buffer, "cat report.txt");
}

#[test]
fn ctrl_l_preserves_buffer_and_cursor() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.buffer = "cargo test".to_string();
    editor.cursor = 5;
    let act = editor.handle_key(
        KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        &engine,
        "/",
    );
    assert_eq!(act, EditorAction::ClearScreen);
    assert_eq!(editor.buffer, "cargo test");
    assert_eq!(editor.cursor, 5);
}

#[test]
fn mid_cursor_hides_ghost_text() {
    let mut engine = Engine::in_memory(EngineConfig::default());
    engine.record_at("/", "cargo test --workspace", 100, 0);
    let mut editor = LineEditor::new();
    editor.buffer = "cargo te".to_string();
    editor.cursor = 3;
    editor.refresh_suggestions(&engine, "/");
    assert_eq!(editor.current_ghost_suffix(), None);
}

#[test]
fn resize_recomputes_prompt_geometry_and_caps_pager() {
    let mut editor = LineEditor::new();
    editor.set_prompt_col(85);
    editor.set_terminal_size(40, 20);
    assert_eq!(editor.prompt_rows, 2);
    assert_eq!(editor.prompt_col, 5);

    editor.set_terminal_size(120, 3);
    assert_eq!(editor.prompt_rows, 0);
    assert_eq!(editor.prompt_col, 85);
}

#[test]
fn tab_and_right_quote_paths_with_metacharacters() {
    let dir = TempDir::new("quote_completion");
    fs::write(dir.0.join("my file.txt"), b"hi").unwrap();
    let pwd = dir.0.to_str().unwrap();

    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.buffer = "cat my".to_string();
    editor.cursor = editor.buffer.len();
    editor.handle_key(
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        &engine,
        pwd,
    );
    assert_eq!(editor.buffer, "cat 'my file.txt' ");

    // UTF-8 sem metacaracteres permanece sem aspas
    assert_eq!(
        super::text::quote_completed_path("Documentação/"),
        "Documentação/"
    );
    assert_eq!(
        super::text::quote_completed_path("a$b`x`.txt"),
        "'a$b`x`.txt'"
    );
}

#[test]
fn flag_completion_shows_ghost_text_and_accepts_with_right_arrow() {
    let dir = TempDir::new("flag_ghost");
    let config_dir = dir.0.join("config");
    let cache_dir = dir.0.join("cache");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(
        config_dir.join("pacman.toml"),
        "[[flags]]\nflag = '-S'\ndescription = 'Synchronize packages'\n\n[[flags]]\nflag = '-R'\ndescription = 'Remove packages'\n",
    )
    .unwrap();

    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.flag_completions =
        crate::flag_completion::FlagCompletionStore::with_dirs(config_dir, cache_dir, false);
    editor.buffer = "pacman ".to_string();
    editor.cursor = editor.buffer.len();
    editor.refresh_suggestions(&engine, "/");

    assert_eq!(editor.current_ghost_suffix(), Some("-S"));

    editor.handle_key(
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        &engine,
        "/",
    );
    assert_eq!(editor.buffer, "pacman -S");
}

#[test]
fn flag_completion_opens_pager_with_descriptions_on_double_tab_and_shift_tab() {
    let dir = TempDir::new("flag_pager");
    let config_dir = dir.0.join("config");
    let cache_dir = dir.0.join("cache");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(
        config_dir.join("pacman.toml"),
        "[[flags]]\nflag = '-S'\ndescription = 'Synchronize packages'\n\n[[flags]]\nflag = '--sync'\ndescription = 'Synchronize packages (long)'\n",
    )
    .unwrap();

    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.flag_completions =
        crate::flag_completion::FlagCompletionStore::with_dirs(config_dir, cache_dir, false);
    editor.buffer = "pacman -".to_string();
    editor.cursor = editor.buffer.len();
    editor.refresh_suggestions(&engine, "/");

    // Shift+Tab opens pager directly with flag descriptions
    editor.handle_key(
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        &engine,
        "/",
    );
    assert!(editor.pager.is_active());
    let cands = editor.pager.candidates();
    assert_eq!(cands.len(), 2);
    assert_eq!(cands[0].display, "-S");
    assert!(cands[0].is_flag);
    assert_eq!(
        cands[0].description.as_deref(),
        Some("Synchronize packages")
    );

    // Rendered pager contains description
    let mut rendered = String::new();
    editor.pager.render_into(&mut rendered, 80);
    assert!(rendered.contains("Synchronize packages"));

    // Accepting appends trailing space without quoting
    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/",
    );
    assert_eq!(editor.buffer, "pacman -S ");
}

#[test]
fn correction_prompt_flow_on_enter() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    editor.add_shell_commands(["vim", "rm"]);

    // Enter on `vin foo.txt` opens correction prompt
    editor.buffer = "vin foo.txt".to_string();
    editor.cursor = editor.buffer.len();
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            "/",
        ),
        EditorAction::Continue
    );
    assert!(editor.correction_prompt.is_active());

    // Enter accepts correction
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            "/",
        ),
        EditorAction::Submit("vim foo.txt".to_string())
    );
    assert!(!editor.correction_prompt.is_active());

    // 's' also accepts correction
    editor.buffer = "vin foo.txt".to_string();
    editor.cursor = editor.buffer.len();
    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/",
    );
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            &engine,
            "/",
        ),
        EditorAction::Submit("vim foo.txt".to_string())
    );

    // 'n' runs original
    editor.buffer = "vin foo.txt".to_string();
    editor.cursor = editor.buffer.len();
    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/",
    );
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &engine,
            "/",
        ),
        EditorAction::Submit("vin foo.txt".to_string())
    );

    // 'e' populates buffer for editing
    editor.buffer = "vin foo.txt".to_string();
    editor.cursor = editor.buffer.len();
    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/",
    );
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
            &engine,
            "/",
        ),
        EditorAction::Continue
    );
    assert!(!editor.correction_prompt.is_active());
    assert_eq!(editor.buffer, "vim foo.txt");
    assert_eq!(editor.cursor, "vim foo.txt".len());

    // Esc cancels prompt and keeps original buffer
    editor.buffer = "vin foo.txt".to_string();
    editor.cursor = editor.buffer.len();
    editor.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &engine,
        "/",
    );
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &engine,
            "/"
        ),
        EditorAction::Continue
    );
    assert!(!editor.correction_prompt.is_active());
    assert_eq!(editor.buffer, "vin foo.txt");
}

#[test]
fn correction_prompt_respects_config_flag() {
    let cfg = EngineConfig {
        correct_commands: false,
        ..Default::default()
    };
    let engine = Engine::in_memory(cfg);
    let mut editor = LineEditor::new();
    editor.add_shell_commands(["vim"]);

    editor.buffer = "vin foo.txt".to_string();
    editor.cursor = editor.buffer.len();
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            "/",
        ),
        EditorAction::Submit("vin foo.txt".to_string())
    );
    assert!(!editor.correction_prompt.is_active());
}

#[test]
fn editor_inserts_altgr_chars() {
    let engine = Engine::in_memory(EngineConfig::default());
    let mut editor = LineEditor::new();
    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;

    for ch in ['/', '?', '@', '°'] {
        assert_eq!(
            editor.handle_key(KeyEvent::new(KeyCode::Char(ch), altgr), &engine, "/"),
            EditorAction::Continue
        );
    }
    assert_eq!(
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('°'), KeyModifiers::ALT),
            &engine,
            "/"
        ),
        EditorAction::Continue
    );
    assert_eq!(editor.buffer, "/?@°°");
    assert_eq!(editor.cursor, "/?@°°".len());
}

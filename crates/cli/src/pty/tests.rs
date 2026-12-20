use super::guards::TerminalPanicHookGuard;
use super::keys::encode_key_for_pty;
use super::osc::{parse_osc7_path, OscEvent, OscParser, MAX_OSC_BYTES};
use super::rcfile::{
    generate_osc_token, pick_runtime_rc_dir_from, write_temp_rcfile_in,
    write_temp_rcfile_in_with_token,
};
use super::{DirHistory, EngineSlot};
use crate::cli_io::shell_quote as shell_escape_arg;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gesh_engine::fs_util::ensure_private_dir;
use gesh_engine::{config::EngineConfig, write_prepared_snapshot, Engine, PreparedSnapshot};
use std::sync::{mpsc, Arc, RwLock};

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
    assert_eq!(events, vec![OscEvent::Pwd("/tmp/bad%ZZ%2".to_string())]);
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
    assert_eq!(
        visible,
        b"line1\r\n\x1b[32m~/ble\x1b[0m \xF0\x9F\xA6\x80 > "
    );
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
        pick_runtime_rc_dir_from(Some("/run/u1000"), Some("/data"), Some("/home/u"), 1000),
        PathBuf::from("/run/u1000/gesh")
    );
    assert_eq!(
        pick_runtime_rc_dir_from(None, Some("/data"), Some("/home/u"), 1000),
        PathBuf::from("/data/gesh/run")
    );
    assert_eq!(
        pick_runtime_rc_dir_from(None, Some(""), Some("/home/u"), 1000),
        PathBuf::from("/home/u/.local/share/gesh/run")
    );
    assert_eq!(
        pick_runtime_rc_dir_from(None, None, None, 1000),
        std::env::temp_dir().join("gesh-run-1000")
    );

    let base = tempfile::tempdir().unwrap();
    let run_dir = base.path().join("private/gesh");

    let rc1 = write_temp_rcfile_in(&run_dir).unwrap();
    let rc2 = write_temp_rcfile_in(&run_dir).unwrap();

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
        .record_with_prev_deferred_compact("/tmp/proj", None, "cargo test --workspace --locked", 0,)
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
        if let Some(snap) = engine.record_with_prev_deferred_compact("/tmp/filler", None, &cmd, 0) {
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
    let markov = reopened.suggest_with_prev("/tmp/proj", Some("git checkout main"), "cargo c", 5);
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
    let mut payload = Vec::with_capacity(MAX_OSC_BYTES + 64);
    payload.extend_from_slice(b"\x1b]133;B");
    payload.resize(payload.len() + MAX_OSC_BYTES + 10, b'x');
    payload.push(0x07);
    // Subsequent valid OSC must still work after parser resets to Normal
    payload.extend_from_slice(b"\x1b]133;D;7\x07");

    parser.feed(&payload, &mut visible, &mut events);
    assert_eq!(events, vec![OscEvent::CommandDone(7)]);
    assert!(visible.starts_with(b"\x1b]133;B"));
    assert!(visible.ends_with(b"\x07"));

    // Exceed MAX_OSC_BYTES in ParserState::OscEsc (non-ST ESC inside capped payload)
    let mut esc_payload = Vec::with_capacity(MAX_OSC_BYTES + 16);
    esc_payload.extend_from_slice(b"\x1b]");
    esc_payload.resize(2 + MAX_OSC_BYTES - 1, b'y');
    esc_payload.extend_from_slice(b"\x1bXtail\x07\x1b]133;B\x07");

    parser.feed(&esc_payload, &mut visible, &mut events);
    assert_eq!(events, vec![OscEvent::PromptReady]);
    assert!(visible.windows(2).any(|w| w == b"\x1bX"));

    // Exact MAX_OSC_BYTES terminated with ST (\x1b\\) still succeeds
    let mut exact_cmd = b"1337;gesh_path=".to_vec();
    exact_cmd.resize(MAX_OSC_BYTES, b'a');
    let mut exact_frame = Vec::with_capacity(exact_cmd.len() + 4);
    exact_frame.extend_from_slice(b"\x1b]");
    exact_frame.extend_from_slice(&exact_cmd);
    exact_frame.extend_from_slice(b"\x1b\\");

    parser.feed(&exact_frame, &mut visible, &mut events);
    assert!(visible.is_empty());
    assert_eq!(events.len(), 1);
    match &events[0] {
        OscEvent::ShellPath(p) => {
            assert_eq!(p.len(), MAX_OSC_BYTES - "1337;gesh_path=".len())
        }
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
    assert!(seq.len() < MAX_OSC_BYTES);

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
    let t1 = generate_osc_token().unwrap();
    let t2 = generate_osc_token().unwrap();
    assert_eq!(t1.len(), 32);
    assert_eq!(t2.len(), 32);
    assert!(t1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert!(t2.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_ne!(t1, t2);

    let base = tempfile::tempdir().unwrap();
    let rc = write_temp_rcfile_in_with_token(base.path(), Some(&t1)).unwrap();
    let text = std::fs::read_to_string(rc.path()).unwrap();
    assert!(text.contains(&format!("_GESH_OSC_TOKEN='{t1}'")));
    assert!(!text.contains("export _GESH_OSC_TOKEN"));
    assert!(text.contains("sed -E '/blesh\\/ble\\.sh|ble-attach/c\\:'"));
    assert!(text.contains("command rm -f -- \"${BASH_SOURCE[0]}\""));
}

#[test]
fn encode_key_for_pty_handles_altgr_chars_without_esc_prefix() {
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    let bytes = |k| encode_key_for_pty(k).map(|(b, l)| b[..l].to_vec());
    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;

    assert_eq!(bytes(key(KeyCode::Char('/'), altgr)), Some(b"/".to_vec()));
    assert_eq!(bytes(key(KeyCode::Char('?'), altgr)), Some(b"?".to_vec()));
    assert_eq!(bytes(key(KeyCode::Char('@'), altgr)), Some(b"@".to_vec()));
    assert_eq!(
        bytes(key(KeyCode::Char('°'), altgr)),
        Some("°".as_bytes().to_vec())
    );
    assert_eq!(
        bytes(key(KeyCode::Char('°'), KeyModifiers::ALT)),
        Some("°".as_bytes().to_vec())
    );

    // Atalhos normais continuam preservados.
    assert_eq!(
        bytes(key(KeyCode::Char('f'), KeyModifiers::ALT)),
        Some(b"\x1bf".to_vec())
    );
    assert_eq!(
        bytes(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(vec![0x03])
    );
}

#[test]
fn encode_key_for_pty_handles_ctrl_ascii_and_rejects_non_ascii_ctrl() {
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
        bytes(key(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        )),
        Some(vec![0x1b, 0x01])
    );
    assert_eq!(bytes(key(KeyCode::Char('é'), KeyModifiers::CONTROL)), None);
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

    let err = ensure_private_dir(&link).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    // Target directory permissions must remain untouched
    let target_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(target_mode, 0o755);

    let dangling = base.path().join("dangling_link");
    symlink(base.path().join("missing"), &dangling).unwrap();
    let err_dangling = ensure_private_dir(&dangling).unwrap_err();
    assert_eq!(err_dangling.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn terminal_panic_hook_guard_unwinds_cleanly_on_panic() {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = TerminalPanicHookGuard::install();
        panic!("simulated panic during pty session");
    }));
    assert!(res.is_err());
}

#[test]
fn osc7_percent_encoding_utf8_and_control_byte_filtering() {
    assert_eq!(
        parse_osc7_path("file://host/tmp/caf%C3%A9%20100%25"),
        Some("/tmp/café 100%".to_string())
    );
    assert_eq!(
        parse_osc7_path("file://localhost/a%2520b"),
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
    let with_esc = format!("\x1b]1337;gesh_tok={tok};7;file://host/tmp/bad\x1b[2J\x1b\\");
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

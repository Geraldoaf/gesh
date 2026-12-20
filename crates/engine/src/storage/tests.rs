use super::snapshot::{SNAPSHOT_MAGIC, SNAPSHOT_VERSION};
use super::*;
use crate::fs_util::ensure_private_dir;
use crate::history_list::CommandStats;
use std::fs::OpenOptions;

type TreeState = (
    Vec<(String, CommandStats)>,
    Vec<(String, String, CommandStats)>,
);

fn collect_tree_state(tree: &DirTree) -> TreeState {
    let mut globals = Vec::new();
    tree.for_each_global(|cmd, stats| globals.push((cmd.to_string(), stats)));
    globals.sort_by(|a, b| a.0.cmp(&b.0));

    let mut dirs = Vec::new();
    tree.for_each_dir_entry(|pwd, cmd, stats| dirs.push((pwd.to_string(), cmd.to_string(), stats)));
    dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    (globals, dirs)
}

#[cfg(unix)]
#[test]
fn storage_creates_private_0700_dir_and_0600_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("private_gesh");
    let db_path = data_dir.join("events.jsonl");

    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    let ev = HistoryEvent {
        ts: 100,
        pwd: "/proj".to_string(),
        cmd: "cargo test".to_string(),
        exit: 0,
        prev: None,
    };
    tree.record(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
    storage.append(&ev).unwrap();
    storage.compact(&tree).unwrap();

    let dir_mode = fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777;
    let wal_mode = fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
    let snap_mode = fs::metadata(storage.snapshot_path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(wal_mode, 0o600);
    assert_eq!(snap_mode, 0o600);
}

#[test]
fn snapshot_v3_plus_wal_tail_matches_full_wal_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");

    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    let mut markov = MarkovTable::new();

    let initial_events = [
        HistoryEvent {
            ts: 100,
            pwd: "/home/u/proj".to_string(),
            cmd: "cargo test".to_string(),
            exit: 0,
            prev: None,
        },
        HistoryEvent {
            ts: 200,
            pwd: "/home/u/proj".to_string(),
            cmd: "cargo build".to_string(),
            exit: 1,
            prev: Some("cargo test".to_string()),
        },
        HistoryEvent {
            ts: 250,
            pwd: String::new(),
            cmd: "git status".to_string(),
            exit: 0,
            prev: None,
        },
    ];

    for ev in &initial_events {
        let next_id = if ev.pwd.is_empty() {
            tree.record_global_only_with_id(&ev.cmd, ev.ts, ev.exit)
        } else {
            tree.record_with_id(&ev.pwd, &ev.cmd, ev.ts, ev.exit)
        };
        if let Some(prev) = &ev.prev {
            let prev_id = tree.interner_mut().intern(prev);
            markov.record(&ev.pwd, prev_id, next_id, ev.ts, ev.exit);
        }
        storage.append(ev).unwrap();
    }

    storage.compact_full(&tree, Some(&markov)).unwrap();
    assert!(storage.snapshot_path().exists());

    // Append trailing WAL events after snapshot (including escaped JSON strings & Markov prev).
    let tail_events = [
        HistoryEvent {
            ts: 300,
            pwd: "/home/u/proj".to_string(),
            cmd: "cargo test".to_string(),
            exit: 0,
            prev: Some("cargo build".to_string()),
        },
        HistoryEvent {
            ts: 350,
            pwd: "/home/u/other".to_string(),
            cmd: "echo \"hello\\nworld\"".to_string(),
            exit: 0,
            prev: None,
        },
    ];
    for ev in &tail_events {
        let next_id = tree.record_with_id(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
        if let Some(prev) = &ev.prev {
            let prev_id = tree.interner_mut().intern(prev);
            markov.record(&ev.pwd, prev_id, next_id, ev.ts, ev.exit);
        }
        storage.append(ev).unwrap();
    }

    // Load with snapshot v3 + WAL tail
    let mut snap_storage = Storage::new(db_path.clone());
    let mut snap_tree = DirTree::new();
    let mut snap_markov = MarkovTable::new();
    snap_storage
        .load_into_full(&mut snap_tree, &mut snap_markov)
        .unwrap();

    // Compare against full WAL replay without snapshot
    fs::remove_file(snap_storage.snapshot_path()).unwrap();
    let mut wal_storage = Storage::new(db_path);
    let mut wal_tree = DirTree::new();
    let mut wal_markov = MarkovTable::new();
    wal_storage
        .load_into_full(&mut wal_tree, &mut wal_markov)
        .unwrap();

    assert_eq!(
        collect_tree_state(&snap_tree),
        collect_tree_state(&wal_tree)
    );
    assert_eq!(
        snap_markov.global_transition_count(),
        wal_markov.global_transition_count()
    );
    assert_eq!(
        snap_markov.dir_transition_count(),
        wal_markov.dir_transition_count()
    );
}

#[test]
fn v2_and_corrupt_snapshots_fall_back_to_full_wal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");

    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    let mut markov = MarkovTable::new();
    for i in 0..5 {
        let ev = HistoryEvent {
            ts: 1000 + i,
            pwd: "/proj/app".to_string(),
            cmd: format!("cargo check -p p{i}"),
            exit: 0,
            prev: (i > 0).then(|| format!("cargo check -p p{}", i - 1)),
        };
        let next_id = tree.record_with_id(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
        if let Some(prev) = &ev.prev {
            let prev_id = tree.interner_mut().intern(prev);
            markov.record(&ev.pwd, prev_id, next_id, ev.ts, ev.exit);
        }
        storage.append(&ev).unwrap();
    }
    storage.compact_full(&tree, Some(&markov)).unwrap();
    let valid_snap = fs::read(storage.snapshot_path()).unwrap();

    // 0) Version 2 snapshot safely falls back to full WAL replay
    let mut v2_snap = Vec::new();
    v2_snap.extend_from_slice(SNAPSHOT_MAGIC);
    v2_snap.extend_from_slice(&2u16.to_le_bytes());
    v2_snap.extend_from_slice(&0u64.to_le_bytes());
    v2_snap.extend_from_slice(&0u32.to_le_bytes());
    v2_snap.extend_from_slice(&0u32.to_le_bytes());
    v2_snap.extend_from_slice(&0u32.to_le_bytes());
    v2_snap.extend_from_slice(&0u32.to_le_bytes());
    fs::write(storage.snapshot_path(), &v2_snap).unwrap();
    let mut loaded_v2 = DirTree::new();
    let mut loaded_m_v2 = MarkovTable::new();
    let mut s0 = Storage::new(db_path.clone());
    assert_eq!(
        s0.load_into_full(&mut loaded_v2, &mut loaded_m_v2).unwrap(),
        5
    );
    assert_eq!(collect_tree_state(&loaded_v2), collect_tree_state(&tree));
    assert_eq!(loaded_m_v2.global_transition_count(), 4);

    // 1) Bad magic
    let mut bad_magic = valid_snap.clone();
    bad_magic[0] = b'X';
    fs::write(storage.snapshot_path(), &bad_magic).unwrap();
    let mut loaded = DirTree::new();
    let mut s1 = Storage::new(db_path.clone());
    assert_eq!(s1.load_into(&mut loaded).unwrap(), 5);
    assert_eq!(collect_tree_state(&loaded), collect_tree_state(&tree));

    // 2) Truncated snapshot
    fs::write(storage.snapshot_path(), &valid_snap[..valid_snap.len() / 2]).unwrap();
    let mut loaded2 = DirTree::new();
    let mut s2 = Storage::new(db_path.clone());
    assert_eq!(s2.load_into(&mut loaded2).unwrap(), 5);
    assert_eq!(collect_tree_state(&loaded2), collect_tree_state(&tree));

    // 3) Trailing garbage
    let mut with_garbage = valid_snap.clone();
    with_garbage.extend_from_slice(&[1, 2, 3]);
    fs::write(storage.snapshot_path(), &with_garbage).unwrap();
    let mut loaded3 = DirTree::new();
    let mut s3 = Storage::new(db_path.clone());
    assert_eq!(s3.load_into(&mut loaded3).unwrap(), 5);
    assert_eq!(collect_tree_state(&loaded3), collect_tree_state(&tree));

    // 4) Out-of-bounds cmd_id in snapshot v3 falls back to WAL
    let mut oob_cmd = Vec::new();
    oob_cmd.extend_from_slice(SNAPSHOT_MAGIC);
    oob_cmd.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    oob_cmd.extend_from_slice(&0u64.to_le_bytes());
    oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // cmd_count = 0
    oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // dir_count = 0
    oob_cmd.extend_from_slice(&1u32.to_le_bytes()); // global_count = 1
    oob_cmd.extend_from_slice(&99u32.to_le_bytes()); // OOB cmd_id = 99!
    oob_cmd.extend_from_slice(&1u32.to_le_bytes());
    oob_cmd.extend_from_slice(&1u64.to_le_bytes());
    oob_cmd.extend_from_slice(&0i32.to_le_bytes());
    oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // dir_group_count = 0
    oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // markov_global_count = 0
    oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // markov_dir_group_count = 0
    fs::write(storage.snapshot_path(), &oob_cmd).unwrap();
    let mut loaded4 = DirTree::new();
    let mut s4 = Storage::new(db_path.clone());
    assert_eq!(s4.load_into(&mut loaded4).unwrap(), 5);
    assert_eq!(collect_tree_state(&loaded4), collect_tree_state(&tree));

    // 5) wal_offset > wal_file_len
    let mut bad_offset = valid_snap;
    bad_offset[6..14].copy_from_slice(&u64::MAX.to_le_bytes());
    fs::write(storage.snapshot_path(), &bad_offset).unwrap();
    let mut loaded5 = DirTree::new();
    let mut s5 = Storage::new(db_path);
    assert_eq!(s5.load_into(&mut loaded5).unwrap(), 5);
    assert_eq!(collect_tree_state(&loaded5), collect_tree_state(&tree));
}

#[test]
fn prepared_snapshot_writes_atomically_and_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");

    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    let mut markov = MarkovTable::new();
    let payload = "echo ".to_string() + &"a".repeat(200);

    let mut prepared = None;
    for i in 0..1500u64 {
        let cmd = format!("{payload}_{i:04}");
        let ev = HistoryEvent {
            ts: 1_700_000_000 + i,
            pwd: "/work/repo".to_string(),
            cmd: cmd.clone(),
            exit: 0,
            prev: None,
        };
        tree.record(&ev.pwd, &cmd, ev.ts, ev.exit);
        storage.append(&ev).unwrap();
        if let Some(p) = storage
            .prepare_auto_compact_v4(&tree, Some(&markov))
            .unwrap()
        {
            prepared = Some(p);
            break;
        }
    }

    let snap = prepared.expect("expected PreparedSnapshot once WAL exceeded 256 KB");
    write_prepared_snapshot(&snap).unwrap();
    assert!(storage.snapshot_path().exists());

    let mut reloaded_storage = Storage::new(db_path);
    let mut reloaded_tree = DirTree::new();
    reloaded_storage
        .load_into_full(&mut reloaded_tree, &mut markov)
        .unwrap();
    assert_eq!(
        collect_tree_state(&reloaded_tree),
        collect_tree_state(&tree)
    );
}

#[test]
fn auto_compact_triggers_above_256kb_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");

    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    let payload = "echo ".to_string() + &"a".repeat(200);

    let mut compacted_count = 0usize;
    for i in 0..1500u64 {
        let cmd = format!("{payload}_{i:04}");
        let ev = HistoryEvent {
            ts: 1_700_000_000 + i,
            pwd: "/work/repo".to_string(),
            cmd: cmd.clone(),
            exit: 0,
            prev: None,
        };
        tree.record(&ev.pwd, &cmd, ev.ts, ev.exit);
        storage.append(&ev).unwrap();
        if storage.maybe_auto_compact(&tree).unwrap() {
            compacted_count += 1;
        }
    }

    assert!(
        compacted_count >= 1,
        "expected maybe_auto_compact to trigger once WAL exceeded 256 KB"
    );
    assert!(storage.snapshot_path().exists());
    assert!(storage.wal_bytes_since_snapshot() <= AUTO_COMPACT_THRESHOLD_BYTES);

    let mut reloaded_storage = Storage::new(db_path);
    let mut reloaded_tree = DirTree::new();
    reloaded_storage.load_into(&mut reloaded_tree).unwrap();
    assert_eq!(
        collect_tree_state(&reloaded_tree),
        collect_tree_state(&tree)
    );
}

#[test]
fn zsh_and_fish_importers_parse_and_scrub_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let zsh_path = dir.path().join(".zsh_history");
    let fish_path = dir.path().join("fish_history");

    fs::write(
        &zsh_path,
        ": 1700000100:0;cargo test\n\
         : 1700000200:5;GITHUB_TOKEN=ghp_secret123 git push\n\
         plain_command --flag\n",
    )
    .unwrap();

    fs::write(
        &fish_path,
        "- cmd: echo hello\\nworld\\\\test\n  when: 1700000300\n  paths:\n    - README.md\n\
         - cmd: curl -H 'Bearer tok_abc123' https://x\n  when: 1700000400\n\
         - cmd: git status\n",
    )
    .unwrap();

    let mut storage = Storage::new(db_path.clone());
    let zsh_n = storage
        .import_zsh_history(&zsh_path, 1_750_000_000, true)
        .unwrap();
    assert_eq!(zsh_n, 2);

    let fish_n = storage
        .import_fish_history(&fish_path, 1_750_000_000, true)
        .unwrap();
    assert_eq!(fish_n, 2);

    let mut tree = DirTree::new();
    let mut reload_storage = Storage::new(db_path);
    reload_storage.load_into(&mut tree).unwrap();

    let mut cmds = Vec::new();
    tree.for_each_global(|cmd, stats| cmds.push((cmd.to_string(), stats)));
    assert_eq!(cmds.len(), 4);
    assert!(cmds
        .iter()
        .any(|(c, s)| c == "cargo test" && s.last_used == 1_700_000_100));
    assert!(cmds.iter().any(|(c, _)| c == "plain_command --flag"));
    assert!(cmds
        .iter()
        .any(|(c, s)| c == "echo hello\nworld\\test" && s.last_used == 1_700_000_300));
    assert!(cmds.iter().any(|(c, _)| c == "git status"));
}

#[test]
fn reload_tail_consumes_only_complete_lines() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");

    let mut storage = Storage::new(db_path.clone());
    let ev1 = HistoryEvent {
        ts: 100,
        pwd: "/a".to_string(),
        cmd: "ls -la".to_string(),
        exit: 0,
        prev: None,
    };
    storage.append(&ev1).unwrap();

    let mut reader_storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    assert_eq!(reader_storage.load_into(&mut tree).unwrap(), 1);

    let ev2 = HistoryEvent {
        ts: 200,
        pwd: "/a".to_string(),
        cmd: "cargo check".to_string(),
        exit: 0,
        prev: Some("ls -la".to_string()),
    };
    let mut file = OpenOptions::new().append(true).open(&db_path).unwrap();
    writeln!(file, "{}", serde_json::to_string(&ev2).unwrap()).unwrap();
    write!(file, "{{\"ts\":300,\"pwd\":\"/a\",\"cmd\":\"partial").unwrap();
    file.flush().unwrap();

    let mut replayed = Vec::new();
    let count1 = reader_storage
        .reload_tail(|pwd, prev, cmd, ts, exit| {
            replayed.push((
                pwd.to_string(),
                prev.map(str::to_string),
                cmd.to_string(),
                ts,
                exit,
            ));
        })
        .unwrap();
    assert_eq!(count1, 1);
    assert_eq!(replayed[0].2, "cargo check");
    assert_eq!(replayed[0].1.as_deref(), Some("ls -la"));

    writeln!(file, "_done\",\"exit\":0}}").unwrap();
    file.flush().unwrap();
    replayed.clear();

    let count2 = reader_storage
        .reload_tail(|pwd, prev, cmd, ts, exit| {
            replayed.push((
                pwd.to_string(),
                prev.map(str::to_string),
                cmd.to_string(),
                ts,
                exit,
            ));
        })
        .unwrap();
    assert_eq!(count2, 1);
    assert_eq!(replayed[0].2, "partial_done");
}

#[cfg(unix)]
#[test]
fn ensure_private_dir_rejects_symlink_target() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real_dir = dir.path().join("real_dir");
    fs::create_dir(&real_dir).unwrap();
    let link_dir = dir.path().join("link_dir");
    symlink(&real_dir, &link_dir).unwrap();

    let err = ensure_private_dir(&link_dir).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    let db_path = link_dir.join("events.jsonl");
    let mut storage = Storage::new(db_path);
    let ev = HistoryEvent {
        ts: 100,
        pwd: "/proj".to_string(),
        cmd: "cargo test".to_string(),
        exit: 0,
        prev: None,
    };
    let append_err = storage.append(&ev).unwrap_err();
    assert_eq!(append_err.kind(), std::io::ErrorKind::PermissionDenied);
}

#[cfg(unix)]
#[test]
fn open_private_append_rejects_symlink_target_without_chmod() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let external = dir.path().join("external_file");
    fs::write(&external, b"original\n").unwrap();
    fs::set_permissions(&external, fs::Permissions::from_mode(0o644)).unwrap();

    let db_path = dir.path().join("events.jsonl");
    symlink(&external, &db_path).unwrap();

    let mut storage = Storage::new(db_path);
    let ev = HistoryEvent {
        ts: 100,
        pwd: "/proj".to_string(),
        cmd: "cargo test".to_string(),
        exit: 0,
        prev: None,
    };
    let err = storage.append(&ev).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    assert_eq!(fs::read(&external).unwrap(), b"original\n");
    let mode = fs::metadata(&external).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644);
}

#[test]
fn check_wal_replaced_detects_rewrite_shrink_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let mut writer = Storage::new(db_path.clone());
    let mut reader = Storage::new(db_path.clone());

    assert!(!reader.check_wal_replaced().unwrap());

    let ev1 = HistoryEvent {
        ts: 100,
        pwd: "/a".to_string(),
        cmd: "cargo test".to_string(),
        exit: 0,
        prev: None,
    };
    writer.append(&ev1).unwrap();
    let mut tree = DirTree::new();
    assert_eq!(reader.load_into(&mut tree).unwrap(), 1);
    assert!(!reader.check_wal_replaced().unwrap());

    // Atomic rewrite with an equal/larger event still changes inode on Unix
    let ev2 = HistoryEvent {
        ts: 200,
        pwd: "/a".to_string(),
        cmd: "cargo clippy --all-targets -- -D warnings".to_string(),
        exit: 0,
        prev: None,
    };
    writer.rewrite_events(&[ev1.clone(), ev2]).unwrap();
    #[cfg(unix)]
    assert!(reader.check_wal_replaced().unwrap());

    // Reload and verify deletion is detected
    assert_eq!(reader.load_into(&mut tree).unwrap(), 2);
    assert!(!reader.check_wal_replaced().unwrap());
    fs::remove_file(&db_path).unwrap();
    assert!(reader.check_wal_replaced().unwrap());

    // Truncate/shrink detection even without inode change
    writer.append(&ev1).unwrap();
    writer.append(&ev1).unwrap();
    assert_eq!(reader.load_into(&mut tree).unwrap(), 2);
    let f = OpenOptions::new().write(true).open(&db_path).unwrap();
    f.set_len(1).unwrap();
    drop(f);
    assert!(reader.check_wal_replaced().unwrap());
}

#[test]
fn snapshot_roundtrip_preserves_markov_last_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    let mut markov = MarkovTable::new();

    let ev = HistoryEvent {
        ts: 1000,
        pwd: "/proj".to_string(),
        cmd: "cargo test".to_string(),
        exit: 1,
        prev: Some("git status".to_string()),
    };
    storage.append(&ev).unwrap();
    let next_id = tree.record_with_id("/proj", "cargo test", 1000, 1);
    let prev_id = tree.interner_mut().intern("git status");
    markov.record("/proj", prev_id, next_id, 1000, 1);
    storage.compact_full(&tree, Some(&markov)).unwrap();

    let mut storage2 = Storage::new(db_path);
    let mut tree2 = DirTree::new();
    let mut markov2 = MarkovTable::new();
    storage2.load_into_full(&mut tree2, &mut markov2).unwrap();

    let mut found_exit_1 = false;
    markov2.for_each_global(|_, _, stats| {
        if stats.last_exit_code == 1 {
            found_exit_1 = true;
        }
    });
    assert!(found_exit_1);
}

#[test]
fn snapshot_bitflip_is_rejected_by_crc_and_replayed_from_wal() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let snap_path = dir.path().join("snapshot.bin");
    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    let markov = MarkovTable::new();

    let ev = HistoryEvent {
        ts: 100,
        pwd: "/proj".to_string(),
        cmd: "echo hello".to_string(),
        exit: 0,
        prev: None,
    };
    storage.append(&ev).unwrap();
    tree.record_with_id("/proj", "echo hello", 100, 0);
    storage.compact_full(&tree, Some(&markov)).unwrap();

    let mut bytes = fs::read(&snap_path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    fs::write(&snap_path, &bytes).unwrap();

    let mut storage2 = Storage::new(db_path);
    let mut tree2 = DirTree::new();
    let mut markov2 = MarkovTable::new();
    let loaded = storage2.load_into_full(&mut tree2, &mut markov2).unwrap();
    assert_eq!(loaded, 1);
    assert_eq!(tree2.global_len(), 1);
}

#[test]
fn corrupt_wal_lines_counted_and_valid_events_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    fs::write(
        &db_path,
        concat!(
            "{\"ts\":1,\"pwd\":\"/a\",\"cmd\":\"echo 1\",\"exit\":0}\n",
            "{corrupt line 1\n",
            "{\"ts\":2,\"pwd\":\"/a\",\"cmd\":\"echo 2\",\"exit\":0}\n",
            "not json at all\n",
        ),
    )
    .unwrap();

    let mut storage = Storage::new(db_path.clone());
    let mut tree = DirTree::new();
    assert_eq!(storage.load_into(&mut tree).unwrap(), 2);
    assert_eq!(storage.discarded_wal_lines(), 2);

    let mut f = OpenOptions::new().append(true).open(&db_path).unwrap();
    writeln!(f, "{{broken tail").unwrap();
    drop(f);
    assert_eq!(storage.reload_tail(|_, _, _, _, _| {}).unwrap(), 0);
    assert_eq!(storage.discarded_wal_lines(), 3);
}

#[test]
fn prepare_auto_compact_keeps_delta_until_write_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let mut storage = Storage::new(db_path);
    let mut tree = DirTree::new();
    let markov = MarkovTable::new();

    let payload = "x".repeat(200);
    for i in 0..1500u64 {
        let cmd = format!("echo {payload} {i}");
        let ev = HistoryEvent {
            ts: i,
            pwd: "/p".to_string(),
            cmd: cmd.clone(),
            exit: 0,
            prev: None,
        };
        storage.append(&ev).unwrap();
        tree.record_with_id("/p", &cmd, i, 0);
    }

    let snap1 = storage
        .prepare_auto_compact_v4(&tree, Some(&markov))
        .unwrap()
        .expect("should prepare snapshot above threshold");
    // Enquanto pendente, não re-serializa
    assert!(storage
        .prepare_auto_compact_v4(&tree, Some(&markov))
        .unwrap()
        .is_none());
    // Se abortar, volta a preparar
    storage.abort_pending_snapshot();
    let snap2 = storage
        .prepare_auto_compact_v4(&tree, Some(&markov))
        .unwrap()
        .expect("should re-prepare after abort");
    assert_eq!(snap1.wal_offset, snap2.wal_offset);
    write_prepared_snapshot(&snap2).unwrap();
    storage.confirm_prepared_snapshot(&snap2);
    assert!(storage
        .prepare_auto_compact_v4(&tree, Some(&markov))
        .unwrap()
        .is_none());
}

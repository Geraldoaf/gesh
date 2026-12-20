use super::suggest::source_rank;
use super::*;
use crate::score::is_valid_cd_for_pwd_with_home;
use crate::score::{compute_score, path_validity_factor};
use crate::storage::write_prepared_snapshot;
use std::collections::HashMap;

struct TestRng(u64);

impl TestRng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, bound: usize) -> usize {
        (self.next_u64() % (bound as u64)) as usize
    }
}

fn brute_force_suggest_at(
    engine: &Engine,
    pwd: &str,
    prefix: &str,
    now_secs: u64,
    max_results: usize,
) -> Vec<Suggestion> {
    if prefix.is_empty() || max_results == 0 {
        return Vec::new();
    }

    let mut best: HashMap<String, Suggestion> = HashMap::new();
    let mut layers = vec![(
        engine.tree.query_exact(pwd, prefix),
        engine.config.weight_exact_dir,
        SuggestionSource::ExactDir,
    )];
    if !engine.config.strict_dir {
        layers.push((
            engine.tree.query_nearby(pwd, prefix),
            engine.config.weight_nearby_dir,
            SuggestionSource::NearbyDir,
        ));
        layers.push((
            engine.tree.query_global(prefix),
            engine.config.weight_global,
            SuggestionSource::Global,
        ));
    }

    for (entries, weight, source) in layers {
        for (cmd, stats) in entries {
            if cmd == prefix {
                continue;
            }
            let factor = if engine.config.validate_cd_paths {
                path_validity_factor(&cmd, pwd, engine.home_dir.as_deref())
            } else {
                1.0
            };
            if factor <= 0.0 {
                continue;
            }

            let score = compute_score(&stats, weight, now_secs, &engine.config) * factor;
            let cand_key = (score, stats.last_used, stats.count, source_rank(source));
            best.entry(cmd.clone())
                .and_modify(|existing| {
                    let exist_key = (
                        existing.score,
                        existing.last_used,
                        existing.count,
                        source_rank(existing.source),
                    );
                    let better = cand_key
                        .0
                        .total_cmp(&exist_key.0)
                        .then_with(|| cand_key.1.cmp(&exist_key.1))
                        .then_with(|| cand_key.2.cmp(&exist_key.2))
                        .then_with(|| cand_key.3.cmp(&exist_key.3));
                    if better == std::cmp::Ordering::Greater {
                        existing.score = score;
                        existing.count = stats.count;
                        existing.last_used = stats.last_used;
                        existing.source = source;
                    }
                })
                .or_insert(Suggestion {
                    command: cmd,
                    score,
                    count: stats.count,
                    last_used: stats.last_used,
                    source,
                });
        }
    }

    let mut list: Vec<Suggestion> = best.into_values().collect();
    list.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.last_used.cmp(&a.last_used))
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.command.cmp(&b.command))
    });
    list.truncate(max_results);
    list
}

#[test]
fn user_scenario_cd_in_home_prefers_frequent_project() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("Documentos/Projetos/algumProjeto");
    let other = dir.path().join("tmp_avulso");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&other).unwrap();

    let home = dir.path().to_str().unwrap();
    let mut engine = Engine::in_memory(EngineConfig::default());
    let now = 1_750_000_000;

    for day in 1..=20 {
        engine.record_at(
            home,
            "cd Documentos/Projetos/algumProjeto",
            now - day * 86_400,
            0,
        );
    }
    engine.record_at(home, "cd tmp_avulso", now - 3_600, 0);
    engine.record_at(proj.to_str().unwrap(), "cd src", now - 60, 0);

    let suggestions = engine.suggest_at(home, "cd ", now, 5);
    assert_eq!(suggestions.len(), 2);
    assert_eq!(
        suggestions[0].command,
        "cd Documentos/Projetos/algumProjeto"
    );
    assert_eq!(suggestions[0].source, SuggestionSource::ExactDir);
    assert_eq!(suggestions[1].command, "cd tmp_avulso");
}

#[test]
fn directory_context_beats_global_recency() {
    let cfg = EngineConfig {
        validate_cd_paths: false,
        fuzzy_fallback: false,
        ..Default::default()
    };
    let mut engine = Engine::in_memory(cfg);
    let now = 1_750_000_000;

    engine.record_at("/proj/rust", "cargo test --workspace", now - 86_400, 0);
    engine.record_at("/proj/other", "cargo run --release", now - 10, 0);

    let res = engine.suggest_at("/proj/rust", "cargo ", now, 3);
    assert_eq!(res[0].command, "cargo test --workspace");
    assert_eq!(res[0].source, SuggestionSource::ExactDir);
    assert_eq!(
        engine.suggest_top("/proj/rust", "cargo "),
        Some("cargo test --workspace".to_string())
    );
}

#[test]
fn oracle_equivalence_across_2000_commands_and_20_dirs() {
    let temp = tempfile::tempdir().unwrap();
    let mut dirs = Vec::with_capacity(20);
    for g in 0..4 {
        for p in 0..5 {
            let d = temp.path().join(format!("group_{g}/proj_{p}"));
            std::fs::create_dir_all(&d).unwrap();
            dirs.push(d);
        }
    }
    for i in 0..12 {
        std::fs::create_dir_all(dirs[0].join(format!("sub_{i:02}"))).unwrap();
    }
    std::fs::create_dir_all(dirs[0].join("ação")).unwrap();
    std::fs::write(dirs[0].join("existing.txt"), "ok").unwrap();

    let mut rng = TestRng(0x1234_5678_9ABC_DEF0);
    let now = 1_750_000_000u64;

    let mut cmds = Vec::with_capacity(2000);
    for i in 0..12 {
        cmds.push(format!("cd sub_{i:02}"));
    }
    cmds.push("cd ação".to_string());
    cmds.push("cd ação_missing".to_string());
    cmds.push("cat existing.txt".to_string());
    for i in 0..20 {
        cmds.push(format!("cat missing_file_{i:02}.txt"));
    }
    for i in 0..165 {
        cmds.push(format!("cd missing_{i:03}"));
    }
    for i in 0..100 {
        cmds.push(format!("echo olá_mundo_{i:03}"));
        cmds.push(format!("echo olé_teste_{i:03}"));
    }
    for i in 0..100 {
        cmds.push(format!("tie_cmd_{i:03}"));
    }
    let verbs = ["cargo", "git", "python3", "ls", "rg", "docker"];
    while cmds.len() < 2000 {
        let idx = cmds.len();
        let v = verbs[idx % verbs.len()];
        cmds.push(format!("{v} op_{} arg_{idx:04}", idx % 17));
    }

    let configs = [
        EngineConfig {
            fuzzy_fallback: false,
            strict_dir: true,
            ..EngineConfig::default()
        },
        EngineConfig {
            fuzzy_fallback: false,
            strict_dir: false,
            ..EngineConfig::default()
        },
        EngineConfig {
            error_penalty: 2.5,
            validate_cd_paths: true,
            fuzzy_fallback: false,
            strict_dir: false,
            ..EngineConfig::default()
        },
        EngineConfig {
            validate_cd_paths: false,
            fuzzy_fallback: false,
            strict_dir: true,
            ..EngineConfig::default()
        },
    ];

    for (cfg_idx, cfg) in configs.into_iter().enumerate() {
        let mut engine = Engine::in_memory(cfg);

        for (idx, cmd) in cmds.iter().enumerate() {
            let d_idx = if cmd.starts_with("tie_cmd_") {
                0
            } else {
                rng.gen_range(dirs.len())
            };
            let ts = if cmd.starts_with("tie_cmd_") {
                now - 1000
            } else if idx % 29 == 0 {
                now + (rng.gen_range(500) as u64)
            } else {
                now - (rng.gen_range(20 * 86_400) as u64)
            };
            let exit = if cmd.starts_with("tie_cmd_") {
                0
            } else if rng.gen_range(5) == 0 {
                1
            } else {
                0
            };
            engine.record_at(dirs[d_idx].to_str().unwrap(), cmd, ts, exit);
        }

        for _ in 0..3000 {
            let c_idx = rng.gen_range(2000);
            if cmds[c_idx].starts_with("tie_cmd_") {
                continue;
            }
            let d_idx = rng.gen_range(dirs.len());
            let ts = now - (rng.gen_range(14 * 86_400) as u64);
            let exit = if rng.gen_range(6) == 0 { 1 } else { 0 };
            engine.record_at(dirs[d_idx].to_str().unwrap(), &cmds[c_idx], ts, exit);
        }

        let prefixes = [
            "c",
            "cd ",
            "cd a",
            "cd ação",
            "cat ",
            "echo ol",
            "echo olá",
            "tie_",
            "cargo",
            "g",
            "nonexistent_prefix",
        ];
        let test_pwds = [
            dirs[0].to_str().unwrap(),
            dirs[1].to_str().unwrap(),
            "/unseen/dir/path",
        ];

        for &pwd in &test_pwds {
            for &prefix in &prefixes {
                for max_res in [1usize, 5, 10, 50] {
                    let got = engine.suggest_at(pwd, prefix, now, max_res);
                    let expected = brute_force_suggest_at(&engine, pwd, prefix, now, max_res);

                    assert_eq!(
                        got.len(),
                        expected.len(),
                        "cfg={cfg_idx} pwd={pwd} prefix={prefix:?} max={max_res}"
                    );
                    for (rank, (g, e)) in got.iter().zip(expected.iter()).enumerate() {
                        assert_eq!(
                            g.command, e.command,
                            "command mismatch at rank {rank} (cfg={cfg_idx}, prefix={prefix:?})"
                        );
                        assert!(
                            (g.score - e.score).abs() < 1e-12,
                            "score mismatch at rank {rank}: {} vs {}",
                            g.score,
                            e.score
                        );
                        assert_eq!(g.count, e.count);
                        assert_eq!(g.last_used, e.last_used);
                        assert_eq!(g.source, e.source);
                    }
                }
            }
        }
    }
}

#[test]
fn lazy_cd_validation_checks_far_fewer_than_total_entries() {
    let dir = tempfile::tempdir().unwrap();
    let pwd = dir.path().to_str().unwrap();
    let cfg = EngineConfig {
        fuzzy_fallback: false,
        ..Default::default()
    };
    let mut engine = Engine::in_memory(cfg);
    let now = 1_750_000_000u64;

    for i in 0..20 {
        let name = format!("valid_{i:02}");
        std::fs::create_dir(dir.path().join(&name)).unwrap();
        for rep in 0..10 {
            engine.record_at(pwd, &format!("cd {name}"), now - rep * 60, 0);
        }
    }
    for i in 0..3 {
        for rep in 0..15 {
            engine.record_at(pwd, &format!("cd top_missing_{i:02}"), now - rep * 30, 0);
        }
    }
    for i in 0..477 {
        engine.record_at(pwd, &format!("cd low_missing_{i:03}"), now - 86_400, 0);
    }

    let mut checks = 0usize;
    let results = engine.suggest_at_with_validator(pwd, None, "cd ", now, 5, |cmd, p, home| {
        checks += 1;
        if is_valid_cd_for_pwd_with_home(cmd, p, home) {
            1.0
        } else {
            0.0
        }
    });

    assert_eq!(results.len(), 5);
    assert!(results.iter().all(|s| s.command.starts_with("cd valid_")));
    assert!(
        checks <= 10,
        "expected lazy cd validation to run <= 10 checks out of 500 entries, got {checks}"
    );
}

#[test]
fn lazy_auxiliary_indexes_stay_none_on_open_and_build_only_when_needed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");

    let mut engine = Engine::open(db_path.clone(), EngineConfig::default()).unwrap();
    engine.record("/proj", "cargo test -p gesh-engine", 0);
    engine.compact().unwrap();

    let reopened = Engine::open(db_path, EngineConfig::default()).unwrap();
    // Neither fuzzy nor stack is built at open().
    assert!(reopened.fuzzy.read().unwrap().is_none());
    assert!(reopened.stack.read().unwrap().is_none());

    // Exact prefix match >= max_results does not trigger fuzzy or stack (strict_dir=true).
    let exact = reopened.suggest("/proj", "cargo ", 1);
    assert_eq!(exact.len(), 1);
    assert!(reopened.fuzzy.read().unwrap().is_none());
    assert!(reopened.stack.read().unwrap().is_none());

    // Fuzzy query builds fuzzy index lazily on demand, while stack stays None.
    let fuzzy = reopened.suggest("/proj", "cargo eng", 5);
    assert_eq!(fuzzy.len(), 1);
    assert!(reopened.fuzzy.read().unwrap().is_some());
    assert!(reopened.stack.read().unwrap().is_none());
}

#[test]
fn secret_scrubbing_skips_sensitive_commands_in_record_and_importers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let bash_hist = dir.path().join(".bash_history");
    std::fs::write(
        &bash_hist,
        "cargo check\nOPENAI_API_KEY=sk-proj12345678 python run.py\nmysql --password=secret\npsql postgres://u:pass123@host/db\ngit status\n",
    )
    .unwrap();

    let mut engine = Engine::open(db_path.clone(), EngineConfig::default()).unwrap();
    engine.record("/proj", "GITHUB_TOKEN=ghp_1234567890 gh pr list", 0);
    engine.record("/proj", "curl -u admin:hunter2 https://example.com", 0);
    engine.record("/proj", "cargo test -p gesh-engine", 0);
    engine.record_with_prev(
        "/proj",
        Some("export API_SECRET=topsecret"),
        "cargo clippy",
        0,
    );
    let imported = engine.import_bash_history(&bash_hist).unwrap();
    assert_eq!(imported, 2);

    let all = engine.search("/proj", "", SearchScope::Global, 50);
    assert!(all.iter().any(|s| s.command == "cargo test -p gesh-engine"));
    assert!(all.iter().any(|s| s.command == "cargo clippy"));
    assert!(all.iter().any(|s| s.command == "cargo check"));
    assert!(all.iter().any(|s| s.command == "git status"));
    assert!(!all.iter().any(|s| s.command.contains("ghp_")));
    assert!(!all.iter().any(|s| s.command.contains("sk-proj")));
    assert!(!all.iter().any(|s| s.command.contains("secret")));
    assert!(!all.iter().any(|s| s.command.contains("pass123")));
    assert!(!all.iter().any(|s| s.command.contains("hunter2")));
}

#[test]
fn forget_matching_dry_run_exact_and_substring_rewrites_wal_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };

    let mut engine = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    engine.record_at("/proj", "echo SUPER_SECRET_999", 100, 0);
    engine.record_at(
        "/proj",
        "curl https://example.com?s=super_secret_999",
        200,
        0,
    );
    engine.record_at("/proj", "cargo test", 300, 0);
    engine.record_with_prev("/proj", Some("echo SUPER_SECRET_999"), "git status", 0);
    engine.compact().unwrap();

    // Empty pattern matches nothing
    let empty_rep = engine.forget_matching("", false, false).unwrap();
    assert_eq!(empty_rep.matched_events, 0);
    assert_eq!(engine.global_command_count(), 4);

    // Dry-run does not alter state
    let dry_rep = engine
        .forget_matching("super_secret_999", false, true)
        .unwrap();
    assert_eq!(dry_rep.matched_events, 2);
    assert_eq!(dry_rep.matched_unique_commands, 2);
    assert_eq!(engine.global_command_count(), 4);

    // Exact match only forgets exact string
    let exact_rep = engine
        .forget_matching("echo SUPER_SECRET_999", true, false)
        .unwrap();
    assert_eq!(exact_rep.matched_events, 1);
    assert_eq!(exact_rep.matched_unique_commands, 1);
    assert_eq!(engine.global_command_count(), 3);

    // Substring case-insensitive removes the remaining leak
    let sub_rep = engine
        .forget_matching("SUPER_SECRET_999", false, false)
        .unwrap();
    assert_eq!(sub_rep.matched_events, 1);
    assert_eq!(engine.global_command_count(), 2);

    // Reopen from disk confirms WAL + v3 snapshot no longer contain forgotten commands
    let reopened = Engine::open(db_path, cfg).unwrap();
    assert_eq!(reopened.global_command_count(), 2);
    assert!(reopened
        .search("/proj", "secret", SearchScope::Global, 10)
        .is_empty());
    assert!(!reopened
        .search("/proj", "cargo", SearchScope::Global, 10)
        .is_empty());
}

#[test]
fn gc_prunes_by_age_and_max_entries_and_supports_dry_run() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };
    let mut engine = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    let now = unix_now();

    // 3 old events (100 days ago) + 4 recent events
    for i in 0..3u64 {
        engine.record_at("/proj", &format!("old_cmd_{i}"), now - 100 * 86_400 + i, 0);
    }
    for i in 0..4u64 {
        engine.record_at("/proj", &format!("new_cmd_{i}"), now - 60 + i, 0);
    }

    // Dry run keeps 2 newest out of events newer than 30 days
    let dry = engine.gc(Some(30), Some(2), true).unwrap();
    assert_eq!(dry.before_events, 7);
    assert_eq!(dry.after_events, 2);
    assert_eq!(dry.removed_events, 5);
    assert!(dry.after_bytes < dry.before_bytes);
    assert_eq!(engine.global_command_count(), 7);

    // Actual GC run
    let real = engine.gc(Some(30), Some(2), false).unwrap();
    assert_eq!(real.before_events, 7);
    assert_eq!(real.after_events, 2);
    assert_eq!(real.removed_events, 5);
    assert_eq!(engine.global_command_count(), 2);

    let reopened = Engine::open(db_path, cfg).unwrap();
    assert_eq!(reopened.global_command_count(), 2);
    assert!(!reopened
        .search("/proj", "new_cmd_2", SearchScope::Global, 5)
        .is_empty());
    assert!(!reopened
        .search("/proj", "new_cmd_3", SearchScope::Global, 5)
        .is_empty());
    assert!(reopened
        .search("/proj", "old_cmd", SearchScope::Global, 5)
        .is_empty());
}

#[test]
fn deferred_compact_returns_prepared_snapshot_and_writes_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };
    let mut engine = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    let payload = "echo ".to_string() + &"z".repeat(220);

    let mut prepared = None;
    for i in 0..1500u64 {
        if let Some(snap) = engine.record_with_prev_deferred_compact(
            "/proj/deferred",
            Some("ls"),
            &format!("{payload}_{i:04}"),
            0,
        ) {
            prepared = Some(snap);
            break;
        }
    }
    let snap = prepared.expect("deferred compact should produce PreparedSnapshot");
    write_prepared_snapshot(&snap).unwrap();
    assert!(dir.path().join("snapshot.bin").exists());

    let reopened = Engine::open(db_path, cfg).unwrap();
    assert_eq!(
        reopened.global_command_count(),
        engine.global_command_count()
    );
}

#[test]
fn markov_prediction_boosts_expected_next_command() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let cfg = EngineConfig {
        validate_cd_paths: false,
        strict_dir: false,
        ..Default::default()
    };
    let mut engine = Engine::open(db_path.clone(), cfg.clone()).unwrap();

    for _ in 0..5 {
        engine.record_with_prev("/proj/a", Some("git add ."), "git commit -m wip", 0);
    }
    engine.record("/proj/b", "git status", 0);
    engine.record("/proj/b", "git checkout main", 0);

    let res = engine.suggest_with_prev("/proj/new", Some("git add ."), "git ", 5);
    assert!(!res.is_empty());
    assert_eq!(res[0].command, "git commit -m wip");
    assert_eq!(res[0].source, SuggestionSource::Markov);

    // Compact to v3 snapshot and reopen: Markov prediction still works!
    engine.compact().unwrap();
    let reopened = Engine::open(db_path, cfg).unwrap();
    let res2 = reopened.suggest_with_prev("/proj/new", Some("git add ."), "git ", 5);
    assert_eq!(res2[0].command, "git commit -m wip");
    assert_eq!(res2[0].source, SuggestionSource::Markov);
}

#[test]
fn intra_dir_markov_overrides_exact_dir_under_strict_dir() {
    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..EngineConfig::default()
    };
    let mut engine = Engine::in_memory(cfg);
    let now = 1_750_000_000u64;

    for i in 0..3u64 {
        engine.record_at_with_prev(
            "/proj/ble",
            Some("git add -A"),
            "git commit -m fix",
            now - 10 - i,
            0,
        );
    }
    for i in 0..2u64 {
        engine.record_at_with_prev("/proj/ble", Some("ls"), "git status", now - i, 0);
    }

    let without_prev = engine.suggest_at_with_prev("/proj/ble", None, "git ", now, 5);
    assert_eq!(without_prev[0].command, "git commit -m fix");
    assert_eq!(without_prev[0].source, SuggestionSource::ExactDir);

    let with_ls = engine.suggest_at_with_prev("/proj/ble", Some("ls"), "git ", now, 5);
    assert_eq!(with_ls[0].command, "git status");
    assert_eq!(with_ls[0].source, SuggestionSource::Markov);
}

#[test]
fn strict_dir_default_isolates_directory_tree_from_global() {
    let mut engine = Engine::in_memory(EngineConfig::default());
    assert!(engine.config().strict_dir);
    let now = 1_750_000_000u64;

    for i in 0..57u64 {
        engine.record_at("/home/user", "clear", now - 100 - i, 0);
    }
    engine.record_at("/home/user", "cat /etc/fstab", now - 50, 0);
    engine.record_at("/home/user/ble", "ls", now - 10, 0);

    assert!(engine.suggest_at("/home/user/ble", "c", now, 10).is_empty());
    assert!(engine
        .suggest_at("/home/user/ble", "ca", now, 10)
        .is_empty());
    // Consultas fuzzy reais que só casam com comandos de outro diretório
    assert!(engine
        .suggest_at("/home/user/ble", "clea", now, 10)
        .is_empty());
    assert!(engine
        .suggest_at("/home/user/ble", "cat fst", now, 10)
        .is_empty());
    assert_eq!(
        engine.suggest_at("/home/user/ble", "l", now, 10)[0].command,
        "ls"
    );

    engine.record_at("/home/user/ble", "cargo test", now, 0);
    let res = engine.suggest_at("/home/user/ble", "c", now, 10);
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].command, "cargo test");
    assert_eq!(res[0].source, SuggestionSource::ExactDir);
}

#[test]
fn fuzzy_fallback_matches_cd_ble_when_prefix_has_fewer_results() {
    let dir = tempfile::tempdir().unwrap();
    let ble_dir = dir.path().join("Documentos/Projetos/ble");
    std::fs::create_dir_all(&ble_dir).unwrap();
    let pwd = dir.path().to_str().unwrap();

    let mut engine = Engine::in_memory(EngineConfig::default());
    let now = 1_750_000_000u64;
    engine.record_at(pwd, "cd Documentos/Projetos/ble", now - 60, 0);

    let res = engine.suggest_at(pwd, "cd ble", now, 5);
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].command, "cd Documentos/Projetos/ble");
    assert_eq!(res[0].source, SuggestionSource::Fuzzy);
}

#[test]
fn stack_detection_suggests_rust_commands_in_unseen_rust_project() {
    let temp = tempfile::tempdir().unwrap();
    let proj_a = temp.path().join("rust_a");
    let proj_b = temp.path().join("rust_b");
    std::fs::create_dir_all(&proj_a).unwrap();
    std::fs::create_dir_all(&proj_b).unwrap();
    std::fs::write(proj_a.join("Cargo.toml"), "[package]\nname=\"a\"\n").unwrap();
    std::fs::write(proj_b.join("Cargo.toml"), "[package]\nname=\"b\"\n").unwrap();

    let other_dir = temp.path().join("plain_dir");
    std::fs::create_dir_all(&other_dir).unwrap();

    let cfg = EngineConfig {
        strict_dir: false,
        ..EngineConfig::default()
    };
    let mut engine = Engine::in_memory(cfg);
    let now = 1_750_000_000u64;
    engine.record_at(proj_a.to_str().unwrap(), "cargo clippy --all", now - 120, 0);
    for i in 0..2 {
        engine.record_at(other_dir.to_str().unwrap(), "cargo clean", now - 60 - i, 0);
    }

    let temp2 = tempfile::tempdir().unwrap();
    let isolated_rust = temp2.path().join("isolated/nested");
    std::fs::create_dir_all(&isolated_rust).unwrap();
    std::fs::write(
        temp2.path().join("isolated/Cargo.toml"),
        "[package]\nname=\"iso\"\n",
    )
    .unwrap();

    let res = engine.suggest_at(isolated_rust.to_str().unwrap(), "cargo ", now, 5);
    assert_eq!(res[0].command, "cargo clippy --all");
    assert_eq!(res[0].source, SuggestionSource::Stack);
}

#[test]
fn recent_search_stats_and_multi_instance_reload_tail() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");

    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };
    let mut writer = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    writer.record_at("/proj/one", "cargo test", 100, 0);
    writer.record_at("/proj/one", "git status", 200, 0);
    writer.record_at("/proj/two", "docker ps", 300, 0);

    let mut reader = Engine::open(db_path.clone(), cfg).unwrap();
    assert_eq!(reader.global_command_count(), 3);

    writer.record_with_prev("/proj/one", Some("git status"), "git diff", 0);
    let reloaded_n = reader.reload_tail().unwrap();
    assert_eq!(reloaded_n, 1);
    assert_eq!(reader.global_command_count(), 4);
    assert_eq!(reader.reload_tail().unwrap(), 0);

    let markov_res = reader.suggest_with_prev("/proj/one", Some("git status"), "git ", 5);
    assert!(markov_res.iter().any(|s| s.command == "git diff"));

    let rec = reader.recent("/proj/one", 5);
    assert_eq!(rec[0].command, "git diff");
    assert_eq!(rec[0].source, SuggestionSource::ExactDir);
    assert!(rec
        .iter()
        .any(|s| s.command == "docker ps" && s.source == SuggestionSource::Global));

    let dir_search = reader.search("/proj/one", "docker", SearchScope::Directory, 5);
    assert!(dir_search.is_empty());
    let global_search = reader.search("/proj/one", "docker", SearchScope::Global, 5);
    assert_eq!(global_search.len(), 1);
    assert_eq!(global_search[0].command, "docker ps");

    reader.compact().unwrap();
    let st = reader.stats();
    assert_eq!(st.unique_commands, 4);
    assert_eq!(st.total_directories, 2);
    assert!(st.wal_bytes > 0);
    assert!(st.snapshot_bytes.is_some());
}

#[test]
fn engine_import_zsh_and_fish_history() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let zsh_path = dir.path().join(".zsh_history");
    let fish_path = dir.path().join("fish_history");

    std::fs::write(&zsh_path, ": 1700000100:0;cargo build\n").unwrap();
    std::fs::write(&fish_path, "- cmd: cargo fmt\n  when: 1700000200\n").unwrap();

    let mut engine = Engine::open(db_path, EngineConfig::default()).unwrap();
    assert_eq!(engine.import_zsh_history(&zsh_path).unwrap(), 1);
    assert_eq!(engine.import_fish_history(&fish_path).unwrap(), 1);
    assert_eq!(engine.global_command_count(), 2);
}

#[test]
fn engine_compact_and_auto_compact_preserve_suggestions() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let snap_path = dir.path().join("snapshot.bin");

    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };
    let mut engine = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    let now = 1_750_000_000u64;

    engine.record_at("/proj/alpha", "cargo test --all", now - 120, 0);
    engine.record_at("/proj/alpha", "cargo clippy", now - 60, 0);
    engine.compact().unwrap();
    assert!(snap_path.exists());

    let long_arg = "x".repeat(220);
    for i in 0..1400u64 {
        engine.record_at(
            "/proj/alpha",
            &format!("echo {long_arg}_{i:04}"),
            now + i,
            0,
        );
    }

    let before = engine.suggest_at("/proj/alpha", "cargo ", now + 2000, 5);
    let reloaded = Engine::open(db_path, cfg).unwrap();
    let after = reloaded.suggest_at("/proj/alpha", "cargo ", now + 2000, 5);

    assert_eq!(
        engine.global_command_count(),
        reloaded.global_command_count()
    );
    assert_eq!(before.len(), after.len());
    for (a, b) in before.iter().zip(after.iter()) {
        assert_eq!(a.command, b.command);
        assert!((a.score - b.score).abs() < 1e-12);
        assert_eq!(a.count, b.count);
        assert_eq!(a.last_used, b.last_used);
        assert_eq!(a.source, b.source);
    }
}

#[test]
fn wal_replacement_purges_forgotten_secrets_on_reload_tail_and_record() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };

    let mut engine_a = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    engine_a.record_at("/proj", "cargo test", 100, 0);
    engine_a.record_at("/proj", "echo SUPER_SECRET_42", 200, 0);
    engine_a.record_at("/proj", "git status", 300, 0);

    let mut engine_c = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    engine_c.record_at("/proj", "ls -la", 400, 0);

    #[cfg(unix)]
    let old_ino = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&db_path).unwrap().ino()
    };

    let mut engine_b = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    let rep = engine_b
        .forget_matching("SUPER_SECRET_42", false, false)
        .unwrap();
    assert_eq!(rep.matched_events, 1);
    engine_b.compact().unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let new_ino = std::fs::metadata(&db_path).unwrap().ino();
        assert_ne!(old_ino, new_ino);
    }

    // Instance A reloads tail -> detects WAL replacement and purges secret from RAM
    let reloaded_count = engine_a.reload_tail().unwrap();
    assert_eq!(reloaded_count, 3);
    assert!(engine_a
        .search("/proj", "SUPER_SECRET_42", SearchScope::Global, 10)
        .is_empty());
    assert_eq!(engine_a.global_command_count(), 3);

    // Instance C (never called reload_tail, still holds old append_file + stale RAM)
    // records a new command and compacts -> must purge secret, write to new inode,
    // and never resurrect forgotten command in snapshot.bin.
    engine_c.record_at("/proj", "cargo clippy", 500, 0);
    engine_c.compact().unwrap();

    assert!(engine_c
        .search("/proj", "SUPER_SECRET_42", SearchScope::Global, 10)
        .is_empty());
    assert!(!engine_c
        .search("/proj", "cargo clippy", SearchScope::Global, 10)
        .is_empty());

    let wal_contents = std::fs::read_to_string(&db_path).unwrap();
    assert!(wal_contents.contains("cargo clippy"));
    assert!(!wal_contents.contains("SUPER_SECRET_42"));

    let reopened = Engine::open(db_path, cfg).unwrap();
    assert_eq!(reopened.global_command_count(), 4);
    assert!(reopened
        .search("/proj", "SUPER_SECRET_42", SearchScope::Global, 10)
        .is_empty());
    assert!(!reopened
        .search("/proj", "cargo clippy", SearchScope::Global, 10)
        .is_empty());
}

#[test]
fn try_record_returns_ok_and_propagates_io_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("events.jsonl");
    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };

    let mut engine = Engine::open(db_path.clone(), cfg.clone()).unwrap();
    engine.try_record("/proj", "cargo check", 0).unwrap();
    // Filtered commands succeed cleanly without disk error
    engine.try_record("/proj", " hidden_space", 0).unwrap();
    engine
        .try_record("/proj", "export API_TOKEN=secret_val", 0)
        .unwrap();
    assert_eq!(engine.global_command_count(), 1);

    // Error on reload_from_storage when WAL path is replaced with a directory
    std::fs::remove_file(&db_path).unwrap();
    std::fs::create_dir(&db_path).unwrap();
    assert!(engine.try_record("/proj", "cargo test", 0).is_err());
    assert_eq!(engine.global_command_count(), 1);

    // Error directly on storage.append when WAL path was initially absent and is a directory
    let dir2 = tempfile::tempdir().unwrap();
    let db_path2 = dir2.path().join("events.jsonl");
    let mut engine2 = Engine::open(db_path2.clone(), cfg).unwrap();
    std::fs::create_dir(&db_path2).unwrap();
    assert!(engine2.try_record("/proj", "cargo test", 0).is_err());
    assert_eq!(engine2.global_command_count(), 0);
}

#[test]
fn search_ascii_fast_path_and_unicode_fallback() {
    let cfg = EngineConfig {
        validate_cd_paths: false,
        ..Default::default()
    };
    let mut engine = Engine::in_memory(cfg);
    engine.record_at("/proj", "Cargo Test --Workspace", 100, 0);
    engine.record_at("/proj", "cargo clippy --all-targets", 200, 0);
    engine.record_at("/proj", "echo Olá_Mundo", 300, 0);

    // Exact ASCII case-insensitive substring beats multi-token scatter (lowercase query = insensitive)
    let ascii_res = engine.search("/proj", "cargo test", SearchScope::Global, 5);
    assert_eq!(ascii_res.len(), 1);
    assert_eq!(ascii_res[0].command, "Cargo Test --Workspace");

    let multi_tok = engine.search("/proj", "cargo all", SearchScope::Global, 5);
    assert_eq!(multi_tok.len(), 1);
    assert_eq!(multi_tok[0].command, "cargo clippy --all-targets");

    // Smart-case: qualquer maiúscula torna a busca sensível a caixa
    assert_eq!(
        engine
            .search("/proj", "Cargo Test", SearchScope::Global, 5)
            .len(),
        1
    );
    assert!(engine
        .search("/proj", "cargo tesT", SearchScope::Global, 5)
        .is_empty());

    // Non-ASCII fallback works case-insensitively for lowercase queries
    let unicode_res = engine.search("/proj", "olá", SearchScope::Global, 5);
    assert_eq!(unicode_res.len(), 1);
    assert_eq!(unicode_res[0].command, "echo Olá_Mundo");
}

#[test]
fn min_command_len_counts_chars_not_bytes() {
    let cfg = EngineConfig {
        min_command_len: 4,
        ..Default::default()
    };
    let mut engine = Engine::in_memory(cfg);
    // 3 caracteres / 6 bytes -> não deve registrar
    engine.record_at("/proj", "çáø", 100, 0);
    assert_eq!(engine.stats().unique_commands, 0);
    // 4 caracteres / 8 bytes -> deve registrar
    engine.record_at("/proj", "çáøœ", 101, 0);
    assert_eq!(engine.stats().unique_commands, 1);
}

#[test]
fn ignorespace_prev_cmd_is_not_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = EngineConfig {
        min_command_len: 2,
        scrub_secrets: true,
        ..Default::default()
    };
    let wal_path = dir.path().join("events.jsonl");
    let mut engine = Engine::open(wal_path.clone(), cfg).unwrap();
    engine.record_with_prev("/proj", Some(" hidden_secret_cmd"), "ls -la", 0);
    let wal = std::fs::read_to_string(&wal_path).unwrap();
    assert!(!wal.contains("hidden_secret_cmd"));
    assert!(wal.contains("ls -la"));
}

#[test]
fn reload_tail_applies_the_same_filters_as_record() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let cfg = EngineConfig {
        min_command_len: 2,
        scrub_secrets: true,
        ..Default::default()
    };
    let wal_path = dir.path().join("events.jsonl");
    let mut engine = Engine::open(wal_path.clone(), cfg).unwrap();
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&wal_path)
            .unwrap();
        writeln!(f, r#"{{"ts":1,"pwd":"/p","cmd":"x","exit":0}}"#).unwrap();
        writeln!(f, r#"{{"ts":2,"pwd":"/p","cmd":" hidden_cmd","exit":0}}"#).unwrap();
        writeln!(
            f,
            r#"{{"ts":3,"pwd":"/p","cmd":"export API_SECRET=topsecret","exit":0}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"ts":4,"pwd":"/p","cmd":"cargo check","exit":0,"prev":" hidden_prev"}}"#
        )
        .unwrap();
    }
    engine.reload_tail().unwrap();
    assert_eq!(engine.stats().unique_commands, 1);
    let found = engine.search("/p", "cargo check", SearchScope::Global, 5);
    assert_eq!(found.len(), 1);
    assert!(engine
        .search("/p", "hidden_cmd", SearchScope::Global, 5)
        .is_empty());
    assert!(engine
        .search("/p", "hidden_prev", SearchScope::Global, 5)
        .is_empty());
    assert!(engine
        .search("/p", "topsecret", SearchScope::Global, 5)
        .is_empty());
}

#[test]
fn normalize_pwd_resolves_parent_dir_and_empty() {
    let mut buf = String::new();
    assert_eq!(crate::dir_tree::canonical_pwd("", &mut buf), "");
    assert_eq!(
        crate::dir_tree::canonical_pwd("/a/b/../c", &mut buf),
        "/a/c"
    );
    assert_eq!(
        crate::dir_tree::canonical_pwd("/proj/./a//", &mut buf),
        "/proj/a"
    );
    assert_eq!(crate::dir_tree::canonical_pwd("/a/../../b", &mut buf), "/b");
}

#[test]
fn markov_dir_transitions_share_canonical_pwd() {
    let cfg = EngineConfig {
        strict_dir: true,
        ..Default::default()
    };
    let mut engine = Engine::in_memory(cfg);
    engine.record_with_prev("/proj/a/", Some("git add ."), "git commit -m ok", 0);
    engine.record_with_prev("/proj/./a//", Some("git add ."), "git status", 0);

    let res = engine.suggest_at_with_prev("/proj/a", Some("git add ."), "g", unix_now(), 10);
    assert!(res.iter().any(|s| s.command == "git commit -m ok"));
    assert!(res.iter().any(|s| s.command == "git status"));
}

#[test]
fn recent_and_search_top_k_limit_and_tie_order() {
    let mut engine = Engine::in_memory(EngineConfig::default());
    for i in 0..200u64 {
        engine.record_at("/proj", &format!("echo cmd_{i:03}"), 1_000 + i, 0);
    }

    let rec = engine.recent("/proj", 4);
    assert_eq!(rec.len(), 4);
    assert_eq!(rec[0].command, "echo cmd_199");
    assert_eq!(rec[3].command, "echo cmd_196");

    let srch = engine.search("/proj", "echo cmd_", SearchScope::Global, 5);
    assert_eq!(srch.len(), 5);
    assert_eq!(srch[0].command, "echo cmd_199");

    let all = engine.search("/proj", "echo cmd_", SearchScope::Global, 250);
    assert_eq!(all.len(), 200);
}

use gesh_engine::config::EngineConfig;
use gesh_engine::Engine;
use std::fs::{self, File};
use std::hint::black_box;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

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

struct Dataset {
    _tempdir: tempfile::TempDir,
    db_path: PathBuf,
    pwd: String,
    now_secs: u64,
    events_count: usize,
    unique_cmds: usize,
    dirs_count: usize,
}

fn build_synthetic_dataset() -> Dataset {
    let tempdir = tempfile::tempdir().expect("create tempdir");
    let root = tempdir.path();

    // 100 directories organized as 10 groups x 10 projects so pwd has parent + 9 siblings.
    let mut dirs = Vec::with_capacity(100);
    for g in 0..10 {
        for p in 0..10 {
            let dir = root.join(format!("ws/group_{g}/proj_{p}"));
            dirs.push(dir.to_string_lossy().into_owned());
        }
    }
    let pwd_path = PathBuf::from(&dirs[0]);
    fs::create_dir_all(&pwd_path).expect("create pwd");

    // Create 15 valid subdirectories inside $PWD so some `cd` commands pass validation,
    // while most of the 500 `cd` entries point to non-existent directories.
    let valid_cd_count = 15usize;
    for i in 0..valid_cd_count {
        fs::create_dir_all(pwd_path.join(format!("valid_dir_{i:02}")))
            .expect("create valid subdir");
    }

    // Build ~8,000 unique commands across categories:
    // - 500 `cd ` commands (15 valid in $PWD, 485 non-existent)
    // - 1,500 `cargo ` commands
    // - 1,500 other `c*` commands (`cat`, `cp`, `curl`, `cmake`, `chmod`)
    // - 4,500 non-`c` commands (`git`, `rg`, `python`, `docker`, `make`)
    let mut cmds: Vec<String> = Vec::with_capacity(8000);

    for i in 0..valid_cd_count {
        cmds.push(format!("cd valid_dir_{i:02}"));
    }
    for i in valid_cd_count..500 {
        cmds.push(format!("cd missing_dir_{i:03}/sub/target"));
    }

    let cargo_subs = ["build", "test", "check", "clippy", "run"];
    for i in 0..1500 {
        let sub = cargo_subs[i % cargo_subs.len()];
        cmds.push(format!(
            "cargo {sub} -p pkg_{:03} --features feat_{}",
            i % 200,
            i % 15
        ));
    }

    let c_verbs = ["cat", "cp", "curl", "cmake", "chmod"];
    for i in 0..1500 {
        let verb = c_verbs[i % c_verbs.len()];
        cmds.push(format!("{verb} --opt-{} path/file_{i:04}.txt", i % 20));
    }

    let other_verbs = ["git", "rg", "python3", "docker", "make"];
    for i in 0..4500 {
        let verb = other_verbs[i % other_verbs.len()];
        cmds.push(format!("{verb} action_{} item_{i:04}", i % 50));
    }

    let unique_cmds = cmds.len(); // 8000
    let dirs_count = dirs.len(); // 100
    let total_events = 50_000usize;
    let now_secs = 1_750_000_000u64;

    let db_path = root.join("events.jsonl");
    let file = File::create(&db_path).expect("create events.jsonl");
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut rng = Rng::new(0xDEAD_BEEF_CAFE_BABEu64);

    // Emit each unique command at least once (first 8,000 events)
    for (idx, cmd) in cmds.iter().enumerate() {
        let dir_idx = if idx < valid_cd_count {
            // Valid `cd` targets executed in $PWD
            0
        } else if idx < 500 {
            // Remaining `cd` commands spread across nearby & other directories
            if idx % 5 == 0 {
                0
            } else {
                (idx % (dirs_count - 1)) + 1
            }
        } else {
            idx % dirs_count
        };
        let ts = now_secs - ((total_events - idx) as u64) * 10;
        let exit = if idx % 17 == 0 { 1 } else { 0 };
        write_event(&mut writer, ts, &dirs[dir_idx], cmd, exit);
    }

    // Boost valid `cd` commands and representative `cargo` / `c` commands in $PWD
    // and emit remaining 42,000 events with skewed frequency distribution.
    for ev_idx in unique_cmds..total_events {
        let r = rng.next_u64();
        let cmd_idx = if ev_idx < unique_cmds + 400 {
            // Make valid_dir_00..14 frequent in $PWD so valid `cd` suggestions exist near the top
            ev_idx % valid_cd_count
        } else if r % 10 < 3 {
            // Hot subset (top 200 commands)
            rng.gen_range(200)
        } else if r % 10 < 6 {
            // Warm subset (including cargo & c commands)
            500 + rng.gen_range(2000)
        } else {
            rng.gen_range(unique_cmds)
        };

        let dir_idx = if cmd_idx < valid_cd_count && ev_idx < unique_cmds + 400 {
            0
        } else if rng.gen_range(10) < 2 {
            // 20% in $PWD or its group
            rng.gen_range(10)
        } else {
            rng.gen_range(dirs_count)
        };

        let age = rng.gen_range(30 * 86_400) as u64;
        let ts = now_secs.saturating_sub(age);
        let exit = if rng.gen_range(20) == 0 { 1 } else { 0 };
        write_event(&mut writer, ts, &dirs[dir_idx], &cmds[cmd_idx], exit);
    }

    writer.flush().expect("flush events.jsonl");

    Dataset {
        _tempdir: tempdir,
        db_path,
        pwd: dirs[0].clone(),
        now_secs,
        events_count: total_events,
        unique_cmds,
        dirs_count,
    }
}

fn write_event(writer: &mut impl Write, ts: u64, pwd: &str, cmd: &str, exit: i32) {
    // Commands and synthetic paths contain no quotes or backslashes.
    writeln!(
        writer,
        "{{\"ts\":{ts},\"pwd\":\"{pwd}\",\"cmd\":\"{cmd}\",\"exit\":{exit}}}"
    )
    .expect("write jsonl line");
}

fn report_stats(name: &str, mut samples: Vec<Duration>, extra: &str) {
    samples.sort_unstable();
    let n = samples.len();
    let total: Duration = samples.iter().sum();
    let mean = total / (n as u32);
    let min = samples[0];
    let p50 = samples[n / 2];
    let p95 = samples[((n * 95) / 100).min(n - 1)];
    let max = samples[n - 1];
    println!(
        "{name:<18} n={n:<4} min={:>9.3}ms  p50={:>9.3}ms  mean={:>9.3}ms  p95={:>9.3}ms  max={:>9.3}ms  {extra}",
        min.as_secs_f64() * 1000.0,
        p50.as_secs_f64() * 1000.0,
        mean.as_secs_f64() * 1000.0,
        p95.as_secs_f64() * 1000.0,
        max.as_secs_f64() * 1000.0,
    );
}

fn bench_suggest(
    engine: &Engine,
    pwd: &str,
    prefix: &str,
    now_secs: u64,
    iters: usize,
    name: &str,
) {
    // Warmup
    for _ in 0..10 {
        black_box(engine.suggest_at(pwd, prefix, now_secs, 10));
    }
    let mut samples = Vec::with_capacity(iters);
    let mut last_count = 0;
    for _ in 0..iters {
        let t0 = Instant::now();
        let res = engine.suggest_at(black_box(pwd), black_box(prefix), now_secs, 10);
        let dt = t0.elapsed();
        last_count = res.len();
        black_box(res);
        samples.push(dt);
    }
    report_stats(name, samples, &format!("(results={last_count})"));
}

fn main() {
    let ds = build_synthetic_dataset();
    println!(
        "Dataset: {} events, {} unique commands, {} directories",
        ds.events_count, ds.unique_cmds, ds.dirs_count
    );

    // (d) startup_load: loading 50,000 JSONL events from disk via Engine::open
    let _ =
        black_box(Engine::open(ds.db_path.clone(), EngineConfig::default()).expect("warmup open"));
    let load_iters = 5;
    let mut load_samples = Vec::with_capacity(load_iters);
    let mut engine_opt = None;
    for _ in 0..load_iters {
        let t0 = Instant::now();
        let eng = Engine::open(ds.db_path.clone(), EngineConfig::default()).expect("Engine::open");
        let dt = t0.elapsed();
        black_box(eng.global_command_count());
        load_samples.push(dt);
        engine_opt = Some(eng);
    }
    let mut engine = engine_opt.unwrap();
    let global_cnt = engine.global_command_count();

    bench_suggest(&engine, &ds.pwd, "c", ds.now_secs, 200, "suggest_1char");
    bench_suggest(&engine, &ds.pwd, "cd ", ds.now_secs, 200, "suggest_cd_many");
    bench_suggest(
        &engine,
        &ds.pwd,
        "cargo ",
        ds.now_secs,
        200,
        "suggest_typical",
    );
    report_stats(
        "startup_load",
        load_samples,
        &format!("(global={global_cnt})"),
    );

    // (e) startup_load_snapshot: loading 50,000 events consolidated into snapshot.bin
    engine.compact().expect("compact snapshot");
    let _ = black_box(
        Engine::open(ds.db_path.clone(), EngineConfig::default()).expect("warmup snap open"),
    );
    let snap_iters = 20;
    let mut snap_samples = Vec::with_capacity(snap_iters);
    let mut snap_global = 0;
    for _ in 0..snap_iters {
        let t0 = Instant::now();
        let eng = Engine::open(ds.db_path.clone(), EngineConfig::default())
            .expect("Engine::open snapshot");
        let dt = t0.elapsed();
        snap_global = eng.global_command_count();
        black_box(snap_global);
        snap_samples.push(dt);
    }
    report_stats(
        "startup_load_snap",
        snap_samples,
        &format!("(global={snap_global})"),
    );

    // (f) suggest_fuzzy: fallback token search across 7,100 unique commands
    let cross_dir_engine = Engine::open(
        ds.db_path.clone(),
        EngineConfig {
            strict_dir: false,
            ..EngineConfig::default()
        },
    )
    .expect("open cross_dir_engine");
    bench_suggest(
        &cross_dir_engine,
        &ds.pwd,
        "cargo pkg_042",
        ds.now_secs,
        100,
        "suggest_fuzzy",
    );

    // (g) suggest_markov: transition-aware suggestion with prev_cmd
    for i in 0..50u64 {
        engine.record_at_with_prev(
            &ds.pwd,
            Some("git add ."),
            &format!("git commit -m msg_{i}"),
            ds.now_secs - i,
            0,
        );
    }
    for _ in 0..10 {
        black_box(engine.suggest_at_with_prev(&ds.pwd, Some("git add ."), "git ", ds.now_secs, 10));
    }
    let mut markov_samples = Vec::with_capacity(200);
    let mut markov_cnt = 0;
    for _ in 0..200 {
        let t0 = Instant::now();
        let res = engine.suggest_at_with_prev(
            black_box(&ds.pwd),
            black_box(Some("git add .")),
            black_box("git "),
            ds.now_secs,
            10,
        );
        let dt = t0.elapsed();
        markov_cnt = res.len();
        black_box(res);
        markov_samples.push(dt);
    }
    report_stats(
        "suggest_markov",
        markov_samples,
        &format!("(results={markov_cnt})"),
    );

    // (h) suggest_stack: unseen project directory inheriting stack trie via Cargo.toml
    let mut stack_engine = Engine::open(
        ds.db_path.clone(),
        EngineConfig {
            strict_dir: false,
            ..EngineConfig::default()
        },
    )
    .expect("open stack_engine");
    let rust_a = ds._tempdir.path().join("stack_rust_a");
    let rust_unseen = ds._tempdir.path().join("stack_rust_unseen");
    fs::create_dir_all(&rust_a).expect("create rust_a");
    fs::create_dir_all(&rust_unseen).expect("create rust_unseen");
    fs::write(rust_a.join("Cargo.toml"), "[package]\nname=\"a\"\n").expect("write Cargo.toml");
    fs::write(rust_unseen.join("Cargo.toml"), "[package]\nname=\"b\"\n").expect("write Cargo.toml");
    let rust_a_str = rust_a.to_string_lossy().into_owned();
    let rust_unseen_str = rust_unseen.to_string_lossy().into_owned();
    for i in 0..20u64 {
        stack_engine.record_at(
            &rust_a_str,
            &format!("cargo nextest run -p crate_{i}"),
            ds.now_secs - i,
            0,
        );
    }
    bench_suggest(
        &stack_engine,
        &rust_unseen_str,
        "cargo ",
        ds.now_secs,
        200,
        "suggest_stack",
    );

    // (i) reload_tail: incremental WAL tail sync across two Engine instances (10 new events/iter)
    let tail_db = ds._tempdir.path().join("tail_bench.jsonl");
    let mut writer = Engine::open(tail_db.clone(), EngineConfig::default()).expect("open writer");
    writer.record_at(&ds.pwd, "cargo check", ds.now_secs, 0);
    let mut reader = Engine::open(tail_db, EngineConfig::default()).expect("open reader");
    let tail_iters = 50;
    let mut tail_samples = Vec::with_capacity(tail_iters);
    let mut total_reloaded = 0usize;
    for iter in 0..tail_iters {
        for j in 0..10 {
            writer.record_at_with_prev(
                &ds.pwd,
                Some("cargo check"),
                &format!("cargo test -p mod_{iter}_{j}"),
                ds.now_secs + ((iter * 10 + j) as u64),
                0,
            );
        }
        let t0 = Instant::now();
        let n = reader.reload_tail().expect("reload_tail");
        let dt = t0.elapsed();
        total_reloaded += n;
        black_box(n);
        tail_samples.push(dt);
    }
    report_stats(
        "reload_tail",
        tail_samples,
        &format!("(reloaded={total_reloaded})"),
    );

    let snap_bytes = fs::metadata(ds.db_path.with_file_name("snapshot.bin"))
        .map(|m| m.len())
        .unwrap_or(0);
    let (vm_rss, vm_hwm) = read_proc_mem_status();
    println!(
        "snapshot_v3_bytes={snap_bytes}  VmRSS={}  VmHWM={}",
        vm_rss.as_deref().unwrap_or("n/a"),
        vm_hwm.as_deref().unwrap_or("n/a")
    );
}

fn read_proc_mem_status() -> (Option<String>, Option<String>) {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return (None, None);
    };
    let mut rss = None;
    let mut hwm = None;
    for line in status.lines() {
        if let Some(val) = line.strip_prefix("VmRSS:") {
            rss = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("VmHWM:") {
            hwm = Some(val.trim().to_string());
        }
    }
    (rss, hwm)
}

pub mod config;
pub mod dir_tree;
pub mod interner;
pub mod radix;
pub mod score;
pub mod storage;

use config::EngineConfig;
use dir_tree::DirTree;
use interner::CmdId;
use radix::{CommandStats, RadixNode, RadixTrie};
use score::{compute_score, compute_upper_bound, is_valid_cd_for_pwd_with_home};
use serde::{Deserialize, Serialize};
use std::collections::{BinaryHeap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use storage::{HistoryEvent, Storage};

/// Origem da sugestão para inspeção/UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionSource {
    ExactDir,
    NearbyDir,
    Global,
}

#[inline]
fn source_rank(source: SuggestionSource) -> u8 {
    match source {
        SuggestionSource::ExactDir => 2,
        SuggestionSource::NearbyDir => 1,
        SuggestionSource::Global => 0,
    }
}

/// Uma sugestão ranqueada retornada pelo motor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suggestion {
    pub command: String,
    pub score: f64,
    pub count: u32,
    pub last_used: u64,
    pub source: SuggestionSource,
}

#[derive(Clone, Copy)]
enum HeapKind<'a> {
    Subtree(&'a RadixNode),
    Terminal {
        id: CmdId,
        stats: CommandStats,
        cmd: &'a str,
    },
}

#[derive(Clone, Copy)]
struct HeapEntry<'a> {
    score: f64,
    last_used: u64,
    count: u32,
    context_weight: f64,
    source: SuggestionSource,
    kind: HeapKind<'a>,
}

impl PartialEq for HeapEntry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for HeapEntry<'_> {}

impl PartialOrd for HeapEntry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| self.last_used.cmp(&other.last_used))
            .then_with(|| self.count.cmp(&other.count))
            .then_with(|| {
                // Subtrees expand before Terminal entries on exact ties so all tied
                // commands enter the heap before the first tied Terminal is popped.
                let self_is_subtree = matches!(self.kind, HeapKind::Subtree(_));
                let other_is_subtree = matches!(other.kind, HeapKind::Subtree(_));
                self_is_subtree.cmp(&other_is_subtree)
            })
            .then_with(|| match (&self.kind, &other.kind) {
                (HeapKind::Terminal { cmd: a, .. }, HeapKind::Terminal { cmd: b, .. }) => b.cmp(a),
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| source_rank(self.source).cmp(&source_rank(other.source)))
            .then_with(|| match (&self.kind, &other.kind) {
                (HeapKind::Subtree(a), HeapKind::Subtree(b)) => {
                    (*a as *const RadixNode as usize).cmp(&(*b as *const RadixNode as usize))
                }
                _ => std::cmp::Ordering::Equal,
            })
    }
}

/// Motor principal de sugestões em árvore (DirTree + RadixTrie + Frecency).
pub struct Engine {
    tree: DirTree,
    config: EngineConfig,
    storage: Option<Storage>,
    home_dir: Option<PathBuf>,
}

impl Engine {
    /// Cria um motor em memória (sem persistência em disco — útil para testes).
    pub fn in_memory(config: EngineConfig) -> Self {
        Self {
            tree: DirTree::new(),
            config,
            storage: None,
            home_dir: detect_home_dir(),
        }
    }

    /// Abre ou cria o motor conectado a um arquivo JSONL em disco.
    pub fn open(db_path: PathBuf, config: EngineConfig) -> std::io::Result<Self> {
        let mut storage = Storage::new(db_path);
        let mut tree = DirTree::new();
        storage.load_into(&mut tree)?;
        Ok(Self {
            tree,
            config,
            storage: Some(storage),
            home_dir: detect_home_dir(),
        })
    }

    /// Abre usando os caminhos padrão (`~/.local/share/ble-rs/events.jsonl` e `~/.config/ble-rs/config.toml`).
    pub fn open_default() -> std::io::Result<Self> {
        let config_path = default_config_path();
        let config = EngineConfig::load_or_default(&config_path);
        let db_path = Storage::default_path();
        Self::open(db_path, config)
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn global_command_count(&self) -> usize {
        self.tree.global_len()
    }

    /// Registra um comando executado em `pwd` (atualiza a árvore em memória e persiste em disco).
    pub fn record(&mut self, pwd: &str, cmd: &str, exit_code: i32) {
        let now = unix_now();
        self.record_at(pwd, cmd, now, exit_code);
    }

    /// Registra com timestamp explícito (útil para testes determinísticos).
    pub fn record_at(&mut self, pwd: &str, cmd: &str, ts: u64, exit_code: i32) {
        let trimmed = cmd.trim();
        if trimmed.len() < self.config.min_command_len {
            return;
        }
        // Comandos iniciados com espaço (convenção `ignorespace` do Bash) não são gravados
        if cmd.starts_with(' ') {
            return;
        }

        self.tree.record(pwd, trimmed, ts, exit_code);

        if let Some(storage) = &mut self.storage {
            let ev = HistoryEvent {
                ts,
                pwd: pwd.to_string(),
                cmd: trimmed.to_string(),
                exit: exit_code,
            };
            if storage.append(&ev).is_ok() {
                let _ = storage.maybe_auto_compact(&self.tree);
            }
        }
    }

    /// Compacta o estado atual em disco gravando um snapshot binário (`snapshot.bin`).
    pub fn compact(&mut self) -> std::io::Result<()> {
        if let Some(storage) = &mut self.storage {
            storage.compact(&self.tree)
        } else {
            Ok(())
        }
    }

    /// Retorna apenas o comando mais bem ranqueado para `(pwd, prefix)`.
    pub fn suggest_top(&self, pwd: &str, prefix: &str) -> Option<String> {
        self.suggest_at(pwd, prefix, unix_now(), 1)
            .into_iter()
            .next()
            .map(|s| s.command)
    }

    /// Retorna até `max_results` sugestões ordenadas por frecency para `(pwd, prefix)`.
    pub fn suggest(&self, pwd: &str, prefix: &str, max_results: usize) -> Vec<Suggestion> {
        self.suggest_at(pwd, prefix, unix_now(), max_results)
    }

    /// Versão determinística de `suggest` com timestamp explícito.
    pub fn suggest_at(
        &self,
        pwd: &str,
        prefix: &str,
        now_secs: u64,
        max_results: usize,
    ) -> Vec<Suggestion> {
        self.suggest_at_with_validator(
            pwd,
            prefix,
            now_secs,
            max_results,
            is_valid_cd_for_pwd_with_home,
        )
    }

    fn suggest_at_with_validator<F>(
        &self,
        pwd: &str,
        prefix: &str,
        now_secs: u64,
        max_results: usize,
        mut validate_cd: F,
    ) -> Vec<Suggestion>
    where
        F: FnMut(&str, &str, Option<&Path>) -> bool,
    {
        if prefix.is_empty() || max_results == 0 {
            return Vec::new();
        }

        let interner = self.tree.interner();
        let ctx = self.tree.resolve_context(pwd);
        let mut heap: BinaryHeap<HeapEntry<'_>> = BinaryHeap::new();

        if let Some(exact) = ctx.exact() {
            self.push_prefix_root(
                &mut heap,
                exact,
                prefix,
                self.config.weight_exact_dir,
                SuggestionSource::ExactDir,
                now_secs,
            );
        }
        if let Some(parent) = ctx.parent() {
            self.push_prefix_root(
                &mut heap,
                parent,
                prefix,
                self.config.weight_nearby_dir,
                SuggestionSource::NearbyDir,
                now_secs,
            );
        }
        ctx.for_each_sibling(|sibling| {
            self.push_prefix_root(
                &mut heap,
                sibling,
                prefix,
                self.config.weight_nearby_dir,
                SuggestionSource::NearbyDir,
                now_secs,
            );
        });
        self.push_prefix_root(
            &mut heap,
            self.tree.global_trie(),
            prefix,
            self.config.weight_global,
            SuggestionSource::Global,
            now_secs,
        );

        let mut seen: HashSet<CmdId> = HashSet::with_capacity(max_results.saturating_mul(2));
        let mut results: Vec<Suggestion> = Vec::with_capacity(max_results);

        while let Some(item) = heap.pop() {
            match item.kind {
                HeapKind::Subtree(node) => {
                    if let Some((id, stats)) = node.entry() {
                        if !seen.contains(&id) {
                            let cmd = interner.get(id);
                            if cmd != prefix {
                                let score = compute_score(
                                    &stats,
                                    item.context_weight,
                                    now_secs,
                                    &self.config,
                                );
                                heap.push(HeapEntry {
                                    score,
                                    last_used: stats.last_used,
                                    count: stats.count,
                                    context_weight: item.context_weight,
                                    source: item.source,
                                    kind: HeapKind::Terminal { id, stats, cmd },
                                });
                            }
                        }
                    }
                    for child in node.children() {
                        let ub = compute_upper_bound(
                            child.subtree_max_count(),
                            child.subtree_max_last_used(),
                            item.context_weight,
                            now_secs,
                            &self.config,
                        );
                        heap.push(HeapEntry {
                            score: ub,
                            last_used: child.subtree_max_last_used(),
                            count: child.subtree_max_count(),
                            context_weight: item.context_weight,
                            source: item.source,
                            kind: HeapKind::Subtree(child),
                        });
                    }
                }
                HeapKind::Terminal { id, stats, cmd } => {
                    if !seen.insert(id) {
                        continue;
                    }
                    if self.config.validate_cd_paths
                        && !validate_cd(cmd, pwd, self.home_dir.as_deref())
                    {
                        continue;
                    }
                    results.push(Suggestion {
                        command: cmd.to_string(),
                        score: item.score,
                        count: stats.count,
                        last_used: stats.last_used,
                        source: item.source,
                    });
                    if results.len() == max_results {
                        break;
                    }
                }
            }
        }

        results
    }

    fn push_prefix_root<'a>(
        &self,
        heap: &mut BinaryHeap<HeapEntry<'a>>,
        trie: &'a RadixTrie,
        prefix: &str,
        weight: f64,
        source: SuggestionSource,
        now_secs: u64,
    ) {
        if let Some(root) = trie.find_prefix_root(prefix) {
            if root.entry().is_none() && root.children().is_empty() {
                return;
            }
            let ub = compute_upper_bound(
                root.subtree_max_count(),
                root.subtree_max_last_used(),
                weight,
                now_secs,
                &self.config,
            );
            heap.push(HeapEntry {
                score: ub,
                last_used: root.subtree_max_last_used(),
                count: root.subtree_max_count(),
                context_weight: weight,
                source,
                kind: HeapKind::Subtree(root),
            });
        }
    }

    /// Importa um `~/.bash_history` para o armazenamento e recarrega na árvore.
    pub fn import_bash_history(&mut self, bash_history: &Path) -> std::io::Result<usize> {
        let now = unix_now();
        if let Some(storage) = &mut self.storage {
            let n = storage.import_bash_history(bash_history, now)?;
            self.tree = DirTree::new();
            storage.load_into(&mut self.tree)?;
            Ok(n)
        } else {
            Ok(0)
        }
    }
}

fn detect_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("ble-rs").join("config.toml");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("ble-rs")
        .join("config.toml")
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let layers = [
            (
                engine.tree.query_exact(pwd, prefix),
                engine.config.weight_exact_dir,
                SuggestionSource::ExactDir,
            ),
            (
                engine.tree.query_nearby(pwd, prefix),
                engine.config.weight_nearby_dir,
                SuggestionSource::NearbyDir,
            ),
            (
                engine.tree.query_global(prefix),
                engine.config.weight_global,
                SuggestionSource::Global,
            ),
        ];

        for (entries, weight, source) in layers {
            for (cmd, stats) in entries {
                if cmd == prefix {
                    continue;
                }
                if engine.config.validate_cd_paths
                    && !is_valid_cd_for_pwd_with_home(&cmd, pwd, engine.home_dir.as_deref())
                {
                    continue;
                }

                let score = compute_score(&stats, weight, now_secs, &engine.config);
                let cand_key = (
                    score,
                    stats.last_used,
                    stats.count,
                    source_rank(source),
                );
                best.entry(cmd.clone())
                    .and_modify(|existing| {
                        let exist_key = (
                            existing.score,
                            existing.last_used,
                            existing.count,
                            source_rank(existing.source),
                        );
                        let better = cand_key.0.total_cmp(&exist_key.0)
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

        // Usuário entra todo dia no projeto a partir de ~
        for day in 1..=20 {
            engine.record_at(
                home,
                "cd Documentos/Projetos/algumProjeto",
                now - day * 86_400,
                0,
            );
        }
        // Ontem deu um cd avulso para tmp_avulso
        engine.record_at(home, "cd tmp_avulso", now - 3_600, 0);
        // Dentro de outro diretório deu um `cd src` (não existe em ~)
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
        // Valid subdirs inside dirs[0] for `cd` validation tests
        for i in 0..12 {
            std::fs::create_dir_all(dirs[0].join(format!("sub_{i:02}"))).unwrap();
        }
        std::fs::create_dir_all(dirs[0].join("ação")).unwrap();

        let mut rng = TestRng(0x1234_5678_9ABC_DEF0);
        let now = 1_750_000_000u64;

        // Build 2,000 pseudo-random commands including UTF-8, `cd`, and intentional score ties.
        let mut cmds = Vec::with_capacity(2000);
        for i in 0..12 {
            cmds.push(format!("cd sub_{i:02}"));
        }
        cmds.push("cd ação".to_string());
        cmds.push("cd ação_missing".to_string());
        for i in 0..186 {
            cmds.push(format!("cd missing_{i:03}"));
        }
        for i in 0..100 {
            cmds.push(format!("echo olá_mundo_{i:03}"));
            cmds.push(format!("echo olé_teste_{i:03}"));
        }
        for i in 0..100 {
            // Deliberate tie candidates (same prefix, recorded at same timestamp & count later)
            cmds.push(format!("tie_cmd_{i:03}"));
        }
        let verbs = ["cargo", "git", "python3", "cat", "rg", "docker"];
        while cmds.len() < 2000 {
            let idx = cmds.len();
            let v = verbs[idx % verbs.len()];
            cmds.push(format!("{v} op_{} arg_{idx:04}", idx % 17));
        }

        let configs = [
            EngineConfig::default(),
            EngineConfig {
                error_penalty: 2.5,
                validate_cd_paths: true,
                ..EngineConfig::default()
            },
            EngineConfig {
                validate_cd_paths: false,
                ..EngineConfig::default()
            },
        ];

        for (cfg_idx, cfg) in configs.into_iter().enumerate() {
            let mut engine = Engine::in_memory(cfg);

            // Seed all 2,000 commands across the 20 directories.
            for (idx, cmd) in cmds.iter().enumerate() {
                let d_idx = if cmd.starts_with("tie_cmd_") {
                    0
                } else {
                    rng.gen_range(dirs.len())
                };
                let ts = if cmd.starts_with("tie_cmd_") {
                    // Exact identical timestamp, count=1, exit=0 -> forces score ties!
                    now - 1000
                } else if idx % 29 == 0 {
                    // Slight future timestamp (clock skew)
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

            // Extra repetitions for skewed counts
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
        let mut engine = Engine::in_memory(EngineConfig::default());
        let now = 1_750_000_000u64;

        // 20 valid directories with higher frequency
        for i in 0..20 {
            let name = format!("valid_{i:02}");
            std::fs::create_dir(dir.path().join(&name)).unwrap();
            for rep in 0..10 {
                engine.record_at(pwd, &format!("cd {name}"), now - rep * 60, 0);
            }
        }
        // 3 top-ranked invalid directories (should be checked & skipped) + 477 low-ranked invalid ones
        for i in 0..3 {
            for rep in 0..15 {
                engine.record_at(pwd, &format!("cd top_missing_{i:02}"), now - rep * 30, 0);
            }
        }
        for i in 0..477 {
            engine.record_at(pwd, &format!("cd low_missing_{i:03}"), now - 86_400, 0);
        }

        let mut checks = 0usize;
        let results = engine.suggest_at_with_validator(pwd, "cd ", now, 5, |cmd, p, home| {
            checks += 1;
            is_valid_cd_for_pwd_with_home(cmd, p, home)
        });

        assert_eq!(results.len(), 5);
        assert!(results.iter().all(|s| s.command.starts_with("cd valid_")));
        // 3 invalid top candidates + 5 valid candidates = 8 checks out of 500 `cd` entries.
        assert!(
            checks <= 10,
            "expected lazy cd validation to run <= 10 checks out of 500 entries, got {checks}"
        );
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

        // Appending past 256 KB via Engine::record_at triggers auto-compaction cleanly.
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

        assert_eq!(engine.global_command_count(), reloaded.global_command_count());
        assert_eq!(before.len(), after.len());
        for (a, b) in before.iter().zip(after.iter()) {
            assert_eq!(a.command, b.command);
            assert!((a.score - b.score).abs() < 1e-12);
            assert_eq!(a.count, b.count);
            assert_eq!(a.last_used, b.last_used);
            assert_eq!(a.source, b.source);
        }
    }
}

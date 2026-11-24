#![forbid(unsafe_code)]

pub mod config;
pub mod dir_tree;
pub mod fuzzy;
pub mod fxhash;
pub mod interner;
pub mod markov;
pub mod radix;
pub mod score;
pub mod scrub;
pub mod stack;
pub mod storage;

use config::EngineConfig;
use dir_tree::{DirContext, DirTree};
use fuzzy::FuzzyIndex;
use fxhash::{FxHashMap, FxHashSet};
use interner::CmdId;
use markov::MarkovTable;
use radix::{CommandStats, RadixNode, RadixTrie};
use score::{compute_score, compute_upper_bound, path_validity_factor};
use scrub::contains_secret;
use serde::{Deserialize, Serialize};
use stack::StackIndex;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::sync::{RwLock, RwLockReadGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use storage::{HistoryEvent, Storage};

pub use storage::{write_prepared_snapshot, PreparedSnapshot};

/// Origem da sugestão para inspeção/UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionSource {
    ExactDir,
    NearbyDir,
    Stack,
    Markov,
    Global,
    Fuzzy,
}

/// Escopo de busca interativa de histórico.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    Directory,
    Global,
}

/// Estatísticas consolidadas sobre o estado em memória e em disco do motor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStats {
    pub unique_commands: usize,
    pub total_directories: usize,
    pub top_directories: Vec<(String, usize)>,
    pub top_commands: Vec<(String, u32)>,
    pub wal_bytes: u64,
    pub snapshot_bytes: Option<u64>,
}

/// Relatório de remoção seletiva via [`Engine::forget_matching`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgetReport {
    pub matched_events: usize,
    pub matched_unique_commands: usize,
    pub sample_commands: Vec<String>,
}

/// Relatório de coleta de lixo / poda via [`Engine::gc`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcReport {
    pub before_events: usize,
    pub after_events: usize,
    pub removed_events: usize,
    pub before_bytes: u64,
    pub after_bytes: u64,
}

#[inline]
fn source_rank(source: SuggestionSource) -> u8 {
    match source {
        SuggestionSource::ExactDir => 5,
        SuggestionSource::Markov => 4,
        SuggestionSource::Stack => 3,
        SuggestionSource::NearbyDir => 2,
        SuggestionSource::Global => 1,
        SuggestionSource::Fuzzy => 0,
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
        validated: bool,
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
                (
                    HeapKind::Terminal { validated: a, .. },
                    HeapKind::Terminal { validated: b, .. },
                ) => a.cmp(b),
                (HeapKind::Subtree(a), HeapKind::Subtree(b)) => {
                    std::ptr::from_ref(*a)
                        .addr()
                        .cmp(&std::ptr::from_ref(*b).addr())
                }
                _ => std::cmp::Ordering::Equal,
            })
    }
}

/// Motor principal de sugestões em árvore (DirTree + RadixTrie + Stack + Markov + Fuzzy + Frecency).
pub struct Engine {
    tree: DirTree,
    markov: MarkovTable,
    fuzzy: RwLock<Option<FuzzyIndex>>,
    stack: RwLock<Option<StackIndex>>,
    config: EngineConfig,
    storage: Option<Storage>,
    home_dir: Option<PathBuf>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Engine>();
};

impl Engine {
    /// Cria um motor em memória (sem persistência em disco — útil para testes).
    pub fn in_memory(config: EngineConfig) -> Self {
        Self {
            tree: DirTree::new(),
            markov: MarkovTable::new(),
            fuzzy: RwLock::new(None),
            stack: RwLock::new(None),
            config,
            storage: None,
            home_dir: detect_home_dir(),
        }
    }

    /// Abre ou cria o motor conectado a um arquivo JSONL em disco.
    pub fn open(db_path: PathBuf, config: EngineConfig) -> std::io::Result<Self> {
        let mut storage = Storage::new(db_path);
        let mut tree = DirTree::new();
        let mut markov = MarkovTable::new();
        storage.load_into_full(&mut tree, &mut markov)?;

        Ok(Self {
            tree,
            markov,
            fuzzy: RwLock::new(None),
            stack: RwLock::new(None),
            config,
            storage: Some(storage),
            home_dir: detect_home_dir(),
        })
    }

    /// Abre usando os caminhos padrão (`~/.local/share/gesh/events.jsonl` e `~/.config/gesh/config.toml`).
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

    /// Registra um comando executado em `pwd`, retornando erro de I/O caso a persistência falhe.
    pub fn try_record(&mut self, pwd: &str, cmd: &str, exit_code: i32) -> std::io::Result<()> {
        let now = unix_now();
        let _ = self.record_at_with_prev_inner(pwd, None, cmd, now, exit_code, false)?;
        Ok(())
    }

    /// Registra um comando junto com o comando imediatamente anterior (para transições de Markov).
    pub fn record_with_prev(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        exit_code: i32,
    ) {
        let now = unix_now();
        self.record_at_with_prev(pwd, prev_cmd, cmd, now, exit_code);
    }

    /// Registra um comando e, se o WAL cruzar o limiar de 256 KB, prepara o snapshot v3 em memória
    /// retornando `Some(PreparedSnapshot)` em vez de fazer I/O bloqueante na thread principal.
    pub fn record_with_prev_deferred_compact(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        exit_code: i32,
    ) -> Option<PreparedSnapshot> {
        let now = unix_now();
        self.record_at_with_prev_inner(pwd, prev_cmd, cmd, now, exit_code, true)
            .ok()
            .flatten()
    }

    /// Registra com timestamp explícito (útil para testes determinísticos).
    pub fn record_at(&mut self, pwd: &str, cmd: &str, ts: u64, exit_code: i32) {
        self.record_at_with_prev(pwd, None, cmd, ts, exit_code);
    }

    /// Versão determinística de `record_with_prev` com timestamp explícito.
    pub fn record_at_with_prev(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        ts: u64,
        exit_code: i32,
    ) {
        let _ = self.record_at_with_prev_inner(pwd, prev_cmd, cmd, ts, exit_code, false);
    }

    fn record_at_with_prev_inner(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        ts: u64,
        exit_code: i32,
        defer_compact: bool,
    ) -> std::io::Result<Option<PreparedSnapshot>> {
        let trimmed = cmd.trim();
        if trimmed.len() < self.config.min_command_len {
            return Ok(None);
        }
        // Comandos iniciados com espaço (convenção `ignorespace` do Bash) não são gravados
        if cmd.starts_with(' ') {
            return Ok(None);
        }
        if self.config.scrub_secrets && contains_secret(trimmed) {
            return Ok(None);
        }

        let clean_prev = prev_cmd
            .map(str::trim)
            .filter(|p| !p.is_empty() && !(self.config.scrub_secrets && contains_secret(p)));

        if let Some(storage) = &mut self.storage {
            if storage.check_wal_replaced()? {
                self.reload_from_storage()?;
            }
        }

        if let Some(storage) = &mut self.storage {
            let ev = HistoryEvent {
                ts,
                pwd: pwd.to_string(),
                cmd: trimmed.to_string(),
                exit: exit_code,
                prev: clean_prev.map(str::to_string),
            };
            storage.append(&ev)?;
        }

        apply_event_in_memory(
            &mut self.tree,
            &mut self.markov,
            self.fuzzy
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut(),
            self.stack
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut(),
            self.home_dir.as_deref(),
            pwd,
            clean_prev,
            trimmed,
            ts,
            exit_code,
        );

        let Some(storage) = &mut self.storage else {
            return Ok(None);
        };

        if defer_compact {
            Ok(storage
                .prepare_auto_compact_v3(&self.tree, Some(&self.markov))
                .ok()
                .flatten())
        } else {
            let _ = storage.maybe_auto_compact_full(&self.tree, Some(&self.markov));
            Ok(None)
        }
    }

    /// Lê incrementalmente novos eventos gravados por outros processos no WAL (`events.jsonl`).
    pub fn reload_tail(&mut self) -> std::io::Result<usize> {
        if let Some(storage) = self.storage.as_mut() {
            if storage.check_wal_replaced()? {
                self.reload_from_storage()?;
                return Ok(self.tree.global_len());
            }
        } else {
            return Ok(0);
        }

        let Self {
            tree,
            markov,
            fuzzy,
            stack,
            config,
            storage,
            home_dir,
        } = self;

        let Some(storage) = storage.as_mut() else {
            return Ok(0);
        };

        let scrub = config.scrub_secrets;
        let home_ref = home_dir.as_deref();
        let fuzzy_opt = fuzzy.get_mut().unwrap_or_else(|e| e.into_inner()).as_mut();
        let stack_opt = stack.get_mut().unwrap_or_else(|e| e.into_inner()).as_mut();

        // We need FnMut closure reborrowing `fuzzy_opt` and `stack_opt` across events.
        let mut fuzzy_reborrow = fuzzy_opt;
        let mut stack_reborrow = stack_opt;

        storage.reload_tail(|pwd, prev, cmd, ts, exit| {
            let trimmed = cmd.trim();
            if trimmed.is_empty() || (scrub && contains_secret(trimmed)) {
                return;
            }
            let clean_prev = prev
                .map(str::trim)
                .filter(|p| !p.is_empty() && !(scrub && contains_secret(p)));

            apply_event_in_memory(
                tree,
                markov,
                fuzzy_reborrow.as_deref_mut(),
                stack_reborrow.as_deref_mut(),
                home_ref,
                pwd,
                clean_prev,
                trimmed,
                ts,
                exit,
            );
        })
    }

    /// Compacta o estado atual em disco gravando um snapshot binário v3 (`snapshot.bin`).
    pub fn compact(&mut self) -> std::io::Result<()> {
        if let Some(storage) = &mut self.storage {
            storage.compact_full(&self.tree, Some(&self.markov))
        } else {
            Ok(())
        }
    }

    /// Remove seletivamente comandos do histórico (e do WAL/snapshot em disco quando `!dry_run`).
    pub fn forget_matching(
        &mut self,
        pattern: &str,
        exact: bool,
        dry_run: bool,
    ) -> std::io::Result<ForgetReport> {
        if pattern.is_empty() {
            return Ok(ForgetReport {
                matched_events: 0,
                matched_unique_commands: 0,
                sample_commands: Vec::new(),
            });
        }

        let pat_lower = (!exact).then(|| pattern.to_lowercase());
        let matches = |cmd: &str| -> bool {
            if exact {
                cmd == pattern
            } else {
                cmd.to_lowercase().contains(pat_lower.as_deref().unwrap())
            }
        };

        if let Some(storage) = &mut self.storage {
            let (events, _) = storage.read_all_events()?;
            let mut kept = Vec::with_capacity(events.len());
            let mut matched_events = 0usize;
            let mut unique_cmds: FxHashSet<String> = FxHashSet::default();
            let mut sample_commands = Vec::new();

            for mut ev in events {
                if matches(&ev.cmd) {
                    matched_events += 1;
                    if unique_cmds.insert(ev.cmd.clone()) && sample_commands.len() < 20 {
                        sample_commands.push(ev.cmd);
                    }
                } else {
                    if ev.prev.as_deref().is_some_and(matches) {
                        ev.prev = None;
                    }
                    kept.push(ev);
                }
            }

            let matched_unique_commands = unique_cmds.len();
            if !dry_run && matched_events > 0 {
                storage.rewrite_events(&kept)?;
                self.reload_from_storage()?;
                self.compact()?;
            }

            return Ok(ForgetReport {
                matched_events,
                matched_unique_commands,
                sample_commands,
            });
        }

        // In-memory engine fallback (no WAL file on disk)
        let mut matched_events = 0usize;
        let mut unique_cmds: FxHashSet<String> = FxHashSet::default();
        let mut sample_commands = Vec::new();
        self.tree.for_each_global(|cmd, stats| {
            if matches(cmd) {
                matched_events += stats.count as usize;
                if unique_cmds.insert(cmd.to_string()) && sample_commands.len() < 20 {
                    sample_commands.push(cmd.to_string());
                }
            }
        });
        let matched_unique_commands = unique_cmds.len();

        if !dry_run && matched_events > 0 {
            let mut new_tree = DirTree::new();
            let mut new_markov = MarkovTable::new();

            self.tree.for_each_global(|cmd, stats| {
                if !matches(cmd) {
                    new_tree.insert_global_stats(cmd, stats);
                }
            });
            self.tree.for_each_dir_entry(|pwd, cmd, stats| {
                if !matches(cmd) {
                    new_tree.insert_dir_only_stats(pwd, cmd, stats);
                }
            });

            let old_interner = self.tree.interner();
            self.markov.for_each_global(|prev_id, next_id, stats| {
                let prev = old_interner.get(prev_id);
                let next = old_interner.get(next_id);
                if !matches(prev) && !matches(next) {
                    let p_id = new_tree.interner_mut().intern(prev);
                    let n_id = new_tree.interner_mut().intern(next);
                    new_markov.insert_global_stats(p_id, n_id, stats);
                }
            });
            self.markov.for_each_dir(|pwd, prev_id, next_id, stats| {
                let prev = old_interner.get(prev_id);
                let next = old_interner.get(next_id);
                if !matches(prev) && !matches(next) {
                    let p_id = new_tree.interner_mut().intern(prev);
                    let n_id = new_tree.interner_mut().intern(next);
                    new_markov.insert_dir_stats(pwd, p_id, n_id, stats);
                }
            });

            self.tree = new_tree;
            self.markov = new_markov;
            self.invalidate_auxiliary_indexes();
        }

        Ok(ForgetReport {
            matched_events,
            matched_unique_commands,
            sample_commands,
        })
    }

    /// Poda eventos antigos e/ou excedentes em `events.jsonl` e recompacta o snapshot v3.
    pub fn gc(
        &mut self,
        max_age_days: Option<u64>,
        max_entries: Option<usize>,
        dry_run: bool,
    ) -> std::io::Result<GcReport> {
        let Some(storage) = &mut self.storage else {
            return Ok(GcReport {
                before_events: 0,
                after_events: 0,
                removed_events: 0,
                before_bytes: 0,
                after_bytes: 0,
            });
        };

        let (events, before_bytes) = storage.read_all_events()?;
        let before_events = events.len();

        let cutoff_ts = max_age_days.map(|d| unix_now().saturating_sub(d.saturating_mul(86_400)));
        let mut indexed_kept: Vec<(usize, HistoryEvent)> = events
            .into_iter()
            .enumerate()
            .filter(|(_, ev)| cutoff_ts.is_none_or(|cutoff| ev.ts >= cutoff))
            .collect();

        if let Some(max_n) = max_entries {
            if indexed_kept.len() > max_n {
                // Select newest `max_n` by `(ts, original_index)` while keeping chronological order.
                indexed_kept.sort_by(|a, b| b.1.ts.cmp(&a.1.ts).then_with(|| b.0.cmp(&a.0)));
                indexed_kept.truncate(max_n);
                indexed_kept.sort_by_key(|(orig_idx, _)| *orig_idx);
            }
        }

        let kept: Vec<HistoryEvent> = indexed_kept.into_iter().map(|(_, ev)| ev).collect();
        let after_events = kept.len();
        let removed_events = before_events.saturating_sub(after_events);

        if removed_events == 0 {
            return Ok(GcReport {
                before_events,
                after_events,
                removed_events: 0,
                before_bytes,
                after_bytes: before_bytes,
            });
        }

        if dry_run {
            let mut after_bytes = 0u64;
            for ev in &kept {
                if let Ok(json) = serde_json::to_string(ev) {
                    after_bytes = after_bytes.saturating_add(json.len() as u64 + 1);
                }
            }
            return Ok(GcReport {
                before_events,
                after_events,
                removed_events,
                before_bytes,
                after_bytes,
            });
        }

        let after_bytes = storage.rewrite_events(&kept)?;
        self.reload_from_storage()?;
        self.compact()?;

        Ok(GcReport {
            before_events,
            after_events,
            removed_events,
            before_bytes,
            after_bytes,
        })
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

    /// Retorna sugestões considerando também o comando anterior (`prev_cmd`) via Markov.
    pub fn suggest_with_prev(
        &self,
        pwd: &str,
        prev_cmd: Option<&str>,
        prefix: &str,
        max_results: usize,
    ) -> Vec<Suggestion> {
        self.suggest_at_with_prev(pwd, prev_cmd, prefix, unix_now(), max_results)
    }

    /// Versão determinística de `suggest` com timestamp explícito.
    pub fn suggest_at(
        &self,
        pwd: &str,
        prefix: &str,
        now_secs: u64,
        max_results: usize,
    ) -> Vec<Suggestion> {
        self.suggest_at_with_prev(pwd, None, prefix, now_secs, max_results)
    }

    /// Versão determinística completa de sugestão (com `prev_cmd` e `now_secs` explícitos).
    pub fn suggest_at_with_prev(
        &self,
        pwd: &str,
        prev_cmd: Option<&str>,
        prefix: &str,
        now_secs: u64,
        max_results: usize,
    ) -> Vec<Suggestion> {
        self.suggest_at_with_validator(
            pwd,
            prev_cmd,
            prefix,
            now_secs,
            max_results,
            path_validity_factor,
        )
    }

    fn ensure_stack_read(&self) -> RwLockReadGuard<'_, Option<StackIndex>> {
        {
            let guard = self.stack.read().unwrap_or_else(|e| e.into_inner());
            if guard.is_some() {
                return guard;
            }
        }
        {
            let mut write = self.stack.write().unwrap_or_else(|e| e.into_inner());
            write.get_or_insert_with(|| {
                let mut stack = StackIndex::new();
                stack.rebuild_from_tree(&self.tree, self.home_dir.as_deref());
                stack
            });
        }
        self.stack.read().unwrap_or_else(|e| e.into_inner())
    }

    fn with_fuzzy<R>(&self, f: impl FnOnce(&FuzzyIndex) -> R) -> R {
        {
            let guard = self.fuzzy.read().unwrap_or_else(|e| e.into_inner());
            if let Some(ref idx) = *guard {
                return f(idx);
            }
        }
        {
            let mut write = self.fuzzy.write().unwrap_or_else(|e| e.into_inner());
            write.get_or_insert_with(|| {
                let mut fuzzy = FuzzyIndex::new();
                self.tree.for_each_global_with_id(|id, cmd, _| {
                    fuzzy.index_command(id, cmd);
                });
                fuzzy
            });
        }
        let guard = self.fuzzy.read().unwrap_or_else(|e| e.into_inner());
        f(guard.as_ref().expect("fuzzy index initialized"))
    }

    fn suggest_at_with_validator<F>(
        &self,
        pwd: &str,
        prev_cmd: Option<&str>,
        prefix: &str,
        now_secs: u64,
        max_results: usize,
        mut validate_path: F,
    ) -> Vec<Suggestion>
    where
        F: FnMut(&str, &str, Option<&Path>) -> f64,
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

        let stack_guard: Option<RwLockReadGuard<'_, Option<StackIndex>>> =
            if !self.config.strict_dir {
                Some(self.ensure_stack_read())
            } else {
                None
            };

        let active_stacks = if let Some(ref guard) = stack_guard {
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

            if let Some(stack_idx) = guard.as_ref() {
                let stacks = stack_idx.stacks_for_pwd(pwd, self.home_dir.as_deref());
                for &st in &stacks {
                    if let Some(trie) = stack_idx.trie(st) {
                        self.push_prefix_root(
                            &mut heap,
                            trie,
                            prefix,
                            self.config.weight_stack,
                            SuggestionSource::Stack,
                            now_secs,
                        );
                    }
                }
                stacks
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        if let Some(prev_raw) = prev_cmd.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(prev_id) = interner.lookup(prev_raw) {
                self.markov.for_each_match(
                    pwd,
                    prev_id,
                    prefix,
                    interner,
                    |next_id, stats, cmd, is_dir| {
                        let (weight, score, out_stats) = if is_dir {
                            let markov_bonus = compute_score(
                                &stats,
                                self.config.weight_markov,
                                now_secs,
                                &self.config,
                            );
                            let exact_stats = ctx
                                .exact()
                                .and_then(|t| DirTree::find_trie_stats(t, cmd, next_id));
                            let base_exact = exact_stats.map_or(0.0, |st| {
                                compute_score(
                                    &st,
                                    self.config.weight_exact_dir,
                                    now_secs,
                                    &self.config,
                                )
                            });
                            (
                                self.config.weight_exact_dir + self.config.weight_markov,
                                base_exact + markov_bonus,
                                exact_stats.unwrap_or(stats),
                            )
                        } else if self.config.strict_dir {
                            return;
                        } else {
                            let weight = self.config.weight_markov * 0.5;
                            (
                                weight,
                                compute_score(&stats, weight, now_secs, &self.config),
                                stats,
                            )
                        };
                        heap.push(HeapEntry {
                            score,
                            last_used: out_stats.last_used,
                            count: out_stats.count,
                            context_weight: weight,
                            source: SuggestionSource::Markov,
                            kind: HeapKind::Terminal {
                                id: next_id,
                                stats: out_stats,
                                cmd,
                                validated: false,
                            },
                        });
                    },
                );
            }
        }

        if !self.config.strict_dir {
            self.push_prefix_root(
                &mut heap,
                self.tree.global_trie(),
                prefix,
                self.config.weight_global,
                SuggestionSource::Global,
                now_secs,
            );
        }

        let mut seen: FxHashSet<CmdId> =
            FxHashSet::with_capacity_and_hasher(max_results.saturating_mul(2), Default::default());
        let mut results: Vec<Suggestion> = Vec::with_capacity(max_results);

        while let Some(mut item) = heap.pop() {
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
                                    kind: HeapKind::Terminal {
                                        id,
                                        stats,
                                        cmd,
                                        validated: false,
                                    },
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
                HeapKind::Terminal {
                    id,
                    stats,
                    cmd,
                    validated,
                } => {
                    if seen.contains(&id) {
                        continue;
                    }
                    if self.config.validate_cd_paths && !validated {
                        let factor = validate_path(cmd, pwd, self.home_dir.as_deref());
                        if factor <= 0.0 {
                            seen.insert(id);
                            continue;
                        }
                        if factor < 1.0 {
                            // Re-push discounted candidate so exact heap ordering and early stop hold.
                            item.score *= factor;
                            item.kind = HeapKind::Terminal {
                                id,
                                stats,
                                cmd,
                                validated: true,
                            };
                            heap.push(item);
                            continue;
                        }
                    }

                    seen.insert(id);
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

        if results.len() < max_results && self.config.fuzzy_fallback {
            let stack_ref = stack_guard.as_deref().and_then(|g| g.as_ref());
            self.append_fuzzy_fallback(
                pwd,
                prefix,
                now_secs,
                max_results,
                &ctx,
                stack_ref,
                &active_stacks,
                &mut seen,
                &mut results,
                &mut validate_path,
            );
        }

        results
    }

    #[allow(clippy::too_many_arguments)]
    fn append_fuzzy_fallback<F>(
        &self,
        pwd: &str,
        prefix: &str,
        now_secs: u64,
        max_results: usize,
        ctx: &DirContext<'_>,
        stack_idx: Option<&StackIndex>,
        active_stacks: &[stack::ProjectStack],
        seen: &mut FxHashSet<CmdId>,
        results: &mut Vec<Suggestion>,
        validate_path: &mut F,
    ) where
        F: FnMut(&str, &str, Option<&Path>) -> f64,
    {
        if self.config.strict_dir && ctx.exact().is_none() {
            return;
        }
        let interner = self.tree.interner();
        let raw_matches = self.with_fuzzy(|fuzzy| fuzzy.search(prefix, interner, seen));
        if raw_matches.is_empty() {
            return;
        }

        let mut ranked: Vec<Suggestion> = Vec::with_capacity(raw_matches.len());
        for (id, cmd, match_bonus) in raw_matches {
            let factor = if self.config.validate_cd_paths {
                validate_path(cmd, pwd, self.home_dir.as_deref())
            } else {
                1.0
            };
            if factor <= 0.0 {
                continue;
            }

            let Some((base_score, best_stats)) =
                self.best_context_score(id, cmd, ctx, stack_idx, active_stacks, now_secs)
            else {
                continue;
            };

            ranked.push(Suggestion {
                command: cmd.to_string(),
                score: base_score * factor * match_bonus,
                count: best_stats.count,
                last_used: best_stats.last_used,
                source: SuggestionSource::Fuzzy,
            });
        }

        ranked.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.last_used.cmp(&a.last_used))
                .then_with(|| b.count.cmp(&a.count))
                .then_with(|| a.command.cmp(&b.command))
        });

        let remaining = max_results.saturating_sub(results.len());
        for item in ranked.into_iter().take(remaining) {
            if let Some(id) = interner.lookup(&item.command) {
                seen.insert(id);
            }
            results.push(item);
        }
    }

    fn best_context_score(
        &self,
        id: CmdId,
        cmd: &str,
        ctx: &DirContext<'_>,
        stack_idx: Option<&StackIndex>,
        active_stacks: &[stack::ProjectStack],
        now_secs: u64,
    ) -> Option<(f64, CommandStats)> {
        let mut best: Option<(f64, CommandStats)> = None;
        let mut consider = |stats: CommandStats, weight: f64| {
            let s = compute_score(&stats, weight, now_secs, &self.config);
            if best.is_none_or(|(cur_s, _)| s > cur_s) {
                best = Some((s, stats));
            }
        };

        if let Some(exact) = ctx.exact() {
            if let Some(st) = DirTree::find_trie_stats(exact, cmd, id) {
                consider(st, self.config.weight_exact_dir);
            }
        }
        if self.config.strict_dir {
            return best;
        }
        if let Some(parent) = ctx.parent() {
            if let Some(st) = DirTree::find_trie_stats(parent, cmd, id) {
                consider(st, self.config.weight_nearby_dir);
            }
        }
        ctx.for_each_sibling(|sibling| {
            if let Some(st) = DirTree::find_trie_stats(sibling, cmd, id) {
                consider(st, self.config.weight_nearby_dir);
            }
        });
        if let Some(s_idx) = stack_idx {
            for &stack_kind in active_stacks {
                if let Some(trie) = s_idx.trie(stack_kind) {
                    if let Some(st) = DirTree::find_trie_stats(trie, cmd, id) {
                        consider(st, self.config.weight_stack);
                    }
                }
            }
        }
        if let Some(st) = DirTree::find_trie_stats(self.tree.global_trie(), cmd, id) {
            consider(st, self.config.weight_global);
        }
        best
    }

    /// Retorna os comandos executados mais recentemente (priorizando `pwd`, depois histórico global).
    pub fn recent(&self, pwd: &str, limit: usize) -> Vec<Suggestion> {
        if limit == 0 {
            return Vec::new();
        }
        let now_secs = unix_now();
        let interner = self.tree.interner();
        let ctx = self.tree.resolve_context(pwd);
        let mut seen: FxHashSet<CmdId> =
            FxHashSet::with_capacity_and_hasher(limit.saturating_mul(2), Default::default());
        let mut results = Vec::with_capacity(limit);

        if let Some(exact) = ctx.exact() {
            let mut local = Vec::new();
            exact.for_each_entry(|id, stats| {
                let cmd = interner.get(id);
                let factor = if self.config.validate_cd_paths {
                    path_validity_factor(cmd, pwd, self.home_dir.as_deref())
                } else {
                    1.0
                };
                if factor <= 0.0 {
                    return;
                }
                let score =
                    compute_score(&stats, self.config.weight_exact_dir, now_secs, &self.config)
                        * factor;
                local.push((
                    id,
                    Suggestion {
                        command: cmd.to_string(),
                        score,
                        count: stats.count,
                        last_used: stats.last_used,
                        source: SuggestionSource::ExactDir,
                    },
                ));
            });
            local.sort_by(|a, b| {
                b.1.last_used
                    .cmp(&a.1.last_used)
                    .then_with(|| b.1.count.cmp(&a.1.count))
                    .then_with(|| a.1.command.cmp(&b.1.command))
            });
            for (id, item) in local.into_iter().take(limit) {
                seen.insert(id);
                results.push(item);
            }
        }

        if results.len() < limit {
            let mut global = Vec::new();
            self.tree.global_trie().for_each_entry(|id, stats| {
                if seen.contains(&id) {
                    return;
                }
                let cmd = interner.get(id);
                let factor = if self.config.validate_cd_paths {
                    path_validity_factor(cmd, pwd, self.home_dir.as_deref())
                } else {
                    1.0
                };
                if factor <= 0.0 {
                    return;
                }
                let score =
                    compute_score(&stats, self.config.weight_global, now_secs, &self.config)
                        * factor;
                global.push(Suggestion {
                    command: cmd.to_string(),
                    score,
                    count: stats.count,
                    last_used: stats.last_used,
                    source: SuggestionSource::Global,
                });
            });
            global.sort_by(|a, b| {
                b.last_used
                    .cmp(&a.last_used)
                    .then_with(|| b.count.cmp(&a.count))
                    .then_with(|| a.command.cmp(&b.command))
            });
            results.extend(global.into_iter().take(limit - results.len()));
        }

        results
    }

    /// Busca interativa (ex.: Ctrl+R) no histórico do diretório ou global.
    pub fn search(
        &self,
        pwd: &str,
        query: &str,
        scope: SearchScope,
        limit: usize,
    ) -> Vec<Suggestion> {
        if limit == 0 {
            return Vec::new();
        }
        let q_trimmed = query.trim();
        if q_trimmed.is_empty() {
            return match scope {
                SearchScope::Directory => {
                    let now_secs = unix_now();
                    let interner = self.tree.interner();
                    let ctx = self.tree.resolve_context(pwd);
                    let mut out = Vec::new();
                    if let Some(exact) = ctx.exact() {
                        exact.for_each_entry(|id, stats| {
                            let cmd = interner.get(id);
                            let score = compute_score(
                                &stats,
                                self.config.weight_exact_dir,
                                now_secs,
                                &self.config,
                            );
                            out.push(Suggestion {
                                command: cmd.to_string(),
                                score,
                                count: stats.count,
                                last_used: stats.last_used,
                                source: SuggestionSource::ExactDir,
                            });
                        });
                        out.sort_by(|a, b| {
                            b.last_used
                                .cmp(&a.last_used)
                                .then_with(|| b.count.cmp(&a.count))
                                .then_with(|| a.command.cmp(&b.command))
                        });
                        out.truncate(limit);
                    }
                    out
                }
                SearchScope::Global => self.recent(pwd, limit),
            };
        }

        let now_secs = unix_now();
        let interner = self.tree.interner();
        let ctx = self.tree.resolve_context(pwd);
        let q_lower = q_trimmed.to_lowercase();
        let q_tokens: Vec<&str> = q_lower.split_whitespace().collect();
        let q_is_ascii = q_lower.is_ascii();

        let match_bonus = |cmd: &str| -> Option<f64> {
            if q_is_ascii && cmd.is_ascii() {
                if contains_ascii_ignore_case(cmd, &q_lower) {
                    Some(2.0)
                } else if q_tokens
                    .iter()
                    .all(|tok| contains_ascii_ignore_case(cmd, tok))
                {
                    Some(1.0)
                } else {
                    None
                }
            } else {
                let cmd_lower = cmd.to_lowercase();
                if cmd_lower.contains(&q_lower) {
                    Some(2.0)
                } else if q_tokens.iter().all(|tok| cmd_lower.contains(tok)) {
                    Some(1.0)
                } else {
                    None
                }
            }
        };

        let mut best: FxHashMap<CmdId, Suggestion> = FxHashMap::default();
        let mut collect_trie = |trie: &RadixTrie, weight: f64, source: SuggestionSource| {
            trie.for_each_entry(|id, stats| {
                let cmd = interner.get(id);
                let Some(bonus) = match_bonus(cmd) else {
                    return;
                };
                let score = compute_score(&stats, weight, now_secs, &self.config) * bonus;
                best.entry(id)
                    .and_modify(|existing| {
                        let better = score
                            .total_cmp(&existing.score)
                            .then_with(|| stats.last_used.cmp(&existing.last_used))
                            .then_with(|| stats.count.cmp(&existing.count))
                            .then_with(|| source_rank(source).cmp(&source_rank(existing.source)));
                        if better == std::cmp::Ordering::Greater {
                            existing.score = score;
                            existing.count = stats.count;
                            existing.last_used = stats.last_used;
                            existing.source = source;
                        }
                    })
                    .or_insert_with(|| Suggestion {
                        command: cmd.to_string(),
                        score,
                        count: stats.count,
                        last_used: stats.last_used,
                        source,
                    });
            });
        };

        match scope {
            SearchScope::Directory => {
                if let Some(exact) = ctx.exact() {
                    collect_trie(exact, self.config.weight_exact_dir, SuggestionSource::ExactDir);
                }
            }
            SearchScope::Global => {
                if let Some(exact) = ctx.exact() {
                    collect_trie(exact, self.config.weight_exact_dir, SuggestionSource::ExactDir);
                }
                if let Some(parent) = ctx.parent() {
                    collect_trie(parent, self.config.weight_nearby_dir, SuggestionSource::NearbyDir);
                }
                ctx.for_each_sibling(|sibling| {
                    collect_trie(
                        sibling,
                        self.config.weight_nearby_dir,
                        SuggestionSource::NearbyDir,
                    );
                });
                collect_trie(
                    self.tree.global_trie(),
                    self.config.weight_global,
                    SuggestionSource::Global,
                );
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
        list.truncate(limit);
        list
    }

    /// Retorna estatísticas consolidadas sobre comandos, diretórios e armazenamento.
    pub fn stats(&self) -> EngineStats {
        let (total_directories, top_directories) = self.tree.dir_stats_summary(10);
        let top_commands = self.tree.top_global_commands(10);
        let wal_bytes = self.storage.as_ref().map_or(0, |s| {
            std::fs::metadata(s.path())
                .map(|m| m.len())
                .unwrap_or_else(|_| s.wal_size_bytes())
        });
        let snapshot_bytes = self
            .storage
            .as_ref()
            .and_then(|s| std::fs::metadata(s.snapshot_path()).ok().map(|m| m.len()));

        EngineStats {
            unique_commands: self.tree.global_len(),
            total_directories,
            top_directories,
            top_commands,
            wal_bytes,
            snapshot_bytes,
        }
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
        let scrub = self.config.scrub_secrets;
        let Some(storage) = &mut self.storage else {
            return Ok(0);
        };
        let n = storage.import_bash_history(bash_history, now, scrub)?;
        self.reload_from_storage()?;
        Ok(n)
    }

    /// Importa um `~/.zsh_history` para o armazenamento e recarrega na árvore.
    pub fn import_zsh_history(&mut self, path: &Path) -> std::io::Result<usize> {
        let now = unix_now();
        let scrub = self.config.scrub_secrets;
        let Some(storage) = &mut self.storage else {
            return Ok(0);
        };
        let n = storage.import_zsh_history(path, now, scrub)?;
        self.reload_from_storage()?;
        Ok(n)
    }

    /// Importa um `fish_history` para o armazenamento e recarrega na árvore.
    pub fn import_fish_history(&mut self, path: &Path) -> std::io::Result<usize> {
        let now = unix_now();
        let scrub = self.config.scrub_secrets;
        let Some(storage) = &mut self.storage else {
            return Ok(0);
        };
        let n = storage.import_fish_history(path, now, scrub)?;
        self.reload_from_storage()?;
        Ok(n)
    }

    fn reload_from_storage(&mut self) -> std::io::Result<()> {
        let Some(storage) = &mut self.storage else {
            return Ok(());
        };
        let mut tree = DirTree::new();
        let mut markov = MarkovTable::new();
        storage.load_into_full(&mut tree, &mut markov)?;

        self.tree = tree;
        self.markov = markov;
        self.invalidate_auxiliary_indexes();
        Ok(())
    }

    fn invalidate_auxiliary_indexes(&mut self) {
        *self.fuzzy.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
        *self.stack.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[inline]
fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

#[allow(clippy::too_many_arguments)]
fn apply_event_in_memory(
    tree: &mut DirTree,
    markov: &mut MarkovTable,
    fuzzy: Option<&mut FuzzyIndex>,
    stack: Option<&mut StackIndex>,
    home_dir: Option<&Path>,
    pwd: &str,
    prev_cmd: Option<&str>,
    cmd: &str,
    ts: u64,
    exit_code: i32,
) {
    let next_id = if pwd.is_empty() {
        tree.record_global_only_with_id(cmd, ts, exit_code)
    } else {
        tree.record_with_id(pwd, cmd, ts, exit_code)
    };
    if let Some(f) = fuzzy {
        f.index_command(next_id, cmd);
    }
    if let Some(s) = stack {
        s.record(pwd, cmd, next_id, ts, exit_code, home_dir);
    }

    if let Some(prev) = prev_cmd {
        let prev_id = tree.interner_mut().intern(prev);
        markov.record(pwd, prev_id, next_id, ts, exit_code);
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
            return PathBuf::from(xdg).join("gesh").join("config.toml");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("gesh")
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
    use crate::score::is_valid_cd_for_pwd_with_home;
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
        let results =
            engine.suggest_at_with_validator(pwd, None, "cd ", now, 5, |cmd, p, home| {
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
        engine.record_at("/proj", "curl https://example.com?s=super_secret_999", 200, 0);
        engine.record_at("/proj", "cargo test", 300, 0);
        engine.record_with_prev("/proj", Some("echo SUPER_SECRET_999"), "git status", 0);
        engine.compact().unwrap();

        // Empty pattern matches nothing
        let empty_rep = engine.forget_matching("", false, false).unwrap();
        assert_eq!(empty_rep.matched_events, 0);
        assert_eq!(engine.global_command_count(), 4);

        // Dry-run does not alter state
        let dry_rep = engine.forget_matching("super_secret_999", false, true).unwrap();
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
        assert_eq!(reopened.global_command_count(), engine.global_command_count());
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
        assert!(engine.suggest_at("/home/user/ble", "ca", now, 10).is_empty());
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
            engine.record_at(
                other_dir.to_str().unwrap(),
                "cargo clean",
                now - 60 - i,
                0,
            );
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
        assert!(rec.iter().any(|s| s.command == "docker ps" && s.source == SuggestionSource::Global));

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

        // Exact ASCII case-insensitive substring beats multi-token scatter
        let ascii_res = engine.search("/proj", "CARGO TEST", SearchScope::Global, 5);
        assert_eq!(ascii_res.len(), 1);
        assert_eq!(ascii_res[0].command, "Cargo Test --Workspace");

        let multi_tok = engine.search("/proj", "CARGO ALL", SearchScope::Global, 5);
        assert_eq!(multi_tok.len(), 1);
        assert_eq!(multi_tok[0].command, "cargo clippy --all-targets");

        // Non-ASCII fallback works case-insensitively
        let unicode_res = engine.search("/proj", "OLÁ", SearchScope::Global, 5);
        assert_eq!(unicode_res.len(), 1);
        assert_eq!(unicode_res[0].command, "echo Olá_Mundo");
    }
}

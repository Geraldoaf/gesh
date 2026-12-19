use super::suggest::source_rank;
use super::{unix_now, Engine, EngineStats, SearchScope, Suggestion, SuggestionSource};
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::interner::CmdId;
use crate::radix::RadixTrie;
use crate::score::{compute_score, path_validity_factor};

impl Engine {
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
                    collect_trie(
                        exact,
                        self.config.weight_exact_dir,
                        SuggestionSource::ExactDir,
                    );
                }
            }
            SearchScope::Global => {
                if let Some(exact) = ctx.exact() {
                    collect_trie(
                        exact,
                        self.config.weight_exact_dir,
                        SuggestionSource::ExactDir,
                    );
                }
                if let Some(parent) = ctx.parent() {
                    collect_trie(
                        parent,
                        self.config.weight_nearby_dir,
                        SuggestionSource::NearbyDir,
                    );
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
}

#[inline]
pub(super) fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

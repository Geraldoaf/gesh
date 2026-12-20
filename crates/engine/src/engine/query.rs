use super::suggest::source_rank;
use super::{unix_now, Engine, EngineStats, SearchScope, Suggestion, SuggestionSource};
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::history_list::{CommandStats, HistoryList};
use crate::interner::CmdId;
use crate::score::{compute_score, path_validity_factor};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

struct RecentEntry<'a> {
    last_used: u64,
    count: u32,
    score: f64,
    id: CmdId,
    cmd: &'a str,
    source: SuggestionSource,
}

impl Eq for RecentEntry<'_> {}
impl PartialEq for RecentEntry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl PartialOrd for RecentEntry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for RecentEntry<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.last_used
            .cmp(&other.last_used)
            .then_with(|| self.count.cmp(&other.count))
            .then_with(|| other.cmd.cmp(self.cmd))
    }
}

struct SearchEntry<'a> {
    score: f64,
    last_used: u64,
    count: u32,
    source: SuggestionSource,
    cmd: &'a str,
}

impl Eq for SearchEntry<'_> {}
impl PartialEq for SearchEntry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl PartialOrd for SearchEntry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SearchEntry<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| self.last_used.cmp(&other.last_used))
            .then_with(|| self.count.cmp(&other.count))
            .then_with(|| other.cmd.cmp(self.cmd))
    }
}

#[inline]
fn push_top_k<T: Ord>(heap: &mut BinaryHeap<Reverse<T>>, item: T, k: usize) {
    if k == 0 {
        return;
    }
    if heap.len() < k {
        heap.push(Reverse(item));
    } else if let Some(mut min) = heap.peek_mut() {
        if item > min.0 {
            min.0 = item;
        }
    }
}

impl Engine {
    /// Retorna os comandos executados mais recentemente (priorizando `pwd`, depois histórico global).
    pub fn recent(&self, pwd: &str, limit: usize) -> Vec<Suggestion> {
        if limit == 0 {
            return Vec::new();
        }
        let mut pwd_buf = String::new();
        let pwd = crate::dir_tree::canonical_pwd(pwd, &mut pwd_buf);
        let now_secs = unix_now();
        let interner = self.tree.interner();
        let ctx = self.tree.resolve_context(pwd);
        let mut seen: FxHashSet<CmdId> =
            FxHashSet::with_capacity_and_hasher(limit.saturating_mul(2), Default::default());
        let mut results = Vec::with_capacity(limit);

        if let Some(exact) = ctx.exact() {
            let mut heap: BinaryHeap<Reverse<RecentEntry<'_>>> =
                BinaryHeap::with_capacity(limit + 1);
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
                push_top_k(
                    &mut heap,
                    RecentEntry {
                        last_used: stats.last_used,
                        count: stats.count,
                        score,
                        id,
                        cmd,
                        source: SuggestionSource::ExactDir,
                    },
                    limit,
                );
            });
            let mut local: Vec<RecentEntry<'_>> = heap.into_iter().map(|r| r.0).collect();
            local.sort_by(|a, b| b.cmp(a));
            for entry in local {
                seen.insert(entry.id);
                results.push(Suggestion {
                    command: entry.cmd.to_string(),
                    score: entry.score,
                    count: entry.count,
                    last_used: entry.last_used,
                    source: entry.source,
                });
            }
        }

        if results.len() < limit {
            let remaining = limit - results.len();
            let mut heap: BinaryHeap<Reverse<RecentEntry<'_>>> =
                BinaryHeap::with_capacity(remaining + 1);
            self.tree.global_list().for_each_entry(|id, stats| {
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
                push_top_k(
                    &mut heap,
                    RecentEntry {
                        last_used: stats.last_used,
                        count: stats.count,
                        score,
                        id,
                        cmd,
                        source: SuggestionSource::Global,
                    },
                    remaining,
                );
            });
            let mut global: Vec<RecentEntry<'_>> = heap.into_iter().map(|r| r.0).collect();
            global.sort_by(|a, b| b.cmp(a));
            for entry in global {
                results.push(Suggestion {
                    command: entry.cmd.to_string(),
                    score: entry.score,
                    count: entry.count,
                    last_used: entry.last_used,
                    source: entry.source,
                });
            }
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
        let mut pwd_buf = String::new();
        let pwd = crate::dir_tree::canonical_pwd(pwd, &mut pwd_buf);
        let q_trimmed = query.trim();
        if q_trimmed.is_empty() {
            return match scope {
                SearchScope::Directory => {
                    let now_secs = unix_now();
                    let interner = self.tree.interner();
                    let ctx = self.tree.resolve_context(pwd);
                    let mut out = Vec::new();
                    if let Some(exact) = ctx.exact() {
                        let mut heap: BinaryHeap<Reverse<RecentEntry<'_>>> =
                            BinaryHeap::with_capacity(limit + 1);
                        exact.for_each_entry(|id, stats| {
                            let cmd = interner.get(id);
                            let score = compute_score(
                                &stats,
                                self.config.weight_exact_dir,
                                now_secs,
                                &self.config,
                            );
                            push_top_k(
                                &mut heap,
                                RecentEntry {
                                    last_used: stats.last_used,
                                    count: stats.count,
                                    score,
                                    id,
                                    cmd,
                                    source: SuggestionSource::ExactDir,
                                },
                                limit,
                            );
                        });
                        let mut top: Vec<RecentEntry<'_>> = heap.into_iter().map(|r| r.0).collect();
                        top.sort_by(|a, b| b.cmp(a));
                        for entry in top {
                            out.push(Suggestion {
                                command: entry.cmd.to_string(),
                                score: entry.score,
                                count: entry.count,
                                last_used: entry.last_used,
                                source: entry.source,
                            });
                        }
                    }
                    out
                }
                SearchScope::Global => self.recent(pwd, limit),
            };
        }

        let now_secs = unix_now();
        let interner = self.tree.interner();
        let ctx = self.tree.resolve_context(pwd);
        // Smart-case: consulta toda minúscula = insensível; qualquer maiúscula = sensível.
        let q_case_sensitive = q_trimmed.chars().any(char::is_uppercase);
        let q_tokens_raw: Vec<&str> = if q_case_sensitive {
            q_trimmed.split_whitespace().collect()
        } else {
            Vec::new()
        };
        let q_lower = if q_case_sensitive {
            String::new()
        } else {
            q_trimmed.to_lowercase()
        };
        let q_tokens_lower: Vec<&str> = if q_case_sensitive {
            Vec::new()
        } else {
            q_lower.split_whitespace().collect()
        };
        let q_is_ascii = q_lower.is_ascii();

        let match_bonus = |id: CmdId, cmd: &str| -> Option<f64> {
            if q_case_sensitive {
                if cmd.contains(q_trimmed) {
                    Some(2.0)
                } else if q_tokens_raw.iter().all(|tok| cmd.contains(tok)) {
                    Some(1.0)
                } else {
                    None
                }
            } else if cmd.is_ascii() {
                if !q_is_ascii {
                    // Um comando ASCII puro não pode conter bytes UTF-8 não-ASCII.
                    return None;
                }
                if contains_ascii_ignore_case(cmd, &q_lower) {
                    Some(2.0)
                } else if q_tokens_lower
                    .iter()
                    .all(|tok| contains_ascii_ignore_case(cmd, tok))
                {
                    Some(1.0)
                } else {
                    None
                }
            } else {
                let cmd_lower = interner.get_lower(id)?;
                if cmd_lower.contains(&q_lower) {
                    Some(2.0)
                } else if q_tokens_lower.iter().all(|tok| cmd_lower.contains(tok)) {
                    Some(1.0)
                } else {
                    None
                }
            }
        };

        let mut best: FxHashMap<CmdId, (f64, CommandStats, SuggestionSource)> =
            FxHashMap::default();
        let mut collect_list = |list: &HistoryList, weight: f64, source: SuggestionSource| {
            list.for_each_entry(|id, stats| {
                let cmd = interner.get(id);
                let Some(bonus) = match_bonus(id, cmd) else {
                    return;
                };
                let score = compute_score(&stats, weight, now_secs, &self.config) * bonus;
                best.entry(id)
                    .and_modify(|existing| {
                        let better = score
                            .total_cmp(&existing.0)
                            .then_with(|| stats.last_used.cmp(&existing.1.last_used))
                            .then_with(|| stats.count.cmp(&existing.1.count))
                            .then_with(|| source_rank(source).cmp(&source_rank(existing.2)));
                        if better == std::cmp::Ordering::Greater {
                            *existing = (score, stats, source);
                        }
                    })
                    .or_insert((score, stats, source));
            });
        };

        match scope {
            SearchScope::Directory => {
                if let Some(exact) = ctx.exact() {
                    collect_list(
                        exact,
                        self.config.weight_exact_dir,
                        SuggestionSource::ExactDir,
                    );
                }
            }
            SearchScope::Global => {
                if let Some(exact) = ctx.exact() {
                    collect_list(
                        exact,
                        self.config.weight_exact_dir,
                        SuggestionSource::ExactDir,
                    );
                }
                if let Some(parent) = ctx.parent() {
                    collect_list(
                        parent,
                        self.config.weight_nearby_dir,
                        SuggestionSource::NearbyDir,
                    );
                }
                ctx.for_each_sibling(|sibling| {
                    collect_list(
                        sibling,
                        self.config.weight_nearby_dir,
                        SuggestionSource::NearbyDir,
                    );
                });
                collect_list(
                    self.tree.global_list(),
                    self.config.weight_global,
                    SuggestionSource::Global,
                );
            }
        }

        let mut heap: BinaryHeap<Reverse<SearchEntry<'_>>> = BinaryHeap::with_capacity(limit + 1);
        for (id, (score, stats, source)) in best {
            push_top_k(
                &mut heap,
                SearchEntry {
                    score,
                    last_used: stats.last_used,
                    count: stats.count,
                    source,
                    cmd: interner.get(id),
                },
                limit,
            );
        }
        let mut top: Vec<SearchEntry<'_>> = heap.into_iter().map(|r| r.0).collect();
        top.sort_by(|a, b| b.cmp(a));
        top.into_iter()
            .map(|entry| Suggestion {
                command: entry.cmd.to_string(),
                score: entry.score,
                count: entry.count,
                last_used: entry.last_used,
                source: entry.source,
            })
            .collect()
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

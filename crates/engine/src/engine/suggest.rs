use super::{unix_now, Engine, Suggestion, SuggestionSource};
use crate::dir_tree::{DirContext, DirTree};
use crate::fuzzy::FuzzyIndex;
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::history_list::{CommandStats, HistoryList};
use crate::interner::CmdId;
use crate::score::{compute_score, path_validity_factor};
use crate::stack::{self, StackIndex};
use std::path::Path;
use std::sync::RwLockReadGuard;

#[inline]
pub(super) fn source_rank(source: SuggestionSource) -> u8 {
    match source {
        SuggestionSource::ExactDir => 5,
        SuggestionSource::Markov => 4,
        SuggestionSource::Stack => 3,
        SuggestionSource::NearbyDir => 2,
        SuggestionSource::Global => 1,
        SuggestionSource::Fuzzy => 0,
    }
}

#[derive(Clone, Copy)]
struct Candidate<'a> {
    score: f64,
    stats: CommandStats,
    cmd: &'a str,
    source: SuggestionSource,
}

impl Candidate<'_> {
    /// Comparação decrescente: retorna `Ordering::Less` quando `self` tem prioridade maior.
    #[inline]
    fn cmp_desc(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| other.stats.last_used.cmp(&self.stats.last_used))
            .then_with(|| other.stats.count.cmp(&self.stats.count))
            .then_with(|| self.cmd.cmp(other.cmd))
            .then_with(|| source_rank(other.source).cmp(&source_rank(self.source)))
    }
}

impl Engine {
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

    pub(super) fn suggest_at_with_validator<F>(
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

        let mut pwd_buf = String::new();
        let pwd = crate::dir_tree::canonical_pwd(pwd, &mut pwd_buf);
        let interner = self.tree.interner();
        let ctx = self.tree.resolve_context(pwd);

        let mut best: FxHashMap<CmdId, Candidate<'_>> = FxHashMap::default();

        if let Some(exact) = ctx.exact() {
            self.collect_list(
                exact,
                prefix,
                self.config.weight_exact_dir,
                SuggestionSource::ExactDir,
                now_secs,
                &mut best,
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
                self.collect_list(
                    parent,
                    prefix,
                    self.config.weight_nearby_dir,
                    SuggestionSource::NearbyDir,
                    now_secs,
                    &mut best,
                );
            }
            ctx.for_each_sibling(|sibling| {
                self.collect_list(
                    sibling,
                    prefix,
                    self.config.weight_nearby_dir,
                    SuggestionSource::NearbyDir,
                    now_secs,
                    &mut best,
                );
            });

            if let Some(stack_idx) = guard.as_ref() {
                let stacks = stack_idx.stacks_for_pwd(pwd, self.home_dir.as_deref());
                for &st in &stacks {
                    if let Some(list) = stack_idx.list(st) {
                        self.collect_list(
                            list,
                            prefix,
                            self.config.weight_stack,
                            SuggestionSource::Stack,
                            now_secs,
                            &mut best,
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
                        let (score, out_stats) = if is_dir {
                            let markov_bonus = compute_score(
                                &stats,
                                self.config.weight_markov,
                                now_secs,
                                &self.config,
                            );
                            let exact_stats = ctx
                                .exact()
                                .and_then(|l| DirTree::find_list_stats(l, next_id));
                            let base_exact = exact_stats.map_or(0.0, |st| {
                                compute_score(
                                    &st,
                                    self.config.weight_exact_dir,
                                    now_secs,
                                    &self.config,
                                )
                            });
                            (base_exact + markov_bonus, exact_stats.unwrap_or(stats))
                        } else if self.config.strict_dir {
                            return;
                        } else {
                            let weight = self.config.weight_markov * 0.5;
                            (compute_score(&stats, weight, now_secs, &self.config), stats)
                        };
                        insert_best(
                            &mut best,
                            next_id,
                            Candidate {
                                score,
                                stats: out_stats,
                                cmd,
                                source: SuggestionSource::Markov,
                            },
                        );
                    },
                );
            }
        }

        if !self.config.strict_dir {
            self.collect_list(
                self.tree.global_list(),
                prefix,
                self.config.weight_global,
                SuggestionSource::Global,
                now_secs,
                &mut best,
            );
        }

        let mut seen: FxHashSet<CmdId> =
            FxHashSet::with_capacity_and_hasher(max_results.saturating_mul(2), Default::default());
        let mut ranked: Vec<(CmdId, Candidate<'_>, bool)> = best
            .into_iter()
            .map(|(id, cand)| (id, cand, false))
            .collect();
        ranked.sort_by(|a, b| a.1.cmp_desc(&b.1));

        let mut results: Vec<Suggestion> = Vec::with_capacity(max_results);
        while results.len() < max_results && !ranked.is_empty() {
            let (id, mut cand, validated) = ranked.remove(0);
            if self.config.validate_cd_paths && !validated {
                let factor = validate_path(cand.cmd, pwd, self.home_dir.as_deref());
                if factor <= 0.0 {
                    seen.insert(id);
                    continue;
                }
                if factor < 1.0 {
                    cand.score *= factor;
                    let pos = ranked.partition_point(|(_, c, _)| {
                        c.cmp_desc(&cand) != std::cmp::Ordering::Greater
                    });
                    ranked.insert(pos, (id, cand, true));
                    continue;
                }
            }
            seen.insert(id);
            results.push(Suggestion {
                command: cand.cmd.to_string(),
                score: cand.score,
                count: cand.stats.count,
                last_used: cand.stats.last_used,
                source: cand.source,
            });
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

    fn collect_list<'a>(
        &'a self,
        list: &'a HistoryList,
        prefix: &str,
        weight: f64,
        source: SuggestionSource,
        now_secs: u64,
        best: &mut FxHashMap<CmdId, Candidate<'a>>,
    ) {
        let interner = self.tree.interner();
        for (id, stats) in list.iter_mru() {
            let cmd = interner.get(id);
            if cmd == prefix || !cmd.starts_with(prefix) {
                continue;
            }
            let score = compute_score(&stats, weight, now_secs, &self.config);
            insert_best(
                best,
                id,
                Candidate {
                    score,
                    stats,
                    cmd,
                    source,
                },
            );
        }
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

        let exact_list = ctx.exact();
        let mut ranked: Vec<Suggestion> = Vec::with_capacity(raw_matches.len());
        for (id, cmd, match_bonus) in raw_matches {
            if self.config.strict_dir
                && exact_list
                    .and_then(|exact| DirTree::find_list_stats(exact, id))
                    .is_none()
            {
                continue;
            }
            let factor = if self.config.validate_cd_paths {
                validate_path(cmd, pwd, self.home_dir.as_deref())
            } else {
                1.0
            };
            if factor <= 0.0 {
                continue;
            }

            let Some((base_score, best_stats)) =
                self.best_context_score(id, ctx, stack_idx, active_stacks, now_secs)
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
            if let Some(st) = DirTree::find_list_stats(exact, id) {
                consider(st, self.config.weight_exact_dir);
            }
        }
        if self.config.strict_dir {
            return best;
        }
        if let Some(parent) = ctx.parent() {
            if let Some(st) = DirTree::find_list_stats(parent, id) {
                consider(st, self.config.weight_nearby_dir);
            }
        }
        ctx.for_each_sibling(|sibling| {
            if let Some(st) = DirTree::find_list_stats(sibling, id) {
                consider(st, self.config.weight_nearby_dir);
            }
        });
        if let Some(s_idx) = stack_idx {
            for &stack_kind in active_stacks {
                if let Some(list) = s_idx.list(stack_kind) {
                    if let Some(st) = DirTree::find_list_stats(list, id) {
                        consider(st, self.config.weight_stack);
                    }
                }
            }
        }
        if let Some(st) = DirTree::find_list_stats(self.tree.global_list(), id) {
            consider(st, self.config.weight_global);
        }
        best
    }
}

#[inline]
fn insert_best<'a>(best: &mut FxHashMap<CmdId, Candidate<'a>>, id: CmdId, cand: Candidate<'a>) {
    best.entry(id)
        .and_modify(|existing| {
            if cand.cmp_desc(existing) == std::cmp::Ordering::Less {
                *existing = cand;
            }
        })
        .or_insert(cand);
}

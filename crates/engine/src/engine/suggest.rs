use super::{unix_now, Engine, Suggestion, SuggestionSource};
use crate::dir_tree::{DirContext, DirTree};
use crate::fuzzy::FuzzyIndex;
use crate::fxhash::FxHashSet;
use crate::interner::CmdId;
use crate::radix::{CommandStats, RadixNode, RadixTrie};
use crate::score::{compute_score, compute_upper_bound, path_validity_factor};
use crate::stack::{self, StackIndex};
use std::collections::BinaryHeap;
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
                    // Content tie-break (edge, entry CmdId, child count, first child edge):
                    // pointer addresses vary across runs (ASLR) and are not stable.
                    b.edge()
                        .cmp(a.edge())
                        .then_with(|| {
                            let a_id = a.entry().map(|(id, _)| id.as_u32());
                            let b_id = b.entry().map(|(id, _)| id.as_u32());
                            b_id.cmp(&a_id)
                        })
                        .then_with(|| a.children().len().cmp(&b.children().len()))
                        .then_with(|| {
                            let a_first = a.children().first().map(|c| c.edge());
                            let b_first = b.children().first().map(|c| c.edge());
                            b_first.cmp(&a_first)
                        })
                }
                _ => std::cmp::Ordering::Equal,
            })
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

        let exact_trie = ctx.exact();
        let mut ranked: Vec<Suggestion> = Vec::with_capacity(raw_matches.len());
        for (id, cmd, match_bonus) in raw_matches {
            if self.config.strict_dir
                && exact_trie
                    .and_then(|exact| DirTree::find_trie_stats(exact, cmd, id))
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
}

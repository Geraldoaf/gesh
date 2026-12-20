use crate::fxhash::FxHashSet;
use crate::interner::{CmdId, CommandInterner};
use std::collections::BTreeMap;

/// Inverted token index for fallback fuzzy matching when prefix trie search returns `< max_results`.
#[derive(Debug, Default, Clone)]
pub struct FuzzyIndex {
    index: BTreeMap<Box<str>, Vec<CmdId>>,
    indexed_ids: Vec<bool>,
    scratch_lower: String,
}

impl FuzzyIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Indexes a command once per unique [`CmdId`].
    pub fn index_command(&mut self, id: CmdId, cmd: &str) {
        let idx = id.as_u32() as usize;
        if idx < self.indexed_ids.len() && self.indexed_ids[idx] {
            return;
        }
        if idx >= self.indexed_ids.len() {
            self.indexed_ids.resize(idx + 1, false);
        }
        self.indexed_ids[idx] = true;

        for raw_tok in split_tokens(cmd) {
            if raw_tok.is_empty() {
                continue;
            }
            self.scratch_lower.clear();
            push_lowercase(&mut self.scratch_lower, raw_tok);

            if let Some(list) = self.index.get_mut(self.scratch_lower.as_str()) {
                if list.last() != Some(&id) {
                    list.push(id);
                }
            } else {
                self.index
                    .insert(self.scratch_lower.as_str().into(), vec![id]);
            }
        }
    }

    /// Searches commands matching all query tokens (prefix per token).
    ///
    /// Returns `(CmdId, cmd_str, match_bonus)` excluding `already_seen` and `query` itself.
    pub(crate) fn search<'a>(
        &self,
        query: &str,
        interner: &'a CommandInterner,
        already_seen: &FxHashSet<CmdId>,
    ) -> Vec<(CmdId, &'a str, f64)> {
        let q_tokens = tokenize_lowercase(query);
        if q_tokens.is_empty() {
            return Vec::new();
        }
        if q_tokens.len() == 1 && q_tokens[0].chars().count() < 3 {
            return Vec::new();
        }

        // Find the query token with the smallest total posting count to minimize candidate scans.
        let mut best_qt_buckets: Vec<&[CmdId]> = Vec::new();
        let mut min_total = usize::MAX;

        for qt in &q_tokens {
            let mut buckets: Vec<&[CmdId]> = Vec::new();
            let mut total = 0usize;
            // Prefix range scan: BTreeMap keys are sorted, so every key starting
            // with `qt` is contiguous beginning at the first key >= `qt`.
            for (tok, ids) in self.index.range::<str, _>((
                std::ops::Bound::Included(qt.as_str()),
                std::ops::Bound::Unbounded,
            )) {
                if !tok.starts_with(qt.as_str()) {
                    break;
                }
                total += ids.len();
                buckets.push(ids.as_slice());
            }
            if total == 0 {
                return Vec::new();
            }
            if total < min_total {
                min_total = total;
                best_qt_buckets = buckets;
            }
        }

        let mut visited_candidates =
            FxHashSet::with_capacity_and_hasher(min_total.min(1024), Default::default());
        let mut cmd_tokens_buf: Vec<String> = Vec::with_capacity(16);
        let mut matches = Vec::new();

        for bucket in best_qt_buckets {
            for &id in bucket {
                if already_seen.contains(&id) || !visited_candidates.insert(id) {
                    continue;
                }
                let cmd = interner.get(id);
                if cmd == query {
                    continue;
                }

                tokenize_lowercase_into(cmd, &mut cmd_tokens_buf);
                if let Some(bonus) = score_token_match(&q_tokens, &cmd_tokens_buf) {
                    matches.push((id, cmd, bonus));
                }
            }
        }

        matches
    }
}

#[inline]
fn is_token_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '/' | '-' | '_')
}

#[inline]
fn split_tokens(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_token_delim).filter(|t| !t.is_empty())
}

#[inline]
fn push_lowercase(out: &mut String, s: &str) {
    if s.is_ascii() {
        out.push_str(s);
        out.make_ascii_lowercase();
    } else {
        for ch in s.chars() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
}

fn tokenize_lowercase(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    tokenize_lowercase_into(s, &mut out);
    out
}

fn tokenize_lowercase_into(s: &str, out: &mut Vec<String>) {
    out.clear();
    for raw in split_tokens(s) {
        let mut lower = String::with_capacity(raw.len());
        push_lowercase(&mut lower, raw);
        out.push(lower);
    }
}

fn score_token_match(q_tokens: &[String], cmd_tokens: &[String]) -> Option<f64> {
    if cmd_tokens.is_empty() {
        return None;
    }

    let mut quality_sum = 0.0f64;
    let mut prev_pos: Option<usize> = None;
    let mut in_order = true;

    for qt in q_tokens {
        let mut best_for_qt = 0.0f64;
        let mut first_in_order_pos: Option<usize> = None;
        let mut any_match_pos: Option<usize> = None;

        for (pos, ctok) in cmd_tokens.iter().enumerate() {
            let q_score = if ctok == qt {
                1.0
            } else if ctok.starts_with(qt.as_str()) {
                0.85
            } else {
                continue;
            };

            if any_match_pos.is_none() || q_score > best_for_qt {
                any_match_pos = Some(pos);
                best_for_qt = q_score;
            }
            if first_in_order_pos.is_none() && prev_pos.is_none_or(|p| pos > p) {
                first_in_order_pos = Some(pos);
            }
        }

        any_match_pos?;
        quality_sum += best_for_qt;

        if let Some(ordered_pos) = first_in_order_pos {
            prev_pos = Some(ordered_pos);
        } else {
            in_order = false;
        }
    }

    let avg_quality = quality_sum / (q_tokens.len() as f64);
    let order_bonus = if in_order { 0.35 } else { 0.0 };
    let anchor_bonus = if cmd_tokens[0].starts_with(q_tokens[0].as_str()) {
        0.10
    } else {
        0.0
    };

    Some(1.0 + 0.25 * avg_quality + order_bonus + anchor_bonus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matches_split_path_tokens_and_respects_order() {
        let mut interner = CommandInterner::new();
        let mut fuzzy = FuzzyIndex::new();

        let id1 = interner.intern("cd Documentos/Projetos/ble");
        let id2 = interner.intern("cargo test -p gesh-engine");
        let id3 = interner.intern("ble_docs cd_helper");

        fuzzy.index_command(id1, interner.get(id1));
        fuzzy.index_command(id1, interner.get(id1)); // idempotent
        fuzzy.index_command(id2, interner.get(id2));
        fuzzy.index_command(id3, interner.get(id3));

        let seen = FxHashSet::default();
        let res = fuzzy.search("cd ble", &interner, &seen);
        let cd_ble = res.iter().find(|(id, _, _)| *id == id1).unwrap();
        let reversed = res.iter().find(|(id, _, _)| *id == id3).unwrap();
        assert!(
            cd_ble.2 > reversed.2,
            "in-order match should get higher bonus"
        );
        assert!(!res.iter().any(|(id, _, _)| *id == id2));

        let res2 = fuzzy.search("cargo eng", &interner, &seen);
        assert_eq!(res2.len(), 1);
        assert_eq!(res2[0].0, id2);
    }

    #[test]
    fn fuzzy_rejects_short_single_tokens_and_midword_substring_noise() {
        let mut interner = CommandInterner::new();
        let mut fuzzy = FuzzyIndex::new();

        let bashrc_id =
            interner.intern("echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.bashrc");
        let cargo_id = interner.intern("cargo test -p gesh-engine");
        fuzzy.index_command(bashrc_id, interner.get(bashrc_id));
        fuzzy.index_command(cargo_id, interner.get(cargo_id));

        let seen = FxHashSet::default();
        assert!(fuzzy.search("c", &interner, &seen).is_empty());
        assert!(fuzzy.search("ca", &interner, &seen).is_empty());
        assert!(fuzzy.search("cal", &interner, &seen).is_empty());
        let hits = fuzzy.search("car", &interner, &seen);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, cargo_id);
    }
}

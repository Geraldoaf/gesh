use crate::fxhash::FxHashMap;
use crate::history_list::CommandStats;
use crate::interner::{CmdId, CommandInterner};

pub(crate) type TransitionMap = FxHashMap<CmdId, Vec<(CmdId, CommandStats)>>;

/// First-order Markov command transition table (directory-scoped and global).
#[derive(Debug, Default, Clone)]
pub struct MarkovTable {
    global: TransitionMap,
    by_dir: FxHashMap<Box<str>, TransitionMap>,
}

impl MarkovTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a transition `prev_id -> next_id` in both global and `pwd`-scoped tables.
    pub fn record(&mut self, pwd: &str, prev_id: CmdId, next_id: CmdId, ts: u64, exit_code: i32) {
        Self::upsert_record(
            self.global.entry(prev_id).or_default(),
            next_id,
            ts,
            exit_code,
        );
        if !pwd.is_empty() {
            let dir_map = if let Some(m) = self.by_dir.get_mut(pwd) {
                m
            } else {
                self.by_dir.entry(pwd.into()).or_default()
            };
            Self::upsert_record(dir_map.entry(prev_id).or_default(), next_id, ts, exit_code);
        }
    }

    /// Inserts consolidated transition stats into the global table (used by snapshot v3 load).
    pub fn insert_global_stats(&mut self, prev_id: CmdId, next_id: CmdId, stats: CommandStats) {
        Self::upsert_stats(self.global.entry(prev_id).or_default(), next_id, stats);
    }

    /// Inserts consolidated transition stats into the directory-scoped table (used by snapshot v3 load).
    pub fn insert_dir_stats(
        &mut self,
        pwd: &str,
        prev_id: CmdId,
        next_id: CmdId,
        stats: CommandStats,
    ) {
        if pwd.is_empty() {
            return;
        }
        let dir_map = if let Some(m) = self.by_dir.get_mut(pwd) {
            m
        } else {
            self.by_dir.entry(pwd.into()).or_default()
        };
        Self::upsert_stats(dir_map.entry(prev_id).or_default(), next_id, stats);
    }

    /// Queries matching transitions after `prev_id` filtered by `prefix_filter`.
    ///
    /// Returns `(next_id, stats, next_cmd, is_dir_scoped)`.
    pub fn query<'a>(
        &'a self,
        pwd: &str,
        prev_id: CmdId,
        prefix_filter: &str,
        interner: &'a CommandInterner,
    ) -> Vec<(CmdId, CommandStats, &'a str, bool)> {
        let mut out = Vec::new();
        self.for_each_match(
            pwd,
            prev_id,
            prefix_filter,
            interner,
            |id, stats, cmd, is_dir| {
                out.push((id, stats, cmd, is_dir));
            },
        );
        out
    }

    /// Zero-allocation visitor over transitions following `prev_id` matching `prefix_filter`.
    pub fn for_each_match<'a>(
        &'a self,
        pwd: &str,
        prev_id: CmdId,
        prefix_filter: &str,
        interner: &'a CommandInterner,
        mut f: impl FnMut(CmdId, CommandStats, &'a str, bool),
    ) {
        if !pwd.is_empty() {
            if let Some(dir_map) = self.by_dir.get(pwd) {
                if let Some(entries) = dir_map.get(&prev_id) {
                    for &(next_id, stats) in entries {
                        let cmd = interner.get(next_id);
                        if cmd.starts_with(prefix_filter) && cmd != prefix_filter {
                            f(next_id, stats, cmd, true);
                        }
                    }
                }
            }
        }

        if let Some(entries) = self.global.get(&prev_id) {
            for &(next_id, stats) in entries {
                let cmd = interner.get(next_id);
                if cmd.starts_with(prefix_filter) && cmd != prefix_filter {
                    f(next_id, stats, cmd, false);
                }
            }
        }
    }

    pub fn global_transition_count(&self) -> usize {
        self.global.values().map(Vec::len).sum()
    }

    pub fn dir_group_count(&self) -> usize {
        self.by_dir.len()
    }

    pub fn dir_transition_count(&self) -> usize {
        self.by_dir
            .values()
            .flat_map(|m| m.values())
            .map(Vec::len)
            .sum()
    }

    pub fn for_each_global(&self, mut f: impl FnMut(CmdId, CmdId, CommandStats)) {
        for (&prev_id, list) in &self.global {
            for &(next_id, stats) in list {
                f(prev_id, next_id, stats);
            }
        }
    }

    pub fn for_each_dir(&self, mut f: impl FnMut(&str, CmdId, CmdId, CommandStats)) {
        for (pwd, dir_map) in &self.by_dir {
            for (&prev_id, list) in dir_map {
                for &(next_id, stats) in list {
                    f(pwd, prev_id, next_id, stats);
                }
            }
        }
    }

    /// Visits each non-empty directory Markov group `(pwd, entries)`.
    pub(crate) fn for_each_dir_group<'a>(&'a self, mut f: impl FnMut(&'a str, &'a TransitionMap)) {
        for (pwd, dir_map) in &self.by_dir {
            if !dir_map.is_empty() {
                f(pwd, dir_map);
            }
        }
    }

    fn upsert_record(
        list: &mut Vec<(CmdId, CommandStats)>,
        next_id: CmdId,
        ts: u64,
        exit_code: i32,
    ) {
        for (id, stats) in list.iter_mut() {
            if *id == next_id {
                stats.record(ts, exit_code);
                return;
            }
        }
        list.push((next_id, CommandStats::new(ts, exit_code)));
    }

    fn upsert_stats(list: &mut Vec<(CmdId, CommandStats)>, next_id: CmdId, stats: CommandStats) {
        for (id, existing) in list.iter_mut() {
            if *id == next_id {
                existing.count = existing.count.saturating_add(stats.count);
                if stats.last_used >= existing.last_used {
                    existing.last_used = stats.last_used;
                    existing.last_exit_code = stats.last_exit_code;
                }
                return;
            }
        }
        list.push((next_id, stats));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_queries_dir_and_global_transitions() {
        let mut interner = CommandInterner::new();
        let mut markov = MarkovTable::new();

        let add = interner.intern("git add .");
        let commit = interner.intern("git commit -m fix");
        let status = interner.intern("git status");
        let cargo = interner.intern("cargo test");

        markov.record("/proj/a", add, commit, 100, 0);
        markov.record("/proj/a", add, commit, 200, 0);
        markov.record("/proj/b", add, status, 300, 0);
        markov.record("/proj/b", add, cargo, 400, 0);

        assert_eq!(markov.global_transition_count(), 3);
        assert_eq!(markov.dir_transition_count(), 3);

        let hits_a = markov.query("/proj/a", add, "git ", &interner);
        assert!(hits_a
            .iter()
            .any(|&(id, s, _, is_dir)| id == commit && s.count == 2 && is_dir));
        assert!(hits_a
            .iter()
            .any(|&(id, _, _, is_dir)| id == status && !is_dir));
        assert!(!hits_a.iter().any(|&(id, _, _, _)| id == cargo));
    }
}

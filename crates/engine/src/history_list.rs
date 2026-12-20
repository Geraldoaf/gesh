use crate::interner::CmdId;
use serde::{Deserialize, Serialize};

/// Estatísticas associadas a um comando em um determinado contexto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandStats {
    pub count: u32,
    pub last_used: u64,
    pub last_exit_code: i32,
}

impl CommandStats {
    pub fn new(ts: u64, exit_code: i32) -> Self {
        Self {
            count: 1,
            last_used: ts,
            last_exit_code: exit_code,
        }
    }

    pub fn record(&mut self, ts: u64, exit_code: i32) {
        self.count = self.count.saturating_add(1);
        if ts >= self.last_used {
            self.last_used = ts;
            self.last_exit_code = exit_code;
        }
    }

    pub fn merge(&mut self, other: CommandStats) {
        self.count = self.count.saturating_add(other.count);
        if other.last_used >= self.last_used {
            self.last_used = other.last_used;
            self.last_exit_code = other.last_exit_code;
        }
    }
}

/// Lista contígua de comandos ordenada em ordem crescente de `last_used`
/// (mais antigo no índice `0`, mais recente no final).
///
/// Iterar com [`HistoryList::iter_mru`] percorre do mais recente para o mais antigo (MRU),
/// como no Fish e no Zsh, mantendo excelente localidade de cache.
#[derive(Debug, Default, Clone)]
pub struct HistoryList {
    entries: Vec<(CmdId, CommandStats)>,
}

impl HistoryList {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Busca as estatísticas de um comando pelo `CmdId` (do mais recente para o mais antigo).
    #[inline]
    pub fn get(&self, id: CmdId) -> Option<CommandStats> {
        self.entries
            .iter()
            .rev()
            .find_map(|&(entry_id, stats)| (entry_id == id).then_some(stats))
    }

    /// Registra uma execução de `id` no timestamp `ts` e mantém a ordenação crescente por `last_used`.
    pub fn record(&mut self, id: CmdId, ts: u64, exit_code: i32) {
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|&(entry_id, _)| entry_id == id)
        {
            self.entries[pos].1.record(ts, exit_code);
            self.reposition_up(pos);
        } else {
            self.insert_sorted(id, CommandStats::new(ts, exit_code));
        }
    }

    /// Insere ou substitui as estatísticas de `id`, mantendo a ordenação crescente por `last_used`.
    pub fn insert_stats(&mut self, id: CmdId, stats: CommandStats) {
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|&(entry_id, _)| entry_id == id)
        {
            let old_ts = self.entries[pos].1.last_used;
            self.entries[pos].1 = stats;
            if stats.last_used > old_ts {
                self.reposition_up(pos);
            } else if stats.last_used < old_ts {
                self.reposition_down(pos);
            }
        } else {
            self.insert_sorted(id, stats);
        }
    }

    /// Mescla estatísticas com uma entrada existente (ou insere se não existir),
    /// mantendo a ordenação crescente por `last_used`.
    pub fn merge_stats(&mut self, id: CmdId, stats: CommandStats) {
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|&(entry_id, _)| entry_id == id)
        {
            self.entries[pos].1.merge(stats);
            self.reposition_up(pos);
        } else {
            self.insert_sorted(id, stats);
        }
    }

    /// Itera sobre as entradas em ordem MRU (mais recente primeiro).
    #[inline]
    pub fn iter_mru(&self) -> impl Iterator<Item = (CmdId, CommandStats)> + '_ {
        self.entries.iter().rev().copied()
    }

    /// Executa `f` para cada entrada em ordem MRU (mais recente primeiro).
    #[inline]
    pub fn for_each_entry(&self, mut f: impl FnMut(CmdId, CommandStats)) {
        for &(id, stats) in self.entries.iter().rev() {
            f(id, stats);
        }
    }

    fn insert_sorted(&mut self, id: CmdId, stats: CommandStats) {
        if self
            .entries
            .last()
            .is_none_or(|&(_, last)| stats.last_used >= last.last_used)
        {
            self.entries.push((id, stats));
        } else {
            // Inserção após todas as entradas com last_used <= stats.last_used.
            let pos = self
                .entries
                .partition_point(|&(_, s)| s.last_used <= stats.last_used);
            self.entries.insert(pos, (id, stats));
        }
    }

    fn reposition_up(&mut self, pos: usize) {
        let len = self.entries.len();
        if pos + 1 >= len {
            return;
        }
        let ts = self.entries[pos].1.last_used;
        // Caminho rápido: virou o item mais recente (caso comum no shell).
        if ts >= self.entries[len - 1].1.last_used {
            self.entries[pos..].rotate_left(1);
            return;
        }
        let mut i = pos;
        while i + 1 < len && self.entries[i].1.last_used >= self.entries[i + 1].1.last_used {
            self.entries.swap(i, i + 1);
            i += 1;
        }
    }

    fn reposition_down(&mut self, pos: usize) {
        let mut i = pos;
        while i > 0 && self.entries[i - 1].1.last_used > self.entries[i].1.last_used {
            self.entries.swap(i - 1, i);
            i -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interner::CommandInterner;

    fn ids() -> (CmdId, CmdId, CmdId) {
        let mut interner = CommandInterner::new();
        (
            interner.intern("git status"),
            interner.intern("cargo test"),
            interner.intern("ls -la"),
        )
    }

    #[test]
    fn record_maintains_mru_order() {
        let (a, b, c) = ids();
        let mut list = HistoryList::new();
        list.record(a, 10, 0);
        list.record(b, 20, 0);
        list.record(c, 30, 0);

        let order: Vec<CmdId> = list.iter_mru().map(|(id, _)| id).collect();
        assert_eq!(order, vec![c, b, a]);

        // Reexecutar `a` com timestamp mais recente move para o topo do MRU.
        list.record(a, 40, 0);
        let order: Vec<CmdId> = list.iter_mru().map(|(id, _)| id).collect();
        assert_eq!(order, vec![a, c, b]);
        assert_eq!(list.get(a).unwrap().count, 2);
    }

    #[test]
    fn out_of_order_timestamps_stay_sorted() {
        let (a, b, c) = ids();
        let mut list = HistoryList::new();
        list.record(c, 30, 0);
        list.record(a, 10, 0);
        list.record(b, 20, 0);

        let order: Vec<CmdId> = list.iter_mru().map(|(id, _)| id).collect();
        assert_eq!(order, vec![c, b, a]);

        // Timestamp intermediário em `a` reposiciona entre `c` e `b`.
        list.record(a, 25, 0);
        let order: Vec<CmdId> = list.iter_mru().map(|(id, _)| id).collect();
        assert_eq!(order, vec![c, a, b]);
    }

    #[test]
    fn merge_stats_combines_counts_and_keeps_latest_timestamp() {
        let (a, b, _) = ids();
        let mut list = HistoryList::new();
        list.insert_stats(
            a,
            CommandStats {
                count: 2,
                last_used: 10,
                last_exit_code: 0,
            },
        );
        list.insert_stats(
            b,
            CommandStats {
                count: 1,
                last_used: 20,
                last_exit_code: 0,
            },
        );
        list.merge_stats(
            a,
            CommandStats {
                count: 3,
                last_used: 50,
                last_exit_code: 1,
            },
        );

        let stats = list.get(a).unwrap();
        assert_eq!(stats.count, 5);
        assert_eq!(stats.last_used, 50);
        assert_eq!(stats.last_exit_code, 1);

        let order: Vec<CmdId> = list.iter_mru().map(|(id, _)| id).collect();
        assert_eq!(order, vec![a, b]);
    }

    #[test]
    fn insert_stats_can_move_entry_down() {
        let (a, b, c) = ids();
        let mut list = HistoryList::new();
        list.record(a, 10, 0);
        list.record(b, 20, 0);
        list.record(c, 30, 0);

        list.insert_stats(
            c,
            CommandStats {
                count: 1,
                last_used: 5,
                last_exit_code: 0,
            },
        );
        let order: Vec<CmdId> = list.iter_mru().map(|(id, _)| id).collect();
        assert_eq!(order, vec![b, a, c]);
    }

    #[test]
    fn get_returns_none_for_missing_id() {
        let (a, b, _) = ids();
        let mut list = HistoryList::new();
        assert!(list.is_empty());
        list.record(a, 10, 0);
        assert_eq!(list.len(), 1);
        assert!(list.get(b).is_none());
        assert_eq!(list.get(a).unwrap().last_used, 10);
    }
}

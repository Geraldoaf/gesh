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
}

/// Nó interno da Radix Tree (Patricia Trie) comprimida sobre UTF-8.
#[derive(Debug, Default, Clone)]
pub struct RadixNode {
    /// Segmento de texto armazenado na aresta que leva até este nó.
    edge: String,
    /// Presente quando este nó representa um comando completo.
    entry: Option<(CmdId, CommandStats)>,
    /// Máximo de `count` em toda a subárvore enraizada neste nó (inclusive).
    subtree_max_count: u32,
    /// Máximo de `last_used` em toda a subárvore enraizada neste nó (inclusive).
    subtree_max_last_used: u64,
    /// Filhos ordenados (pequeno fan-out típico em comandos de shell → Vec é cache-friendly).
    children: Vec<RadixNode>,
}

impl RadixNode {
    #[inline]
    pub fn edge(&self) -> &str {
        &self.edge
    }

    #[inline]
    pub fn entry(&self) -> Option<(CmdId, CommandStats)> {
        self.entry
    }

    #[inline]
    pub fn subtree_max_count(&self) -> u32 {
        self.subtree_max_count
    }

    #[inline]
    pub fn subtree_max_last_used(&self) -> u64 {
        self.subtree_max_last_used
    }

    #[inline]
    pub fn children(&self) -> &[RadixNode] {
        &self.children
    }

    #[inline]
    fn update_subtree_max(&mut self, stats: CommandStats) {
        self.subtree_max_count = self.subtree_max_count.max(stats.count);
        self.subtree_max_last_used = self.subtree_max_last_used.max(stats.last_used);
    }

    fn recompute_subtree_max(&mut self) {
        let mut max_count = self.entry.map_or(0, |(_, s)| s.count);
        let mut max_last_used = self.entry.map_or(0, |(_, s)| s.last_used);
        for child in &self.children {
            max_count = max_count.max(child.subtree_max_count);
            max_last_used = max_last_used.max(child.subtree_max_last_used);
        }
        self.subtree_max_count = max_count;
        self.subtree_max_last_used = max_last_used;
    }
}

#[derive(Clone, Copy)]
enum UpsertOp {
    Record { ts: u64, exit_code: i32 },
    SetStats(CommandStats),
}

impl UpsertOp {
    #[inline]
    fn into_stats(self) -> CommandStats {
        match self {
            Self::Record { ts, exit_code } => CommandStats::new(ts, exit_code),
            Self::SetStats(stats) => stats,
        }
    }
}

/// Radix Tree para busca de prefixo em O(|prefix|).
#[derive(Debug, Default, Clone)]
pub struct RadixTrie {
    root: RadixNode,
    len: usize,
}

impl RadixTrie {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Insere ou atualiza as estatísticas de um comando na Radix Tree.
    pub fn insert(&mut self, key: &str, id: CmdId, ts: u64, exit_code: i32) {
        if key.is_empty() {
            return;
        }
        let is_new = Self::upsert_into(&mut self.root, key, id, UpsertOp::Record { ts, exit_code });
        if is_new {
            self.len += 1;
        }
    }

    /// Insere ou substitui estatísticas já consolidadas para um comando.
    pub fn insert_stats(&mut self, key: &str, id: CmdId, stats: CommandStats) {
        if key.is_empty() {
            return;
        }
        let is_new = Self::upsert_into(&mut self.root, key, id, UpsertOp::SetStats(stats));
        if is_new {
            self.len += 1;
        }
    }

    fn upsert_into(node: &mut RadixNode, rem: &str, id: CmdId, op: UpsertOp) -> bool {
        if rem.is_empty() {
            return match &mut node.entry {
                Some((existing_id, existing_stats)) => {
                    *existing_id = id;
                    match op {
                        UpsertOp::Record { ts, exit_code } => {
                            existing_stats.record(ts, exit_code);
                            let updated = *existing_stats;
                            node.update_subtree_max(updated);
                        }
                        UpsertOp::SetStats(stats) => {
                            *existing_stats = stats;
                            node.recompute_subtree_max();
                        }
                    }
                    false
                }
                None => {
                    let stats = op.into_stats();
                    node.entry = Some((id, stats));
                    node.update_subtree_max(stats);
                    true
                }
            };
        }

        for idx in 0..node.children.len() {
            let lcp = common_prefix_len(&node.children[idx].edge, rem);
            if lcp == 0 {
                continue;
            }

            let edge_len = node.children[idx].edge.len();
            if lcp == edge_len {
                // O prefixo cobre toda a aresta do filho → desce recursivamente.
                let is_new = Self::upsert_into(&mut node.children[idx], &rem[lcp..], id, op);
                if !is_new && matches!(op, UpsertOp::SetStats(_)) {
                    node.recompute_subtree_max();
                } else {
                    let child_max_count = node.children[idx].subtree_max_count;
                    let child_max_last_used = node.children[idx].subtree_max_last_used;
                    node.subtree_max_count = node.subtree_max_count.max(child_max_count);
                    node.subtree_max_last_used =
                        node.subtree_max_last_used.max(child_max_last_used);
                }
                return is_new;
            }

            // Divide a aresta do filho em `prefix` (lcp) e `suffix` (edge[lcp..]).
            let mut old_child = std::mem::take(&mut node.children[idx]);
            let shared = old_child.edge[..lcp].to_string();
            old_child.edge = old_child.edge[lcp..].to_string();

            let stats = op.into_stats();
            let split_max_count = old_child.subtree_max_count.max(stats.count);
            let split_max_last_used = old_child.subtree_max_last_used.max(stats.last_used);

            let mut split_node = RadixNode {
                edge: shared,
                entry: None,
                subtree_max_count: split_max_count,
                subtree_max_last_used: split_max_last_used,
                children: vec![old_child],
            };

            let rem_suffix = &rem[lcp..];
            if rem_suffix.is_empty() {
                split_node.entry = Some((id, stats));
            } else {
                split_node.children.push(RadixNode {
                    edge: rem_suffix.to_string(),
                    entry: Some((id, stats)),
                    subtree_max_count: stats.count,
                    subtree_max_last_used: stats.last_used,
                    children: Vec::new(),
                });
            }

            node.children[idx] = split_node;
            node.subtree_max_count = node.subtree_max_count.max(split_max_count);
            node.subtree_max_last_used = node.subtree_max_last_used.max(split_max_last_used);
            return true;
        }

        // Nenhum filho compartilha prefixo → cria nova folha.
        let stats = op.into_stats();
        node.children.push(RadixNode {
            edge: rem.to_string(),
            entry: Some((id, stats)),
            subtree_max_count: stats.count,
            subtree_max_last_used: stats.last_used,
            children: Vec::new(),
        });
        node.update_subtree_max(stats);
        true
    }

    /// Localiza o nó raiz da subárvore cujo conjunto de comandos inicia com `prefix`.
    /// Se `prefix` terminar no meio de uma aresta, retorna o nó filho correspondente.
    pub fn find_prefix_root(&self, prefix: &str) -> Option<&RadixNode> {
        let mut node = &self.root;
        let mut rem = prefix;

        loop {
            if rem.is_empty() {
                return Some(node);
            }

            let mut matched = None;
            for child in &node.children {
                let lcp = common_prefix_len(&child.edge, rem);
                if lcp == 0 {
                    continue;
                }
                if lcp == rem.len() {
                    return Some(child);
                } else if lcp == child.edge.len() {
                    matched = Some((child, &rem[lcp..]));
                    break;
                } else {
                    return None;
                }
            }

            match matched {
                Some((next_node, next_rem)) => {
                    node = next_node;
                    rem = next_rem;
                }
                None => return None,
            }
        }
    }

    /// Percorre todas as entradas armazenadas na trie.
    pub fn for_each_entry(&self, mut f: impl FnMut(CmdId, CommandStats)) {
        Self::walk_entries(&self.root, &mut f);
    }

    /// Coleta todos os `(CmdId, CommandStats)` cujo comando inicia com `prefix`.
    pub fn query_prefix_ids(&self, prefix: &str) -> Vec<(CmdId, CommandStats)> {
        let mut out = Vec::new();
        if let Some(root) = self.find_prefix_root(prefix) {
            Self::walk_entries(root, &mut |id, stats| out.push((id, stats)));
        }
        out
    }

    fn walk_entries(node: &RadixNode, f: &mut impl FnMut(CmdId, CommandStats)) {
        if let Some((id, stats)) = node.entry {
            f(id, stats);
        }
        for child in &node.children {
            Self::walk_entries(child, f);
        }
    }
}

/// Comprimento em bytes do maior prefixo comum respeitando fronteiras UTF-8.
fn common_prefix_len(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    match (ab.first(), bb.first()) {
        (Some(x), Some(y)) if x == y => {}
        _ => return 0,
    }

    let min_len = ab.len().min(bb.len());
    let mut len = 1;
    while len < min_len && ab[len] == bb[len] {
        len += 1;
    }

    // Recua no máximo 3 bytes caso o corte ocorra no meio de um escalar UTF-8 multi-byte.
    while !a.is_char_boundary(len) {
        len -= 1;
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interner::CommandInterner;

    fn assert_subtree_invariants(node: &RadixNode) {
        let mut expected_count = node.entry.map_or(0, |(_, s)| s.count);
        let mut expected_last = node.entry.map_or(0, |(_, s)| s.last_used);
        for child in &node.children {
            assert_subtree_invariants(child);
            expected_count = expected_count.max(child.subtree_max_count);
            expected_last = expected_last.max(child.subtree_max_last_used);
        }
        assert_eq!(node.subtree_max_count, expected_count);
        assert_eq!(node.subtree_max_last_used, expected_last);
    }

    #[test]
    fn insert_and_prefix_query() {
        let mut interner = CommandInterner::new();
        let mut trie = RadixTrie::new();

        let c1 = "cd Documentos/Projetos/ble";
        let c2 = "cd Documentos/Projetos/app";
        let c3 = "cd /tmp";
        let c4 = "cargo test";

        let id1 = interner.intern(c1);
        let id2 = interner.intern(c2);
        let id3 = interner.intern(c3);
        let id4 = interner.intern(c4);

        trie.insert(c1, id1, 100, 0);
        trie.insert(c2, id2, 200, 0);
        trie.insert(c1, id1, 300, 0);
        trie.insert(c3, id3, 150, 0);
        trie.insert(c4, id4, 250, 0);

        assert_eq!(trie.len(), 4);
        assert_subtree_invariants(&trie.root);

        let cds = trie.query_prefix_ids("cd Doc");
        assert_eq!(cds.len(), 2);
        let ble = cds.iter().find(|(id, _)| *id == id1).unwrap();
        assert_eq!(ble.1.count, 2);
        assert_eq!(ble.1.last_used, 300);

        let all_cd = trie.query_prefix_ids("cd ");
        assert_eq!(all_cd.len(), 3);

        let cargo = trie.query_prefix_ids("car");
        assert_eq!(cargo.len(), 1);
        assert_eq!(interner.get(cargo[0].0), c4);

        assert!(trie.find_prefix_root("").is_some());
        assert!(trie.find_prefix_root("nonexistent").is_none());
    }

    #[test]
    fn utf8_safe_splitting() {
        let mut interner = CommandInterner::new();
        let mut trie = RadixTrie::new();
        let c1 = "echo olá mundo";
        let c2 = "echo olé";
        trie.insert(c1, interner.intern(c1), 10, 0);
        trie.insert(c2, interner.intern(c2), 20, 0);
        let res = trie.query_prefix_ids("echo ol");
        assert_eq!(res.len(), 2);
        assert_subtree_invariants(&trie.root);
    }

    #[test]
    fn common_prefix_len_edge_cases() {
        assert_eq!(common_prefix_len("", ""), 0);
        assert_eq!(common_prefix_len("", "abc"), 0);
        assert_eq!(common_prefix_len("abc", "def"), 0);
        assert_eq!(common_prefix_len("á", "é"), 0);
        assert_eq!(common_prefix_len("😀a", "😁b"), 0);
        assert_eq!(common_prefix_len("olá", "olé"), 2);
        assert_eq!(common_prefix_len("cargo", "cargo test"), 5);
    }

    #[test]
    fn subtree_max_invariant_on_splits_and_stats() {
        let mut interner = CommandInterner::new();
        let mut trie = RadixTrie::new();

        // Insert a long key with high count/timestamp first, then split its edge with a shorter/newer key.
        let k_long = "git checkout -b feature/alpha";
        let id_long = interner.intern(k_long);
        trie.insert_stats(
            k_long,
            id_long,
            CommandStats {
                count: 50,
                last_used: 900,
                last_exit_code: 0,
            },
        );

        let k_mid = "git checkout";
        let id_mid = interner.intern(k_mid);
        trie.insert_stats(
            k_mid,
            id_mid,
            CommandStats {
                count: 10,
                last_used: 1200,
                last_exit_code: 0,
            },
        );

        let k_other = "git commit -m fix";
        let id_other = interner.intern(k_other);
        trie.insert_stats(
            k_other,
            id_other,
            CommandStats {
                count: 5,
                last_used: 1500,
                last_exit_code: 1,
            },
        );

        assert_subtree_invariants(&trie.root);
        let git_root = trie.find_prefix_root("git c").unwrap();
        assert_eq!(git_root.subtree_max_count(), 50);
        assert_eq!(git_root.subtree_max_last_used(), 1500);

        // Overwrite existing stats with smaller values and ensure subtree max updates accurately.
        trie.insert_stats(
            k_long,
            id_long,
            CommandStats {
                count: 2,
                last_used: 100,
                last_exit_code: 0,
            },
        );
        assert_subtree_invariants(&trie.root);
        assert_eq!(
            trie.find_prefix_root("git c").unwrap().subtree_max_count(),
            10
        );
    }
}

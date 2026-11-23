use crate::interner::CommandInterner;
use crate::radix::{CommandStats, RadixTrie};
use std::collections::HashMap;
use std::path::{Component, Path};

/// Nó da árvore de diretórios: cada segmento de caminho tem sua própria RadixTrie de comandos.
#[derive(Debug, Default)]
struct DirNode {
    trie: RadixTrie,
    children: HashMap<String, DirNode>,
}

/// Contexto de tries resolvido em uma única travessia de `pwd` sem alocações.
pub(crate) struct DirContext<'a> {
    exact: Option<&'a RadixTrie>,
    parent_node: Option<&'a DirNode>,
    self_name: Option<&'a str>,
}

impl<'a> DirContext<'a> {
    #[inline]
    pub fn exact(&self) -> Option<&'a RadixTrie> {
        self.exact
    }

    #[inline]
    pub fn parent(&self) -> Option<&'a RadixTrie> {
        self.parent_node.map(|n| &n.trie)
    }

    pub fn for_each_sibling(&self, mut f: impl FnMut(&'a RadixTrie)) {
        if let (Some(parent), Some(self_name)) = (self.parent_node, self.self_name) {
            for (name, sibling) in &parent.children {
                if name != self_name {
                    f(&sibling.trie);
                }
            }
        }
    }
}

/// Árvore de dois níveis:
/// - Nível 1: Hierarquia de diretórios ($PWD)
/// - Nível 2: RadixTrie de comandos internados por diretório + fallback global
#[derive(Debug, Default)]
pub struct DirTree {
    interner: CommandInterner,
    root: DirNode,
    global: RadixTrie,
}

impl DirTree {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub(crate) fn interner(&self) -> &CommandInterner {
        &self.interner
    }

    #[inline]
    pub(crate) fn global_trie(&self) -> &RadixTrie {
        &self.global
    }

    /// Resolve em uma única travessia o diretório exato, o diretório pai e seus irmãos, sem alocar.
    pub(crate) fn resolve_context<'a>(&'a self, pwd: &'a str) -> DirContext<'a> {
        let mut parent_node: Option<&DirNode> = None;
        let mut cur: Option<&DirNode> = Some(&self.root);
        let mut last_seg: Option<&'a str> = None;

        for comp in Path::new(pwd).components() {
            if let Component::Normal(os) = comp {
                if let Some(seg) = os.to_str() {
                    parent_node = cur;
                    cur = cur.and_then(|n| n.children.get(seg));
                    last_seg = Some(seg);
                }
            }
        }

        DirContext {
            exact: cur.map(|n| &n.trie),
            parent_node,
            self_name: last_seg,
        }
    }

    /// Registra a execução de um comando em um diretório específico (e também no índice global).
    pub fn record(&mut self, pwd: &str, cmd: &str, ts: u64, exit_code: i32) {
        let id = self.interner.intern(cmd);
        self.global.insert(cmd, id, ts, exit_code);

        if !pwd.is_empty() {
            let dir_node = Self::get_or_create_node(&mut self.root, pwd);
            dir_node.trie.insert(cmd, id, ts, exit_code);
        }
    }

    /// Registra apenas no índice global (usado p.ex. na importação do ~/.bash_history).
    pub fn record_global_only(&mut self, cmd: &str, ts: u64, exit_code: i32) {
        let id = self.interner.intern(cmd);
        self.global.insert(cmd, id, ts, exit_code);
    }

    /// Insere estatísticas consolidadas diretamente no índice global (sem duplicar em diretórios).
    pub fn insert_global_stats(&mut self, cmd: &str, stats: CommandStats) {
        let id = self.interner.intern(cmd);
        self.global.insert_stats(cmd, id, stats);
    }

    /// Insere estatísticas consolidadas apenas na trie do diretório especificado.
    pub fn insert_dir_only_stats(&mut self, pwd: &str, cmd: &str, stats: CommandStats) {
        if pwd.is_empty() {
            return;
        }
        let id = self.interner.intern(cmd);
        let dir_node = Self::get_or_create_node(&mut self.root, pwd);
        dir_node.trie.insert_stats(cmd, id, stats);
    }

    /// Itera sobre todos os comandos e estatísticas do índice global.
    pub fn for_each_global(&self, mut f: impl FnMut(&str, CommandStats)) {
        self.global.for_each_entry(|id, stats| {
            f(self.interner.get(id), stats);
        });
    }

    /// Itera sobre todos os pares `(pwd, cmd, stats)` armazenados por diretório.
    pub fn for_each_dir_entry(&self, mut f: impl FnMut(&str, &str, CommandStats)) {
        let mut path_buf = String::from("/");
        Self::walk_dir_entries(&self.root, &self.interner, &mut path_buf, &mut f);
    }

    /// Consulta comandos no diretório exato ($PWD).
    pub fn query_exact(&self, pwd: &str, prefix: &str) -> Vec<(String, CommandStats)> {
        let ctx = self.resolve_context(pwd);
        match ctx.exact() {
            Some(trie) => self.collect_trie_prefix(trie, prefix),
            None => Vec::new(),
        }
    }

    /// Consulta comandos no diretório pai e em diretórios irmãos (contexto próximo).
    pub fn query_nearby(&self, pwd: &str, prefix: &str) -> Vec<(String, CommandStats)> {
        let ctx = self.resolve_context(pwd);
        let mut out = match ctx.parent() {
            Some(trie) => self.collect_trie_prefix(trie, prefix),
            None => Vec::new(),
        };
        ctx.for_each_sibling(|sibling_trie| {
            for (id, stats) in sibling_trie.query_prefix_ids(prefix) {
                out.push((self.interner.get(id).to_string(), stats));
            }
        });
        out
    }

    /// Consulta comandos no histórico global.
    pub fn query_global(&self, prefix: &str) -> Vec<(String, CommandStats)> {
        self.collect_trie_prefix(&self.global, prefix)
    }

    pub fn global_len(&self) -> usize {
        self.global.len()
    }

    fn collect_trie_prefix(&self, trie: &RadixTrie, prefix: &str) -> Vec<(String, CommandStats)> {
        trie.query_prefix_ids(prefix)
            .into_iter()
            .map(|(id, stats)| (self.interner.get(id).to_string(), stats))
            .collect()
    }

    fn get_or_create_node<'a>(root: &'a mut DirNode, pwd: &str) -> &'a mut DirNode {
        let mut cur = root;
        for comp in Path::new(pwd).components() {
            if let Component::Normal(os) = comp {
                if let Some(seg) = os.to_str() {
                    if !cur.children.contains_key(seg) {
                        cur.children.insert(seg.to_owned(), DirNode::default());
                    }
                    cur = cur.children.get_mut(seg).unwrap();
                }
            }
        }
        cur
    }

    fn walk_dir_entries(
        node: &DirNode,
        interner: &CommandInterner,
        path_buf: &mut String,
        f: &mut impl FnMut(&str, &str, CommandStats),
    ) {
        if !node.trie.is_empty() {
            node.trie.for_each_entry(|id, stats| {
                f(path_buf.as_str(), interner.get(id), stats);
            });
        }
        for (name, child) in &node.children {
            let prev_len = path_buf.len();
            if path_buf.len() > 1 {
                path_buf.push('/');
            }
            path_buf.push_str(name);
            Self::walk_dir_entries(child, interner, path_buf, f);
            path_buf.truncate(prev_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_insert_and_iteration_roundtrip() {
        let mut tree = DirTree::new();
        tree.insert_global_stats(
            "cargo check",
            CommandStats {
                count: 4,
                last_used: 500,
                last_exit_code: 0,
            },
        );
        tree.insert_dir_only_stats(
            "/home/user/proj",
            "cargo test",
            CommandStats {
                count: 7,
                last_used: 700,
                last_exit_code: 0,
            },
        );

        assert_eq!(tree.global_len(), 1);
        let mut globals = Vec::new();
        tree.for_each_global(|cmd, stats| globals.push((cmd.to_string(), stats)));
        assert_eq!(globals.len(), 1);
        assert_eq!(globals[0].0, "cargo check");
        assert_eq!(globals[0].1.count, 4);

        let mut dirs = Vec::new();
        tree.for_each_dir_entry(|pwd, cmd, stats| {
            dirs.push((pwd.to_string(), cmd.to_string(), stats))
        });
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].0, "/home/user/proj");
        assert_eq!(dirs[0].1, "cargo test");
        assert_eq!(dirs[0].2.count, 7);
    }

    #[test]
    fn resolve_context_finds_exact_parent_and_siblings() {
        let mut tree = DirTree::new();
        tree.record("/ws/group/proj_a", "cargo test", 100, 0);
        tree.record("/ws/group/proj_b", "cargo build", 200, 0);
        tree.record("/ws/group", "ls -la", 150, 0);

        let exact = tree.query_exact("/ws/group/proj_a", "cargo");
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].0, "cargo test");

        let nearby = tree.query_nearby("/ws/group/proj_a", "");
        assert_eq!(nearby.len(), 2);

        // Missing leaf directory still sees parent & siblings.
        let nearby_unseen = tree.query_nearby("/ws/group/unseen", "cargo");
        assert_eq!(nearby_unseen.len(), 2);
    }
}

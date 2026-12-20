use crate::fxhash::FxHashMap;
use crate::interner::{CmdId, CommandInterner};
use crate::radix::{CommandStats, RadixTrie};
use std::path::{Component, Path};

/// Nó da arena de diretórios: cada segmento de caminho tem sua própria RadixTrie de comandos.
#[derive(Debug)]
struct DirNode {
    full_path: Box<str>,
    parent: Option<usize>,
    trie: RadixTrie,
    children: FxHashMap<Box<str>, usize>,
}

/// Contexto de tries resolvido via índice direto `by_path` (O(1)) ou travessia fallback.
pub(crate) struct DirContext<'a> {
    nodes: &'a [DirNode],
    exact_idx: Option<usize>,
    parent_idx: Option<usize>,
}

impl<'a> DirContext<'a> {
    #[inline]
    pub fn exact(&self) -> Option<&'a RadixTrie> {
        self.exact_idx.map(|idx| &self.nodes[idx].trie)
    }

    #[inline]
    pub fn parent(&self) -> Option<&'a RadixTrie> {
        self.parent_idx.map(|idx| &self.nodes[idx].trie)
    }

    pub fn for_each_sibling(&self, mut f: impl FnMut(&'a RadixTrie)) {
        if let Some(p_idx) = self.parent_idx {
            for &child_idx in self.nodes[p_idx].children.values() {
                if Some(child_idx) != self.exact_idx {
                    f(&self.nodes[child_idx].trie);
                }
            }
        }
    }
}

/// Árvore de dois níveis:
/// - Nível 1: Hierarquia de diretórios ($PWD) em arena + índice hash O(1) `by_path`
/// - Nível 2: RadixTrie de comandos internados por diretório + fallback global
#[derive(Debug)]
pub struct DirTree {
    interner: CommandInterner,
    nodes: Vec<DirNode>,
    by_path: FxHashMap<Box<str>, usize>,
    global: RadixTrie,
}

impl Default for DirTree {
    fn default() -> Self {
        Self::new()
    }
}

impl DirTree {
    pub fn new() -> Self {
        Self::from_interner(CommandInterner::new())
    }

    /// Constrói uma `DirTree` vazia reutilizando um [`CommandInterner`] pré-populado (ex.: Snapshot v3).
    pub fn from_interner(interner: CommandInterner) -> Self {
        let root_path: Box<str> = "/".into();
        let root = DirNode {
            full_path: root_path.clone(),
            parent: None,
            trie: RadixTrie::new(),
            children: FxHashMap::default(),
        };
        let mut by_path = FxHashMap::default();
        by_path.insert(root_path, 0);
        Self {
            interner,
            nodes: vec![root],
            by_path,
            global: RadixTrie::new(),
        }
    }

    #[inline]
    pub(crate) fn interner(&self) -> &CommandInterner {
        &self.interner
    }

    #[inline]
    pub(crate) fn interner_mut(&mut self) -> &mut CommandInterner {
        &mut self.interner
    }

    #[inline]
    pub(crate) fn global_trie(&self) -> &RadixTrie {
        &self.global
    }

    /// Resolve em O(1) via `by_path` quando `pwd` já existe na árvore; caso contrário,
    /// percorre os componentes para preservar exatamente `parent()` e `for_each_sibling()`.
    pub(crate) fn resolve_context(&self, pwd: &str) -> DirContext<'_> {
        if pwd.is_empty() {
            return DirContext {
                nodes: &self.nodes,
                exact_idx: None,
                parent_idx: None,
            };
        }
        let mut norm_buf = String::new();
        let norm = normalize_pwd(pwd, &mut norm_buf);

        if let Some(&idx) = self.by_path.get(norm) {
            return DirContext {
                nodes: &self.nodes,
                exact_idx: Some(idx),
                parent_idx: self.nodes[idx].parent,
            };
        }

        let mut parent_idx: Option<usize> = None;
        let mut cur_idx: Option<usize> = Some(0);
        for comp in Path::new(norm).components() {
            if let Component::Normal(os) = comp {
                if let Some(seg) = os.to_str() {
                    parent_idx = cur_idx;
                    cur_idx = cur_idx.and_then(|idx| self.nodes[idx].children.get(seg).copied());
                }
            }
        }

        DirContext {
            nodes: &self.nodes,
            exact_idx: cur_idx,
            parent_idx,
        }
    }

    /// Registra a execução de um comando em um diretório específico (e também no índice global).
    pub fn record(&mut self, pwd: &str, cmd: &str, ts: u64, exit_code: i32) {
        self.record_with_id(pwd, cmd, ts, exit_code);
    }

    /// Registra a execução de um comando e retorna seu [`CmdId`].
    pub(crate) fn record_with_id(
        &mut self,
        pwd: &str,
        cmd: &str,
        ts: u64,
        exit_code: i32,
    ) -> CmdId {
        let id = self.interner.intern(cmd);
        self.global.insert(cmd, id, ts, exit_code);

        if !pwd.is_empty() {
            let node_idx = self.ensure_dir(pwd);
            self.nodes[node_idx].trie.insert(cmd, id, ts, exit_code);
        }
        id
    }

    /// Registra apenas no índice global (usado p.ex. na importação do ~/.bash_history).
    pub fn record_global_only(&mut self, cmd: &str, ts: u64, exit_code: i32) {
        self.record_global_only_with_id(cmd, ts, exit_code);
    }

    /// Registra apenas no índice global e retorna o [`CmdId`].
    pub(crate) fn record_global_only_with_id(
        &mut self,
        cmd: &str,
        ts: u64,
        exit_code: i32,
    ) -> CmdId {
        let id = self.interner.intern(cmd);
        self.global.insert(cmd, id, ts, exit_code);
        id
    }

    /// Insere estatísticas consolidadas diretamente no índice global (sem duplicar em diretórios).
    pub fn insert_global_stats(&mut self, cmd: &str, stats: CommandStats) {
        let id = self.interner.intern(cmd);
        self.global.insert_stats(cmd, id, stats);
    }

    /// Insere estatísticas globais usando um [`CmdId`] já internado (Snapshot v3).
    pub fn insert_global_with_id(&mut self, id: CmdId, stats: CommandStats) {
        let cmd = self.interner.get(id);
        self.global.insert_stats(cmd, id, stats);
    }

    /// Insere estatísticas consolidadas apenas na trie do diretório especificado.
    pub fn insert_dir_only_stats(&mut self, pwd: &str, cmd: &str, stats: CommandStats) {
        if pwd.is_empty() {
            return;
        }
        let id = self.interner.intern(cmd);
        self.insert_dir_with_id(pwd, id, stats);
    }

    /// Insere estatísticas de diretório usando um [`CmdId`] já internado.
    pub fn insert_dir_with_id(&mut self, pwd: &str, id: CmdId, stats: CommandStats) {
        if pwd.is_empty() {
            return;
        }
        let node_idx = self.ensure_dir(pwd);
        self.insert_dir_node_with_id(node_idx, id, stats);
    }

    /// Insere estatísticas diretamente em um nó de diretório da arena pelo índice.
    #[inline]
    pub(crate) fn insert_dir_node_with_id(
        &mut self,
        node_idx: usize,
        id: CmdId,
        stats: CommandStats,
    ) {
        let cmd = self.interner.get(id);
        self.nodes[node_idx].trie.insert_stats(cmd, id, stats);
    }

    /// Garante a criação do nó correspondente a `pwd` e retorna seu índice na arena.
    pub(crate) fn ensure_dir(&mut self, pwd: &str) -> usize {
        let mut norm_buf = String::new();
        let norm = normalize_pwd(pwd, &mut norm_buf);
        if let Some(&idx) = self.by_path.get(norm) {
            return idx;
        }

        let mut cur_idx = 0usize;
        let mut path_buf = String::from("/");

        for comp in Path::new(norm).components() {
            if let Component::Normal(os) = comp {
                if let Some(seg) = os.to_str() {
                    if path_buf.len() > 1 {
                        path_buf.push('/');
                    }
                    path_buf.push_str(seg);

                    if let Some(&next_idx) = self.nodes[cur_idx].children.get(seg) {
                        cur_idx = next_idx;
                    } else {
                        let new_idx = self.nodes.len();
                        let seg_box: Box<str> = seg.into();
                        let full_box: Box<str> = path_buf.as_str().into();
                        self.nodes.push(DirNode {
                            full_path: full_box.clone(),
                            parent: Some(cur_idx),
                            trie: RadixTrie::new(),
                            children: FxHashMap::default(),
                        });
                        self.nodes[cur_idx].children.insert(seg_box, new_idx);
                        self.by_path.insert(full_box, new_idx);
                        cur_idx = new_idx;
                    }
                }
            }
        }

        cur_idx
    }

    /// Itera sobre todos os comandos e estatísticas do índice global.
    pub fn for_each_global(&self, mut f: impl FnMut(&str, CommandStats)) {
        self.global.for_each_entry(|id, stats| {
            f(self.interner.get(id), stats);
        });
    }

    /// Itera sobre todos os `(CmdId, CommandStats)` do índice global (sem lookup de string).
    pub(crate) fn for_each_global_ids(&self, f: impl FnMut(CmdId, CommandStats)) {
        self.global.for_each_entry(f);
    }

    /// Itera sobre todos os comandos globais incluindo [`CmdId`].
    pub(crate) fn for_each_global_with_id(&self, mut f: impl FnMut(CmdId, &str, CommandStats)) {
        self.global.for_each_entry(|id, stats| {
            f(id, self.interner.get(id), stats);
        });
    }

    /// Itera sobre todos os pares `(pwd, cmd, stats)` armazenados por diretório.
    pub fn for_each_dir_entry(&self, mut f: impl FnMut(&str, &str, CommandStats)) {
        for node in &self.nodes {
            if !node.trie.is_empty() {
                let pwd = node.full_path.as_ref();
                node.trie.for_each_entry(|id, stats| {
                    f(pwd, self.interner.get(id), stats);
                });
            }
        }
    }

    /// Itera sobre cada diretório não vazio agrupando sua `RadixTrie` (Snapshot v3).
    pub(crate) fn for_each_dir_grouped<'a>(&'a self, mut f: impl FnMut(&'a str, &'a RadixTrie)) {
        for node in &self.nodes {
            if !node.trie.is_empty() {
                f(node.full_path.as_ref(), &node.trie);
            }
        }
    }

    /// Busca exata de estatísticas para `(cmd, id)` em uma trie específica.
    pub(crate) fn find_trie_stats(trie: &RadixTrie, cmd: &str, id: CmdId) -> Option<CommandStats> {
        let node = trie.find_prefix_root(cmd)?;
        let (eid, stats) = node.entry()?;
        if eid == id {
            Some(stats)
        } else {
            None
        }
    }

    /// Retorna `(total_directories, top_directories)` ordenados por quantidade de comandos únicos.
    pub(crate) fn dir_stats_summary(&self, limit: usize) -> (usize, Vec<(String, usize)>) {
        let mut dirs = Vec::new();
        for node in &self.nodes {
            if !node.trie.is_empty() {
                dirs.push((node.full_path.to_string(), node.trie.len()));
            }
        }
        let total = dirs.len();
        dirs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        dirs.truncate(limit);
        (total, dirs)
    }

    /// Retorna os `limit` comandos mais frequentes do índice global.
    pub(crate) fn top_global_commands(&self, limit: usize) -> Vec<(String, u32)> {
        let mut cmds = Vec::with_capacity(self.global.len());
        self.global.for_each_entry(|id, stats| {
            cmds.push((self.interner.get(id).to_string(), stats.count));
        });
        cmds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        cmds.truncate(limit);
        cmds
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
}

#[inline]
fn is_already_normalized(pwd: &str) -> bool {
    if pwd == "/" {
        return true;
    }
    pwd.starts_with('/')
        && !pwd.ends_with('/')
        && !pwd.contains("//")
        && !pwd.contains("/./")
        && !pwd.contains("/../")
        && !pwd.ends_with("/.")
        && !pwd.ends_with("/..")
}

/// Forma canônica de `pwd` usada por todos os índices em memória
/// (`DirTree`, `MarkovTable::by_dir` e o cache do `StackIndex`).
/// Entrada vazia permanece vazia (escopo global-only).
pub(crate) fn canonical_pwd<'a>(pwd: &'a str, scratch: &'a mut String) -> &'a str {
    if pwd.is_empty() {
        ""
    } else {
        normalize_pwd(pwd, scratch)
    }
}

fn normalize_pwd<'a>(pwd: &'a str, scratch: &'a mut String) -> &'a str {
    if is_already_normalized(pwd) {
        return pwd;
    }
    scratch.clear();
    scratch.push('/');
    for comp in Path::new(pwd).components() {
        match comp {
            Component::Normal(os) => {
                if let Some(seg) = os.to_str() {
                    if scratch.len() > 1 {
                        scratch.push('/');
                    }
                    scratch.push_str(seg);
                }
            }
            Component::ParentDir if scratch.len() > 1 => {
                if let Some(pos) = scratch.rfind('/') {
                    if pos == 0 {
                        scratch.truncate(1);
                    } else {
                        scratch.truncate(pos);
                    }
                }
            }
            _ => {}
        }
    }
    scratch.as_str()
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
    fn resolve_context_o1_lookup_and_normalization() {
        let mut tree = DirTree::new();
        tree.record("/ws/group/proj_a/", "cargo test", 100, 0);
        tree.record("/ws/./group//proj_b", "cargo build", 200, 0);
        tree.record("/ws/group", "ls -la", 150, 0);

        let exact = tree.query_exact("/ws/group/proj_a", "cargo");
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].0, "cargo test");

        // Trailing slash and redundant `./` resolve to the exact same node in O(1).
        let exact_trailing = tree.query_exact("/ws/group/./proj_a/", "cargo");
        assert_eq!(exact_trailing.len(), 1);
        assert_eq!(exact_trailing[0].0, "cargo test");

        let nearby = tree.query_nearby("/ws/group/proj_a", "");
        assert_eq!(nearby.len(), 2);

        // Missing leaf directory still sees parent & siblings via fallback walk.
        let nearby_unseen = tree.query_nearby("/ws/group/unseen", "cargo");
        assert_eq!(nearby_unseen.len(), 2);
    }
}

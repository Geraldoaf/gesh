use crate::dir_tree::DirTree;
use crate::history_list::HistoryList;
use crate::interner::CmdId;
use std::collections::HashMap;
use std::path::Path;
use std::sync::RwLock;
use std::time::{Duration, Instant};

const MAX_ANCESTOR_DEPTH: usize = 6;
const STACK_CACHE_TTL: Duration = Duration::from_secs(10);
const STACK_CACHE_MAX_ENTRIES: usize = 512;

/// Entrada do cache de detecção com a hora em que foi computada.
#[derive(Debug, Clone)]
struct CachedStacks {
    stacks: Vec<ProjectStack>,
    cached_at: Instant,
}

/// Detected project ecosystem stack based on repository/project marker files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectStack {
    Rust,
    Go,
    Node,
    Python,
    Docker,
    Git,
}

/// Maintains per-stack [`HistoryList`]s and a thread-safe `pwd -> Vec<ProjectStack>` cache.
#[derive(Debug)]
pub struct StackIndex {
    lists: HashMap<ProjectStack, HistoryList>,
    cache: RwLock<HashMap<String, CachedStacks>>,
    ttl: Duration,
}

impl Default for StackIndex {
    fn default() -> Self {
        Self::with_ttl(STACK_CACHE_TTL)
    }
}

impl StackIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            lists: HashMap::new(),
            cache: RwLock::new(HashMap::new()),
            ttl,
        }
    }

    /// Returns the cached or detected stacks for `pwd`.
    pub fn stacks_for_pwd(&self, pwd: &str, home_dir: Option<&Path>) -> Vec<ProjectStack> {
        if pwd.is_empty() {
            return Vec::new();
        }
        let now = Instant::now();
        if let Some(cached) = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(pwd)
        {
            if now.duration_since(cached.cached_at) < self.ttl {
                return cached.stacks.clone();
            }
        }

        let detected = detect_stacks_uncached(pwd, home_dir);
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= STACK_CACHE_MAX_ENTRIES {
            cache.retain(|_, v| now.duration_since(v.cached_at) < self.ttl);
            if cache.len() >= STACK_CACHE_MAX_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(
            pwd.to_owned(),
            CachedStacks {
                stacks: detected.clone(),
                cached_at: now,
            },
        );
        detected
    }

    /// Records a command execution into every stack list associated with `pwd`.
    pub fn record(
        &mut self,
        pwd: &str,
        id: CmdId,
        ts: u64,
        exit_code: i32,
        home_dir: Option<&Path>,
    ) {
        if pwd.is_empty() {
            return;
        }
        let stacks = self.stacks_for_pwd(pwd, home_dir);
        for stack in stacks {
            self.lists
                .entry(stack)
                .or_default()
                .record(id, ts, exit_code);
        }
    }

    /// Rebuilds per-stack lists from a loaded [`DirTree`] (e.g. after snapshot load).
    pub fn rebuild_from_tree(&mut self, tree: &DirTree, home_dir: Option<&Path>) {
        self.lists.clear();
        let interner = tree.interner();
        let mut last_pwd = String::new();
        let mut last_stacks: Vec<ProjectStack> = Vec::new();

        tree.for_each_dir_entry(|pwd, cmd, stats| {
            if pwd != last_pwd {
                last_pwd.clear();
                last_pwd.push_str(pwd);
                last_stacks = self.stacks_for_pwd(pwd, home_dir);
            }
            if last_stacks.is_empty() {
                return;
            }
            if let Some(id) = interner.lookup(cmd) {
                for &stack in &last_stacks {
                    let list = self.lists.entry(stack).or_default();
                    list.merge_stats(id, stats);
                }
            }
        });
    }

    #[inline]
    pub fn list(&self, stack: ProjectStack) -> Option<&HistoryList> {
        self.lists.get(&stack)
    }
}

fn detect_stacks_uncached(pwd: &str, home_dir: Option<&Path>) -> Vec<ProjectStack> {
    let mut stacks = Vec::new();
    let mut cur = Some(Path::new(pwd));

    for depth in 0..MAX_ANCESTOR_DEPTH {
        let Some(dir) = cur else { break };
        if depth > 0 && home_dir.is_some_and(|h| dir == h) {
            break;
        }
        if dir.as_os_str().is_empty() {
            break;
        }

        if dir.exists() {
            for (marker, stack) in [
                ("Cargo.toml", ProjectStack::Rust),
                ("go.mod", ProjectStack::Go),
                ("package.json", ProjectStack::Node),
                ("pyproject.toml", ProjectStack::Python),
                ("requirements.txt", ProjectStack::Python),
                ("Dockerfile", ProjectStack::Docker),
                (".git", ProjectStack::Git),
            ] {
                if dir.join(marker).exists() && !stacks.contains(&stack) {
                    stacks.push(stack);
                }
            }
        }

        cur = dir.parent();
    }

    stacks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interner::CommandInterner;

    #[test]
    fn detects_markers_in_ancestors_and_caches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let nested = dir.path().join("crates/sub");
        std::fs::create_dir_all(&nested).unwrap();

        let mut interner = CommandInterner::new();
        let mut idx = StackIndex::new();
        let nested_str = nested.to_str().unwrap();

        let stacks = idx.stacks_for_pwd(nested_str, None);
        assert!(stacks.contains(&ProjectStack::Rust));
        assert!(stacks.contains(&ProjectStack::Git));
        assert!(!stacks.contains(&ProjectStack::Go));

        let cmd = "cargo nextest run";
        let id = interner.intern(cmd);
        idx.record(nested_str, id, 100, 0, None);

        let rust_list = idx.list(ProjectStack::Rust).unwrap();
        let count = rust_list
            .iter_mru()
            .filter(|&(eid, _)| interner.get(eid).starts_with("cargo "))
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn stack_cache_expires_and_picks_up_new_markers() {
        let dir = tempfile::tempdir().unwrap();
        let idx = StackIndex::with_ttl(Duration::from_millis(20));
        let pwd = dir.path().to_str().unwrap();

        assert!(idx.stacks_for_pwd(pwd, None).is_empty());
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        assert!(idx.stacks_for_pwd(pwd, None).is_empty());
        std::thread::sleep(Duration::from_millis(30));
        assert!(idx.stacks_for_pwd(pwd, None).contains(&ProjectStack::Rust));
    }
}

mod query;
mod record;
mod suggest;
#[cfg(test)]
mod tests;

use crate::config::EngineConfig;
use crate::dir_tree::DirTree;
use crate::fuzzy::FuzzyIndex;
use crate::markov::MarkovTable;
use crate::stack::StackIndex;
use crate::storage::Storage;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Origem da sugestão para inspeção/UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionSource {
    ExactDir,
    NearbyDir,
    Stack,
    Markov,
    Global,
    Fuzzy,
}

/// Escopo de busca interativa de histórico.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    Directory,
    Global,
}

/// Estatísticas consolidadas sobre o estado em memória e em disco do motor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStats {
    pub unique_commands: usize,
    pub total_directories: usize,
    pub top_directories: Vec<(String, usize)>,
    pub top_commands: Vec<(String, u32)>,
    pub wal_bytes: u64,
    pub snapshot_bytes: Option<u64>,
}

/// Relatório de remoção seletiva via [`Engine::forget_matching`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgetReport {
    pub matched_events: usize,
    pub matched_unique_commands: usize,
    pub sample_commands: Vec<String>,
}

/// Relatório de coleta de lixo / poda via [`Engine::gc`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcReport {
    pub before_events: usize,
    pub after_events: usize,
    pub removed_events: usize,
    pub before_bytes: u64,
    pub after_bytes: u64,
}


/// Uma sugestão ranqueada retornada pelo motor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suggestion {
    pub command: String,
    pub score: f64,
    pub count: u32,
    pub last_used: u64,
    pub source: SuggestionSource,
}


/// Motor principal de sugestões em árvore (DirTree + RadixTrie + Stack + Markov + Fuzzy + Frecency).
pub struct Engine {
    tree: DirTree,
    markov: MarkovTable,
    fuzzy: RwLock<Option<FuzzyIndex>>,
    stack: RwLock<Option<StackIndex>>,
    config: EngineConfig,
    storage: Option<Storage>,
    home_dir: Option<PathBuf>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Engine>();
};

impl Engine {
    /// Cria um motor em memória (sem persistência em disco — útil para testes).
    pub fn in_memory(config: EngineConfig) -> Self {
        Self {
            tree: DirTree::new(),
            markov: MarkovTable::new(),
            fuzzy: RwLock::new(None),
            stack: RwLock::new(None),
            config,
            storage: None,
            home_dir: detect_home_dir(),
        }
    }

    /// Abre ou cria o motor conectado a um arquivo JSONL em disco.
    pub fn open(db_path: PathBuf, config: EngineConfig) -> std::io::Result<Self> {
        let mut storage = Storage::new(db_path);
        let mut tree = DirTree::new();
        let mut markov = MarkovTable::new();
        storage.load_into_full(&mut tree, &mut markov)?;

        Ok(Self {
            tree,
            markov,
            fuzzy: RwLock::new(None),
            stack: RwLock::new(None),
            config,
            storage: Some(storage),
            home_dir: detect_home_dir(),
        })
    }

    /// Abre usando os caminhos padrão (`~/.local/share/gesh/events.jsonl` e `~/.config/gesh/config.toml`).
    pub fn open_default() -> std::io::Result<Self> {
        let config_path = default_config_path();
        let config = EngineConfig::load_or_default(&config_path);
        let db_path = Storage::default_path();
        Self::open(db_path, config)
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn global_command_count(&self) -> usize {
        self.tree.global_len()
    }

}

fn detect_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("gesh").join("config.toml");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("gesh")
        .join("config.toml")
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}


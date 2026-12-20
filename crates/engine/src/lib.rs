#![forbid(unsafe_code)]

pub mod config;
pub mod dir_tree;
pub mod fs_util;
pub mod fuzzy;
pub mod fxhash;
pub mod history_list;
pub mod interner;
pub mod markov;
pub mod score;
pub mod scrub;
pub mod stack;
pub mod storage;

mod engine;

pub use engine::{
    default_config_path, unix_now, Engine, EngineStats, ForgetReport, GcReport, SearchScope,
    Suggestion, SuggestionSource,
};
pub use storage::{write_prepared_snapshot, PreparedSnapshot};

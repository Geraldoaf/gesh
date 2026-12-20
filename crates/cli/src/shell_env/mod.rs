mod cli_env;
mod cli_path;
mod dotenv;
mod paths;
mod profile_store;
mod secret_mask;
#[cfg(test)]
mod tests;

pub use crate::cli_io::{sanitize_terminal_path, sanitize_terminal_text};
pub use cli_env::run_env_cli;
pub use cli_path::run_path_cli;
#[cfg(test)]
pub use dotenv::{
    is_safe_dotenv_key, parse_dotenv, parse_nul_pairs, serialize_dotenv, validate_profile_name,
};
#[cfg(test)]
pub use paths::{
    apply_path_add, apply_path_rm, format_path_list, format_path_shell_commands, load_path_store,
    merge_paths, resolve_dir_path, save_path_store, AddPathOptions, PathStore,
};
#[cfg(test)]
pub use profile_store::{
    ensure_envs_dir, list_env_profiles, load_env_profile, remove_env_profile, save_env_profile,
};
#[cfg(test)]
pub use secret_mask::{format_env_shell_commands, format_env_status, is_sensitive_env, mask_value};

use gesh_engine::fs_util;
use paths::split_path_var;
use std::io;
use std::path::{Path, PathBuf};

/// Garante diretório privado (`0700` no Unix) e sanitiza o caminho em mensagens de erro.
pub fn ensure_private_dir_checked(dir: &Path) -> io::Result<()> {
    fs_util::ensure_private_dir(dir).map_err(|err| {
        io::Error::new(
            err.kind(),
            sanitize_terminal_text(&err.to_string()).into_owned(),
        )
    })
}

/// Grava bytes atomicamente criando o diretório pai (privado `0700` quando `unix_mode == Some(0o600)`).
pub fn atomic_write_bytes(path: &Path, bytes: &[u8], unix_mode: Option<u32>) -> io::Result<()> {
    fs_util::atomic_write_bytes(path, bytes, unix_mode, true).map_err(|err| {
        io::Error::new(
            err.kind(),
            sanitize_terminal_text(&err.to_string()).into_owned(),
        )
    })
}

/// Diretório base de configuração respeitando `$XDG_CONFIG_HOME` com fallback `$HOME/.config`.
pub fn config_base_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    let home = home_dir();
    PathBuf::from(home).join(".config")
}

/// Caminho padrão para persistência do `$PATH` (`~/.config/gesh/paths.toml`).
pub fn default_paths_toml_path() -> PathBuf {
    config_base_dir().join("gesh").join("paths.toml")
}

/// Diretório base de dados respeitando `$XDG_DATA_HOME` com fallback `$HOME/.local/share`.
pub fn data_base_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg);
        }
    }
    let home = home_dir();
    PathBuf::from(home).join(".local").join("share")
}

/// Diretório padrão para perfis de ambiente (`~/.local/share/gesh/envs`).
pub fn default_envs_dir() -> PathBuf {
    data_base_dir().join("gesh").join("envs")
}

pub(super) fn home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".to_string())
}

pub(super) fn current_pwd() -> String {
    if let Ok(pwd) = std::env::var("PWD") {
        if !pwd.is_empty() {
            return pwd;
        }
    }
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_string())
}

pub(super) fn current_path_entries() -> Vec<String> {
    let raw = std::env::var("PATH").unwrap_or_default();
    split_path_var(&raw)
}

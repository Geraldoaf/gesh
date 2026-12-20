use super::dotenv::{parse_dotenv, serialize_dotenv, upsert_kv, validate_profile_name};
use super::{atomic_write_bytes, ensure_private_dir_checked, sanitize_terminal_path};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Garante que o diretório de perfis existe com permissão Unix `0700`, sem symlink e pertencente ao EUID atual.
pub fn ensure_envs_dir(envs_dir: &Path) -> Result<(), String> {
    ensure_private_dir_checked(envs_dir).map_err(|err| {
        format!(
            "Erro ao preparar diretório seguro '{}': {err}",
            sanitize_terminal_path(envs_dir)
        )
    })
}

pub fn profile_path_in_dir(envs_dir: &Path, profile: &str) -> Result<PathBuf, String> {
    validate_profile_name(profile)?;
    Ok(envs_dir.join(format!("{profile}.env")))
}

fn read_existing_profile_checked(target: &Path) -> Result<Option<String>, String> {
    let lstat_meta = match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Perfil '{}' não pode ser um symlink.",
                    sanitize_terminal_path(target)
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "Perfil '{}' não é um arquivo regular.",
                    sanitize_terminal_path(target)
                ));
            }
            meta
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "Erro ao inspecionar perfil existente '{}': {err}",
                sanitize_terminal_path(target)
            ));
        }
    };

    let mut file = match fs::File::open(target) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "Erro ao ler perfil existente '{}': {err}",
                sanitize_terminal_path(target)
            ));
        }
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let fstat_meta = file.metadata().map_err(|err| {
            format!(
                "Erro ao inspecionar perfil existente '{}': {err}",
                sanitize_terminal_path(target)
            )
        })?;
        if !fstat_meta.is_file()
            || fstat_meta.dev() != lstat_meta.dev()
            || fstat_meta.ino() != lstat_meta.ino()
        {
            return Err(format!(
                "Perfil '{}' foi alterado de forma insegura durante a leitura.",
                sanitize_terminal_path(target)
            ));
        }
        if let Some(euid) = gesh_engine::fs_util::current_euid() {
            if fstat_meta.uid() != euid || lstat_meta.uid() != euid {
                return Err(format!(
                    "Perfil '{}' não pertence ao usuário atual.",
                    sanitize_terminal_path(target)
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = lstat_meta;

    let mut content = String::new();
    file.read_to_string(&mut content).map_err(|err| {
        format!(
            "Erro ao ler perfil existente '{}': {err}",
            sanitize_terminal_path(target)
        )
    })?;
    Ok(Some(content))
}

/// Salva um perfil em `envs_dir/<perfil>.env` com diretório `0700` e arquivo `0600` atômico.
pub fn save_env_profile(
    envs_dir: &Path,
    profile: &str,
    entries: &[(String, String)],
    merge_existing: bool,
) -> Result<PathBuf, String> {
    let target = profile_path_in_dir(envs_dir, profile)?;
    ensure_envs_dir(envs_dir)?;

    let final_entries = if merge_existing {
        if let Some(existing_raw) = read_existing_profile_checked(&target)? {
            let mut merged = parse_dotenv(&existing_raw)?;
            let mut index: HashMap<String, usize> = merged
                .iter()
                .enumerate()
                .map(|(i, (k, _))| (k.clone(), i))
                .collect();
            for (k, v) in entries {
                upsert_kv(&mut merged, &mut index, k.clone(), v.clone());
            }
            merged
        } else {
            entries.to_vec()
        }
    } else {
        entries.to_vec()
    };

    let serialized = serialize_dotenv(&final_entries)?;
    atomic_write_bytes(&target, serialized.as_bytes(), Some(0o600)).map_err(|err| {
        format!(
            "Erro ao gravar perfil '{}': {err}",
            sanitize_terminal_path(&target)
        )
    })?;
    Ok(target)
}

fn validate_envs_dir_if_exists(envs_dir: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(envs_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "Erro ao inspecionar diretório de perfis '{}': {err}",
                sanitize_terminal_path(envs_dir)
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "Diretório de perfis '{}' não pode ser um symlink ou não-diretório.",
            sanitize_terminal_path(envs_dir)
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(euid) = gesh_engine::fs_util::current_euid() {
            if meta.uid() != euid {
                return Err(format!(
                    "Diretório de perfis '{}' não pertence ao usuário atual.",
                    sanitize_terminal_path(envs_dir)
                ));
            }
        }
    }
    Ok(())
}

pub fn load_env_profile(envs_dir: &Path, profile: &str) -> Result<Vec<(String, String)>, String> {
    let path = profile_path_in_dir(envs_dir, profile)?;
    validate_envs_dir_if_exists(envs_dir)?;
    let content = match read_existing_profile_checked(&path)? {
        Some(content) => content,
        None => {
            return Err(format!(
                "Perfil '{profile}' não encontrado em {}.",
                sanitize_terminal_path(&path)
            ));
        }
    };
    parse_dotenv(&content)
}

pub fn remove_env_profile(envs_dir: &Path, profile: &str) -> Result<PathBuf, String> {
    let path = profile_path_in_dir(envs_dir, profile)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Err(format!("Perfil '{profile}' não encontrado."))
        }
        Err(err) => Err(format!(
            "Erro ao remover perfil '{}': {err}",
            sanitize_terminal_path(&path)
        )),
    }
}

pub fn list_env_profiles(envs_dir: &Path) -> Result<Vec<String>, String> {
    let read_dir = match fs::read_dir(envs_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "Erro ao listar diretório '{}': {err}",
                sanitize_terminal_path(envs_dir)
            ));
        }
    };

    let mut profiles = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|err| {
            format!(
                "Erro ao ler entrada em '{}': {err}",
                sanitize_terminal_path(envs_dir)
            )
        })?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if let Some(stem) = name_str.strip_suffix(".env") {
            if validate_profile_name(stem).is_ok() {
                profiles.push(stem.to_string());
            }
        }
    }
    profiles.sort();
    Ok(profiles)
}

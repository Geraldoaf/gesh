use super::{atomic_write_bytes, sanitize_terminal_path, sanitize_terminal_text};
use crate::cli_io::posix_single_quote;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Configuração persistente de entradas extras do `$PATH` (`~/.config/gesh/paths.toml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathStore {
    pub prepend: Vec<String>,
    pub append: Vec<String>,
}

/// Opções para `gesh path add`.
#[derive(Debug, Clone, Copy, Default)]
pub struct AddPathOptions {
    pub append: bool,
    pub move_existing: bool,
    pub session_only: bool,
    pub force: bool,
    pub dry_run: bool,
    pub shell: bool,
}

/// Opções para `gesh path rm`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RmPathOptions {
    pub dry_run: bool,
    pub shell: bool,
}

/// Resultado de uma operação de alteração de `$PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMutationReport {
    pub new_path_entries: Vec<String>,
    pub added: Vec<String>,
    pub moved: Vec<String>,
    pub removed: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub path_changed: bool,
    pub store_changed: bool,
}

pub fn split_path_var(raw: &str) -> Vec<String> {
    raw.split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Formata saída Bash segura para atualizar `$PATH`.
pub fn format_path_shell_commands(path_entries: &[String]) -> String {
    let joined = path_entries.join(":");
    let quoted_path = posix_single_quote(&joined);
    format!("export PATH={quoted_path}\n")
}

/// Normaliza lexicalmente um caminho (eliminando `.` e resolvendo `..`) sem tocar no disco.
pub fn normalize_lexical(path: &Path) -> String {
    let mut has_root = false;
    let mut parts: Vec<std::ffi::OsString> = Vec::new();

    for comp in path.components() {
        match comp {
            Component::Prefix(p) => parts.push(p.as_os_str().to_os_string()),
            Component::RootDir => {
                has_root = true;
                parts.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.is_empty() {
                    if !has_root {
                        parts.push(std::ffi::OsString::from(".."));
                    }
                } else if parts.last().and_then(|s| s.to_str()) == Some("..") {
                    parts.push(std::ffi::OsString::from(".."));
                } else {
                    parts.pop();
                }
            }
            Component::Normal(seg) => parts.push(seg.to_os_string()),
        }
    }

    let mut out = PathBuf::new();
    if has_root {
        out.push("/");
    }
    for part in parts {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        ".".to_string()
    } else {
        out.to_string_lossy().into_owned()
    }
}

fn expand_tilde_and_pwd(raw: &str, pwd: &str, home: &str) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("Caminho vazio não é permitido.".to_string());
    }
    if raw.contains('\0') {
        return Err("Caminho inválido: contém byte NUL (\\0).".to_string());
    }

    if raw == "~" {
        return Ok(PathBuf::from(home));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Ok(PathBuf::from(home).join(rest));
    }

    let p = Path::new(raw);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(Path::new(pwd).join(p))
    }
}

/// Resolve `~` e caminhos relativos contra `$PWD`; usa `canonicalize` se existir, ou normalização lexical com `--force`.
pub fn resolve_dir_path(raw: &str, pwd: &str, home: &str, force: bool) -> Result<String, String> {
    let expanded = expand_tilde_and_pwd(raw, pwd, home)?;
    match fs::metadata(&expanded) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(format!(
                    "Caminho existe, mas não é um diretório: {}",
                    sanitize_terminal_path(&expanded)
                ));
            }
            match fs::canonicalize(&expanded) {
                Ok(canon) => Ok(canon.to_string_lossy().into_owned()),
                Err(err) => {
                    if force {
                        Ok(normalize_lexical(&expanded))
                    } else {
                        Err(format!(
                            "Não foi possível canonicalizar '{}': {err}",
                            sanitize_terminal_path(&expanded)
                        ))
                    }
                }
            }
        }
        Err(err) => {
            if force {
                Ok(normalize_lexical(&expanded))
            } else if err.kind() == io::ErrorKind::NotFound {
                Err(format!(
                    "Diretório não encontrado: {} (use -f/--force para adicionar mesmo assim)",
                    sanitize_terminal_path(&expanded)
                ))
            } else {
                Err(format!(
                    "Erro ao acessar diretório '{}': {err}",
                    sanitize_terminal_path(&expanded)
                ))
            }
        }
    }
}

pub(super) fn resolve_rm_candidates(
    raw: &str,
    pwd: &str,
    home: &str,
) -> Result<Vec<String>, String> {
    let expanded = expand_tilde_and_pwd(raw, pwd, home)?;
    let mut candidates = Vec::new();
    let lexical = normalize_lexical(&expanded);
    candidates.push(lexical);
    if let Ok(canon) = fs::canonicalize(&expanded) {
        let canon_str = canon.to_string_lossy().into_owned();
        if !candidates.contains(&canon_str) {
            candidates.push(canon_str);
        }
    }
    let raw_trimmed = raw.trim_end_matches('/');
    if !raw_trimmed.is_empty() && !candidates.iter().any(|c| c == raw_trimmed) {
        candidates.push(raw_trimmed.to_string());
    }
    if !candidates.iter().any(|c| c == raw) {
        candidates.push(raw.to_string());
    }
    Ok(candidates)
}

pub fn load_path_store(path: &Path) -> Result<PathStore, String> {
    match fs::read_to_string(path) {
        Ok(content) => toml::from_str::<PathStore>(&content)
            .map_err(|err| format!("Erro ao ler '{}': {err}", sanitize_terminal_path(path))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathStore::default()),
        Err(err) => Err(format!(
            "Erro ao abrir '{}': {err}",
            sanitize_terminal_path(path)
        )),
    }
}

pub fn save_path_store(path: &Path, store: &PathStore) -> Result<(), String> {
    let serialized =
        toml::to_string_pretty(store).map_err(|err| format!("Erro ao serializar TOML: {err}"))?;
    atomic_write_bytes(path, serialized.as_bytes(), Some(0o600))
        .map_err(|err| format!("Erro ao gravar '{}': {err}", sanitize_terminal_path(path)))
}

/// Mescla `paths.toml` ao `$PATH` atual sem duplicatas:
/// `store.prepend` (com `prepend[0]` em primeiro) -> entradas atuais do `$PATH` -> `store.append`.
pub fn merge_paths(store: &PathStore, current_path: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(store.prepend.len() + current_path.len() + store.append.len());
    let mut seen: HashSet<&str> = HashSet::new();
    let append_set: HashSet<&str> = store
        .append
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();

    for p in &store.prepend {
        if !p.is_empty() && seen.insert(p.as_str()) {
            out.push(p.clone());
        }
    }
    for p in current_path {
        if !p.is_empty() && !append_set.contains(p.as_str()) && seen.insert(p.as_str()) {
            out.push(p.clone());
        }
    }
    for p in &store.append {
        if !p.is_empty() && seen.insert(p.as_str()) {
            out.push(p.clone());
        }
    }
    out
}

/// Aplica adição de diretórios ao `PathStore` e às entradas de sessão do `$PATH`.
pub fn apply_path_add(
    store: &mut PathStore,
    session_path: &[String],
    resolved_dirs: &[String],
    opts: AddPathOptions,
) -> PathMutationReport {
    let mut unique_dirs: Vec<String> = Vec::with_capacity(resolved_dirs.len());
    for d in resolved_dirs {
        if !d.is_empty() && !unique_dirs.contains(d) {
            unique_dirs.push(d.clone());
        }
    }

    let original_session = session_path.to_vec();
    let original_store = store.clone();

    let mut cur_session = dedup_preserve_order(session_path);
    let mut added = Vec::new();
    let mut moved = Vec::new();
    let mut skipped_existing = Vec::new();
    let mut to_insert_session = Vec::new();
    let mut to_insert_store = Vec::new();

    for d in &unique_dirs {
        let in_session = cur_session.iter().any(|x| x == d);
        let in_prepend = store.prepend.iter().any(|x| x == d);
        let in_append = store.append.iter().any(|x| x == d);
        let in_store = in_prepend || in_append;

        if opts.move_existing {
            let existed = in_session || (!opts.session_only && in_store);
            cur_session.retain(|x| x != d);
            if !opts.session_only {
                store.prepend.retain(|x| x != d);
                store.append.retain(|x| x != d);
                to_insert_store.push(d.clone());
            }
            to_insert_session.push(d.clone());
            if existed {
                moved.push(d.clone());
            } else {
                added.push(d.clone());
            }
        } else if in_session || (!opts.session_only && in_store) {
            if !opts.session_only && in_store && !in_session {
                // Já persistido, porém ausente da sessão atual: restaura na posição correta.
                if in_prepend {
                    cur_session.insert(0, d.clone());
                } else {
                    cur_session.push(d.clone());
                }
                added.push(d.clone());
            } else {
                skipped_existing.push(d.clone());
            }
        } else {
            to_insert_session.push(d.clone());
            if !opts.session_only {
                to_insert_store.push(d.clone());
            }
            added.push(d.clone());
        }
    }

    if !to_insert_session.is_empty() {
        if opts.append {
            cur_session.extend(to_insert_session);
        } else {
            let mut next = to_insert_session;
            next.extend(cur_session);
            cur_session = next;
        }
    }

    if !opts.session_only && !to_insert_store.is_empty() {
        if opts.append {
            store.append.extend(to_insert_store);
        } else {
            let mut next = to_insert_store;
            next.extend(std::mem::take(&mut store.prepend));
            store.prepend = next;
        }
    }

    let path_changed = cur_session != original_session;
    let store_changed = *store != original_store;

    PathMutationReport {
        new_path_entries: cur_session,
        added,
        moved,
        removed: Vec::new(),
        skipped_existing,
        path_changed,
        store_changed,
    }
}

/// Remove candidatos correspondentes a diretórios do `PathStore` e do `$PATH` da sessão.
pub fn apply_path_rm(
    store: &mut PathStore,
    session_path: &[String],
    candidate_groups: &[Vec<String>],
) -> PathMutationReport {
    let original_session = session_path.to_vec();
    let original_store = store.clone();

    let mut to_remove: HashSet<&str> = HashSet::new();
    for group in candidate_groups {
        for cand in group {
            to_remove.insert(cand.as_str());
        }
    }

    let mut removed = Vec::new();
    let mut track_removed = |entry: &str| {
        if !removed.iter().any(|r| r == entry) {
            removed.push(entry.to_string());
        }
    };

    let mut new_session = Vec::with_capacity(session_path.len());
    for entry in session_path {
        if to_remove.contains(entry.as_str()) {
            track_removed(entry);
        } else {
            new_session.push(entry.clone());
        }
    }

    store.prepend.retain(|entry| {
        if to_remove.contains(entry.as_str()) {
            track_removed(entry);
            false
        } else {
            true
        }
    });
    store.append.retain(|entry| {
        if to_remove.contains(entry.as_str()) {
            track_removed(entry);
            false
        } else {
            true
        }
    });

    let path_changed = new_session != original_session;
    let store_changed = *store != original_store;

    PathMutationReport {
        new_path_entries: new_session,
        added: Vec::new(),
        moved: Vec::new(),
        removed,
        skipped_existing: Vec::new(),
        path_changed,
        store_changed,
    }
}

fn dedup_preserve_order(entries: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    for e in entries {
        if !e.is_empty() && seen.insert(e.as_str()) {
            out.push(e.clone());
        }
    }
    out
}

/// Formata listagem numerada das entradas atuais do `$PATH` com tags de origem/estado.
pub fn format_path_list(store: &PathStore, current_path: &[String]) -> String {
    let mut out = String::new();
    if current_path.is_empty() {
        out.push_str("$PATH está vazio.\n");
    } else {
        for (idx, entry) in current_path.iter().enumerate() {
            let origin = if store.prepend.iter().any(|p| p == entry) {
                "[persist:prepend]"
            } else if store.append.iter().any(|p| p == entry) {
                "[persist:append]"
            } else {
                "[sessão]"
            };
            let missing = if Path::new(entry).is_dir() {
                ""
            } else {
                " [ausente]"
            };
            let safe_entry = sanitize_terminal_text(entry);
            out.push_str(&format!(
                "  {:>2}. {}  {}{}\n",
                idx + 1,
                safe_entry,
                origin,
                missing
            ));
        }
    }

    let current_set: HashSet<&str> = current_path.iter().map(String::as_str).collect();
    let mut unexported: Vec<(&str, &str)> = Vec::new();
    for p in &store.prepend {
        if !current_set.contains(p.as_str()) {
            unexported.push((p.as_str(), "[persist:prepend]"));
        }
    }
    for p in &store.append {
        if !current_set.contains(p.as_str()) {
            unexported.push((p.as_str(), "[persist:append]"));
        }
    }
    if !unexported.is_empty() {
        out.push_str("\nPersistidos em paths.toml fora do $PATH atual:\n");
        for (entry, origin) in unexported {
            let missing = if Path::new(entry).is_dir() {
                ""
            } else {
                " [ausente]"
            };
            let safe_entry = sanitize_terminal_text(entry);
            out.push_str(&format!("  - {safe_entry}  {origin}{missing}\n"));
        }
    }
    out
}

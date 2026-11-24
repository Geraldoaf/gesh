use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Erro estruturado da CLI preservando a distinção POSIX entre erro de uso (código 2) e erro de execução/I/O (código 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    Usage(String),
    Runtime(String),
}

impl CliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Runtime(_) => 1,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

/// Escreve texto em um `Write` ignorando `BrokenPipe` de forma limpa.
pub fn write_to_safe<W: Write + ?Sized>(writer: &mut W, s: &str) -> io::Result<()> {
    match writer.write_all(s.as_bytes()).and_then(|()| writer.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

/// Escreve em `stdout`, saindo com código `0` sem pânico em caso de `BrokenPipe`.
pub fn write_stdout(s: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(s.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => Err(err),
    }
}

/// Escreve uma linha em `stdout`, saindo com código `0` sem pânico em caso de `BrokenPipe`.
pub fn writeln_stdout(s: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out
        .write_all(s.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush())
    {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => Err(err),
    }
}

/// Sanitiza caracteres de controle (`\x1b`, C0, DEL, C1) para exibição segura no terminal.
pub fn sanitize_terminal_text(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if ch.is_control() {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Sanitiza um `Path` para exibição segura no terminal.
pub fn sanitize_terminal_path(path: &Path) -> String {
    sanitize_terminal_text(&path.to_string_lossy()).into_owned()
}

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

fn home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".to_string())
}

fn current_pwd() -> String {
    if let Ok(pwd) = std::env::var("PWD") {
        if !pwd.is_empty() {
            return pwd;
        }
    }
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_string())
}

fn current_path_entries() -> Vec<String> {
    let raw = std::env::var("PATH").unwrap_or_default();
    split_path_var(&raw)
}

pub fn split_path_var(raw: &str) -> Vec<String> {
    raw.split(':')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Escapa uma string usando aspas simples POSIX seguras (`'` -> `'\''`).
pub fn posix_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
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

fn resolve_rm_candidates(raw: &str, pwd: &str, home: &str) -> Result<Vec<String>, String> {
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

#[cfg(unix)]
fn current_euid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// Garante que `dir` existe como diretório privado (`0700` no Unix), não é symlink e pertence ao EUID atual.
pub fn ensure_private_dir_checked(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Diretório privado inválido (symlink ou não-diretório): {}",
                        sanitize_terminal_path(dir)
                    ),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    fs::create_dir_all(dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Diretório privado inválido (symlink ou não-diretório): {}",
                    sanitize_terminal_path(dir)
                ),
            ));
        }
        if let Some(euid) = current_euid() {
            if meta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Diretório '{}' pertence a outro UID ({} != {euid}).",
                        sanitize_terminal_path(dir),
                        meta.uid()
                    ),
                ));
            }
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Grava bytes atomicamente via arquivo `.tmp` no mesmo diretório + `sync_all` + `rename`.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8], unix_mode: Option<u32>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if unix_mode == Some(0o600) {
        ensure_private_dir_checked(parent)?;
    } else {
        fs::create_dir_all(parent)?;
    }

    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("gesh_tmp");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{base}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = unix_mode;

    let mut file = opts.open(&tmp_path)?;
    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = file.set_permissions(fs::Permissions::from_mode(mode)) {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    }

    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn load_path_store(path: &Path) -> Result<PathStore, String> {
    match fs::read_to_string(path) {
        Ok(content) => toml::from_str::<PathStore>(&content)
            .map_err(|err| format!("Erro ao ler '{}': {err}", sanitize_terminal_path(path))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathStore::default()),
        Err(err) => Err(format!("Erro ao abrir '{}': {err}", sanitize_terminal_path(path))),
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

/// Valida nome de variável de ambiente (`^[A-Za-z_][A-Za-z0-9_]*$`).
pub fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Valida nome de variável para `.env` / `--from-nul`, bloqueando variáveis críticas/protegidas de shell e loader.
pub fn is_safe_dotenv_key(key: &str) -> bool {
    if !is_valid_env_key(key) {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    if upper.starts_with("_GESH_")
        || upper.starts_with("GESH_")
        || upper.starts_with("BASH_FUNC_")
        || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
    {
        return false;
    }
    !matches!(
        upper.as_str(),
        "HOME"
            | "XDG_CONFIG_HOME"
            | "XDG_DATA_HOME"
            | "XDG_RUNTIME_DIR"
            | "XDG_STATE_HOME"
            | "ZDOTDIR"
            | "TMPDIR"
            | "PATH"
            | "CDPATH"
            | "FPATH"
            | "BASH_ENV"
            | "ENV"
            | "BASH"
            | "PROMPT_COMMAND"
            | "PROMPT_DIRTRIM"
            | "PS0"
            | "PS1"
            | "PS2"
            | "PS3"
            | "PS4"
            | "IFS"
            | "SHELLOPTS"
            | "BASHOPTS"
            | "GLOBIGNORE"
            | "EXECIGNORE"
            | "HISTFILE"
            | "HISTCONTROL"
            | "HISTIGNORE"
            | "GLIBC_TUNABLES"
            | "GCONV_PATH"
            | "HOSTALIASES"
    )
}

/// Valida nome de perfil (`^[A-Za-z0-9][A-Za-z0-9._-]*$`), rejeitando `..`, `/` e vazio.
pub fn validate_profile_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Nome de perfil não pode ser vazio.".to_string());
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.contains('\0') {
        return Err(format!(
            "Nome de perfil inválido '{name}': não pode conter '/', '\\', '..' ou NUL."
        ));
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("Nome de perfil não pode ser vazio.".to_string());
    };
    if !first.is_ascii_alphanumeric()
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "Nome de perfil inválido '{name}': use apenas [A-Za-z0-9._-] iniciando com letra ou dígito."
        ));
    }
    Ok(())
}

fn upsert_kv(entries: &mut Vec<(String, String)>, index: &mut HashMap<String, usize>, k: String, v: String) {
    if let Some(&idx) = index.get(&k) {
        entries[idx].1 = v;
    } else {
        let idx = entries.len();
        index.insert(k.clone(), idx);
        entries.push((k, v));
    }
}

/// Parser seguro de arquivos `.env` sem execução de shell (`$(...)` e backticks permanecem literais).
pub fn parse_dotenv(content: &str) -> Result<Vec<(String, String)>, String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let bytes = normalized.as_bytes();
    let mut pos = 0usize;
    let mut line_no = 1usize;

    let mut entries: Vec<(String, String)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    while pos < bytes.len() {
        // Avança espaços horizontais no início da linha
        while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'\n' {
            pos += 1;
            line_no += 1;
            continue;
        }
        if bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }

        // Prefixo opcional `export `
        let rest_str = &normalized[pos..];
        if let Some(after_export) = strip_export_prefix(rest_str) {
            let consumed = rest_str.len() - after_export.len();
            pos += consumed;
            while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
                pos += 1;
            }
        }

        let entry_line = line_no;
        let line_slice_end = normalized[pos..]
            .find('\n')
            .map(|rel| pos + rel)
            .unwrap_or(bytes.len());
        let header = &normalized[pos..line_slice_end];

        let Some(eq_rel) = header.find('=') else {
            return Err(format!(
                "Linha {entry_line}: esperado formato CHAVE=VALOR."
            ));
        };

        let key = header[..eq_rel].trim();
        if !is_valid_env_key(key) {
            return Err(format!(
                "Linha {entry_line}: nome de variável inválido '{key}'."
            ));
        }
        if !is_safe_dotenv_key(key) {
            return Err(format!(
                "Linha {entry_line}: variável protegida/perigosa não permitida em .env: '{key}'."
            ));
        }

        // Posição imediatamente após `=`
        let mut val_pos = pos + eq_rel + 1;
        let after_eq_start = val_pos;
        while val_pos < line_slice_end && matches!(bytes[val_pos], b' ' | b'\t') {
            val_pos += 1;
        }

        let value = if val_pos < line_slice_end && bytes[val_pos] == b'\'' {
            val_pos += 1; // pula abertura '
            let mut val = String::new();
            let mut closed = false;
            while val_pos < bytes.len() {
                let ch = normalized[val_pos..].chars().next().unwrap();
                val_pos += ch.len_utf8();
                if ch == '\'' {
                    closed = true;
                    break;
                }
                if ch == '\n' {
                    line_no += 1;
                }
                val.push(ch);
            }
            if !closed {
                return Err(format!(
                    "Linha {entry_line}: aspa simples não fechada para '{key}'."
                ));
            }
            consume_trailing_comment(&normalized, &mut val_pos, entry_line, key)?;
            pos = val_pos;
            val
        } else if val_pos < line_slice_end && bytes[val_pos] == b'"' {
            val_pos += 1; // pula abertura "
            let mut val = String::new();
            let mut closed = false;
            while val_pos < bytes.len() {
                let ch = normalized[val_pos..].chars().next().unwrap();
                val_pos += ch.len_utf8();
                if ch == '"' {
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    if val_pos >= bytes.len() {
                        return Err(format!(
                            "Linha {entry_line}: escape incompleto dentro de aspas duplas para '{key}'."
                        ));
                    }
                    let esc = normalized[val_pos..].chars().next().unwrap();
                    val_pos += esc.len_utf8();
                    match esc {
                        'n' => val.push('\n'),
                        'r' => val.push('\r'),
                        't' => val.push('\t'),
                        '"' => val.push('"'),
                        '\\' => val.push('\\'),
                        '\n' => {
                            line_no += 1;
                            val.push('\\');
                            val.push('\n');
                        }
                        other => {
                            val.push('\\');
                            val.push(other);
                        }
                    }
                    continue;
                }
                if ch == '\n' {
                    line_no += 1;
                }
                val.push(ch);
            }
            if !closed {
                return Err(format!(
                    "Linha {entry_line}: aspa dupla não fechada para '{key}'."
                ));
            }
            consume_trailing_comment(&normalized, &mut val_pos, entry_line, key)?;
            pos = val_pos;
            val
        } else {
            // Valor sem aspas: comentário `#` inline só é reconhecido quando precedido por espaço/tab.
            let raw_after_eq = &normalized[after_eq_start..line_slice_end];
            let trimmed = strip_inline_comment_unquoted(raw_after_eq).trim();
            pos = line_slice_end;
            if pos < bytes.len() && bytes[pos] == b'\n' {
                pos += 1;
                line_no += 1;
            }
            trimmed.to_string()
        };

        upsert_kv(&mut entries, &mut index, key.to_string(), value);
    }

    Ok(entries)
}

fn strip_export_prefix(s: &str) -> Option<&str> {
    let rest = s.strip_prefix("export")?;
    let next = rest.chars().next()?;
    if next == ' ' || next == '\t' {
        Some(rest)
    } else {
        None
    }
}

fn strip_inline_comment_unquoted(raw_after_eq: &str) -> &str {
    let bytes = raw_after_eq.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'#' && i > 0 && matches!(bytes[i - 1], b' ' | b'\t') {
            return &raw_after_eq[..i];
        }
    }
    raw_after_eq
}

fn consume_trailing_comment(
    src: &str,
    pos: &mut usize,
    entry_line: usize,
    key: &str,
) -> Result<(), String> {
    let bytes = src.as_bytes();
    while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t') {
        *pos += 1;
    }
    if *pos >= bytes.len() {
        return Ok(());
    }
    if bytes[*pos] == b'#' {
        while *pos < bytes.len() && bytes[*pos] != b'\n' {
            *pos += 1;
        }
    }
    if *pos < bytes.len() {
        if bytes[*pos] == b'\n' {
            *pos += 1;
            return Ok(());
        }
        return Err(format!(
            "Linha {entry_line}: texto inesperado após aspa de fechamento para '{key}'."
        ));
    }
    Ok(())
}

/// Serializa pares `(KEY, VAL)` em linhas `.env` seguras com aspas duplas.
pub fn serialize_dotenv(entries: &[(String, String)]) -> Result<String, String> {
    let mut out = String::new();
    for (k, v) in entries {
        if !is_valid_env_key(k) {
            return Err(format!("Nome de variável inválido: '{k}'."));
        }
        if !is_safe_dotenv_key(k) {
            return Err(format!(
                "Variável protegida/perigosa não permitida em perfil .env: '{k}'."
            ));
        }
        out.push_str(k);
        out.push_str("=\"");
        for ch in v.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                other => out.push(other),
            }
        }
        out.push_str("\"\n");
    }
    Ok(out)
}

/// Faz o parsing de pares `KEY\0VAL\0` binários lidos da entrada padrão (`--from-nul`).
pub fn parse_nul_pairs(bytes: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut entries = Vec::new();
    let mut index = HashMap::new();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(k_rel) = bytes[pos..].iter().position(|&b| b == 0) else {
            return Err("Entrada --from-nul truncada: chave sem terminador NUL.".to_string());
        };
        let key = std::str::from_utf8(&bytes[pos..pos + k_rel])
            .map_err(|err| format!("Chave UTF-8 inválida na entrada --from-nul: {err}"))?;
        if !is_valid_env_key(key) {
            return Err(format!("Nome de variável inválido na entrada --from-nul: '{key}'."));
        }
        if !is_safe_dotenv_key(key) {
            return Err(format!(
                "Variável protegida/perigosa não permitida na entrada --from-nul: '{key}'."
            ));
        }
        pos += k_rel + 1;

        let Some(v_rel) = bytes[pos..].iter().position(|&b| b == 0) else {
            return Err(format!(
                "Entrada --from-nul incompleta: valor de '{key}' sem terminador NUL."
            ));
        };
        let val = std::str::from_utf8(&bytes[pos..pos + v_rel])
            .map_err(|err| format!("Valor UTF-8 inválido para '{key}': {err}"))?;
        pos += v_rel + 1;

        upsert_kv(&mut entries, &mut index, key.to_string(), val.to_string());
    }

    Ok(entries)
}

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
    atomic_write_bytes(&target, serialized.as_bytes(), Some(0o600))
        .map_err(|err| format!("Erro ao gravar perfil '{}': {err}", sanitize_terminal_path(&target)))?;
    Ok(target)
}

pub fn load_env_profile(envs_dir: &Path, profile: &str) -> Result<Vec<(String, String)>, String> {
    let path = profile_path_in_dir(envs_dir, profile)?;
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(format!(
                "Perfil '{profile}' não encontrado em {}.",
                sanitize_terminal_path(&path)
            ));
        }
        Err(err) => {
            return Err(format!(
                "Erro ao ler perfil '{}': {err}",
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

fn is_env_var_reference(val: &str) -> bool {
    let Some(rest) = val.strip_prefix('$') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let inner = rest
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(rest);
    !inner.is_empty()
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn looks_like_credential_url(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once("://") else {
        return false;
    };
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let Some((creds, host)) = authority.rsplit_once('@') else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    let Some((user, pass)) = creds.split_once(':') else {
        return false;
    };
    !user.is_empty() && !pass.is_empty() && !is_env_var_reference(pass)
}

fn looks_like_jwt(s: &str) -> bool {
    if !s.starts_with("eyJ") {
        return false;
    }
    let mut parts = s.split('.');
    let (Some(header), Some(payload), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if header.len() < 10 || payload.len() < 10 || sig.len() < 8 {
        return false;
    }
    let is_b64url = |seg: &str| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
    };
    is_b64url(header) && is_b64url(payload) && is_b64url(sig)
}

/// Verifica se uma entrada `(key, value)` contém um provável segredo para fins de mascaramento.
pub fn is_sensitive_env(key: &str, value: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    const SENSITIVE_SUFFIXES: &[&str] = &[
        "_KEY",
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
        "_PASSWD",
        "_AUTH",
        "_CREDENTIAL",
    ];
    const SENSITIVE_EXACT: &[&str] = &["TOKEN", "SECRET", "PASSWORD", "PASSWD", "AUTH"];
    const SENSITIVE_PREFIXES: &[&str] = &[
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "AKIA",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "npm_",
    ];

    if SENSITIVE_EXACT.iter().any(|&exact| upper == exact)
        || SENSITIVE_SUFFIXES.iter().any(|&suf| upper.ends_with(suf))
    {
        return true;
    }

    let trimmed = value.trim();
    if SENSITIVE_PREFIXES.iter().any(|&pref| trimmed.starts_with(pref)) {
        return true;
    }
    if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        return true;
    }
    if looks_like_credential_url(trimmed) || looks_like_jwt(trimmed) {
        return true;
    }

    gesh_engine::scrub::contains_secret(trimmed)
}

/// Mascara um valor sensível preservando no máximo os 4 primeiros e 4 últimos caracteres (`sk-p***8f2a`), ou `***` se `<= 8` chars.
pub fn mask_value(val: &str) -> String {
    let chars: Vec<char> = val.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}***{suffix}")
}

/// Formata chamadas `__gesh_env_apply_kv 'KEY' 'ESCAPED_VAL'` seguras para `eval` no Bash.
pub fn format_env_shell_commands(entries: &[(String, String)]) -> Result<String, String> {
    let mut out = String::new();
    for (k, v) in entries {
        if !is_valid_env_key(k) {
            return Err(format!("Nome de variável inválido: '{k}'."));
        }
        if !is_safe_dotenv_key(k) {
            return Err(format!(
                "Variável protegida/perigosa não permitida em shell env: '{k}'."
            ));
        }
        out.push_str("__gesh_env_apply_kv ");
        out.push_str(&posix_single_quote(k));
        out.push(' ');
        out.push_str(&posix_single_quote(v));
        out.push('\n');
    }
    Ok(out)
}

pub fn format_env_status(entries: &[(String, String)], reveal: bool) -> String {
    if entries.is_empty() {
        return "Nenhuma variável gerenciada ativa.\n".to_string();
    }
    let mut out = String::new();
    let mut masked_count = 0usize;
    for (k, v) in entries {
        let safe_k = sanitize_terminal_text(k);
        let sensitive = is_sensitive_env(k, v);
        if sensitive && !reveal {
            masked_count += 1;
            let masked = mask_value(v);
            let safe_masked = sanitize_terminal_text(&masked);
            out.push_str(&format!("  {safe_k}={safe_masked}\n"));
        } else {
            let safe_v = sanitize_terminal_text(v);
            out.push_str(&format!("  {safe_k}={safe_v}\n"));
        }
    }
    if masked_count > 0 && !reveal {
        out.push_str(&format!(
            "({masked_count} valor(es) sensível(is) mascarado(s); use --reveal para exibir)\n"
        ));
    }
    out
}

fn write_stdout_cli(s: &str) -> Result<(), CliError> {
    write_stdout(s).map_err(|err| CliError::Runtime(format!("Erro ao escrever em stdout: {err}")))
}

struct Out<'a>(Option<&'a mut dyn Write>);

impl Out<'_> {
    fn write_str(&mut self, s: &str) -> Result<(), CliError> {
        match &mut self.0 {
            None => write_stdout_cli(s),
            Some(w) => write_to_safe(*w, s)
                .map_err(|err| CliError::Runtime(format!("Erro ao escrever saída: {err}"))),
        }
    }

    fn writeln_str(&mut self, s: &str) -> Result<(), CliError> {
        let mut line = String::with_capacity(s.len() + 1);
        line.push_str(s);
        line.push('\n');
        self.write_str(&line)
    }
}

fn check_no_extra_flags_or_args(
    args: &[String],
    cmd_name: &str,
    on_help: fn(),
) -> Result<bool, CliError> {
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && (arg == "--help" || arg == "-h") {
            on_help();
            return Ok(true);
        }
        if !end_of_flags && arg.starts_with('-') {
            return Err(CliError::Usage(format!(
                "Flag desconhecida em `{cmd_name}`: {arg}"
            )));
        }
        return Err(CliError::Usage(format!(
            "Argumento inesperado em `{cmd_name}`: {arg}"
        )));
    }
    Ok(false)
}

fn format_sanitized_list(items: &[String], sep: &str) -> String {
    items
        .iter()
        .map(|s| sanitize_terminal_text(s))
        .collect::<Vec<_>>()
        .join(sep)
}

/// Ponto de entrada CLI para `gesh path ...`.
pub fn run_path_cli(args: &[String]) -> Result<(), CliError> {
    let store_path = default_paths_toml_path();
    let session_entries = current_path_entries();
    let pwd = current_pwd();
    let home = home_dir();

    match args.first().map(String::as_str) {
        Some("add") => {
            let mut opts = AddPathOptions::default();
            let mut dirs = Vec::new();
            let mut end_of_flags = false;
            for arg in &args[1..] {
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                } else if !end_of_flags && arg.starts_with("--") {
                    match arg.as_str() {
                        "--append" => opts.append = true,
                        "--move" => opts.move_existing = true,
                        "--session" => opts.session_only = true,
                        "--force" => opts.force = true,
                        "--dry-run" => opts.dry_run = true,
                        "--shell" => opts.shell = true,
                        "--help" => {
                            print_path_help();
                            return Ok(());
                        }
                        other => {
                            return Err(CliError::Usage(format!(
                                "Flag desconhecida em `path add`: {other}"
                            )));
                        }
                    }
                } else if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
                    for ch in arg[1..].chars() {
                        match ch {
                            'a' => opts.append = true,
                            'm' => opts.move_existing = true,
                            's' => opts.session_only = true,
                            'f' => opts.force = true,
                            'n' => opts.dry_run = true,
                            'h' => {
                                print_path_help();
                                return Ok(());
                            }
                            other => {
                                return Err(CliError::Usage(format!(
                                    "Flag desconhecida em `path add`: -{other}"
                                )));
                            }
                        }
                    }
                } else {
                    dirs.push(arg.clone());
                }
            }

            if dirs.is_empty() {
                return Err(CliError::Usage(
                    "Uso: gesh path add [-a|--append] [-m|--move] [-s|--session] [-f|--force] [-n|--dry-run] [--shell] <dir...>"
                        .to_string(),
                ));
            }

            let mut resolved = Vec::with_capacity(dirs.len());
            for raw in &dirs {
                resolved.push(
                    resolve_dir_path(raw, &pwd, &home, opts.force).map_err(CliError::Runtime)?,
                );
            }

            let mut store = if opts.session_only {
                PathStore::default()
            } else {
                load_path_store(&store_path).map_err(CliError::Runtime)?
            };

            let report = apply_path_add(&mut store, &session_entries, &resolved, opts);

            if opts.dry_run {
                let target_desc = if opts.session_only {
                    "apenas sessão"
                } else {
                    "sessão + paths.toml"
                };
                let pos_desc = if opts.append { "append" } else { "prepend" };
                eprintln!(
                    "[dry-run] ({target_desc}, {pos_desc}) adicionados=[{}], movidos=[{}], ignorados=[{}]",
                    format_sanitized_list(&report.added, ", "),
                    format_sanitized_list(&report.moved, ", "),
                    format_sanitized_list(&report.skipped_existing, ", ")
                );
                eprintln!(
                    "[dry-run] PATH resultante: {}",
                    format_sanitized_list(&report.new_path_entries, ":")
                );
                return Ok(());
            }

            if !opts.session_only && report.store_changed {
                save_path_store(&store_path, &store).map_err(CliError::Runtime)?;
            }

            if !report.skipped_existing.is_empty() {
                eprintln!(
                    "gesh path: já presente no PATH (use -m/--move para reposicionar): {}",
                    format_sanitized_list(&report.skipped_existing, ", ")
                );
            }
            if !report.added.is_empty() || !report.moved.is_empty() {
                let mut parts = Vec::new();
                if !report.added.is_empty() {
                    parts.push(format!(
                        "adicionado: {}",
                        format_sanitized_list(&report.added, ", ")
                    ));
                }
                if !report.moved.is_empty() {
                    parts.push(format!(
                        "reposicionado: {}",
                        format_sanitized_list(&report.moved, ", ")
                    ));
                }
                let scope = if opts.session_only {
                    "sessão"
                } else {
                    "persistido"
                };
                eprintln!("gesh path ({scope}): {}", parts.join("; "));
            }

            if opts.shell && report.path_changed {
                write_stdout_cli(&format_path_shell_commands(&report.new_path_entries))?;
            } else if !opts.shell && report.path_changed {
                eprintln!(
                    "Dica: no Bash interativo use `gesh_add_path` / `add_path` para atualizar o $PATH da sessão atual."
                );
            }
            Ok(())
        }
        Some("rm" | "remove") => {
            let mut opts = RmPathOptions::default();
            let mut dirs = Vec::new();
            let mut end_of_flags = false;
            for arg in &args[1..] {
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                } else if !end_of_flags && arg.starts_with("--") {
                    match arg.as_str() {
                        "--dry-run" => opts.dry_run = true,
                        "--shell" => opts.shell = true,
                        "--help" => {
                            print_path_help();
                            return Ok(());
                        }
                        other => {
                            return Err(CliError::Usage(format!(
                                "Flag desconhecida em `path rm`: {other}"
                            )));
                        }
                    }
                } else if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
                    for ch in arg[1..].chars() {
                        match ch {
                            'n' => opts.dry_run = true,
                            'h' => {
                                print_path_help();
                                return Ok(());
                            }
                            other => {
                                return Err(CliError::Usage(format!(
                                    "Flag desconhecida em `path rm`: -{other}"
                                )));
                            }
                        }
                    }
                } else {
                    dirs.push(arg.clone());
                }
            }

            if dirs.is_empty() {
                return Err(CliError::Usage(
                    "Uso: gesh path rm|remove [--shell] <dir...>".to_string(),
                ));
            }

            let mut candidate_groups = Vec::with_capacity(dirs.len());
            for raw in &dirs {
                candidate_groups.push(
                    resolve_rm_candidates(raw, &pwd, &home).map_err(CliError::Runtime)?,
                );
            }

            let mut store = load_path_store(&store_path).map_err(CliError::Runtime)?;
            let report = apply_path_rm(&mut store, &session_entries, &candidate_groups);

            if opts.dry_run {
                eprintln!(
                    "[dry-run] removidos=[{}]",
                    format_sanitized_list(&report.removed, ", ")
                );
                eprintln!(
                    "[dry-run] PATH resultante: {}",
                    format_sanitized_list(&report.new_path_entries, ":")
                );
                return Ok(());
            }

            if report.store_changed {
                save_path_store(&store_path, &store).map_err(CliError::Runtime)?;
            }

            if report.removed.is_empty() {
                eprintln!("gesh path: nenhuma entrada correspondente encontrada para remoção.");
            } else {
                eprintln!(
                    "gesh path: removido: {}",
                    format_sanitized_list(&report.removed, ", ")
                );
            }

            if opts.shell && report.path_changed {
                write_stdout_cli(&format_path_shell_commands(&report.new_path_entries))?;
            }
            Ok(())
        }
        Some("list") => {
            if check_no_extra_flags_or_args(&args[1..], "path list", print_path_help)? {
                return Ok(());
            }
            let store = match load_path_store(&store_path) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Aviso: {err}");
                    PathStore::default()
                }
            };
            write_stdout_cli(&format_path_list(&store, &session_entries))
        }
        Some("export") => {
            if check_no_extra_flags_or_args(&args[1..], "path export", print_path_help)? {
                return Ok(());
            }
            let store = load_path_store(&store_path).map_err(CliError::Runtime)?;
            let merged = merge_paths(&store, &session_entries);
            write_stdout_cli(&format_path_shell_commands(&merged))
        }
        Some("--help" | "-h" | "help") => {
            print_path_help();
            Ok(())
        }
        Some(other) => Err(CliError::Usage(format!(
            "Subcomando desconhecido para `path`: '{other}'. Use `gesh path --help`."
        ))),
        None => {
            print_path_help();
            Err(CliError::Usage(
                "Informe um subcomando para `gesh path` (add, rm, list, export).".to_string(),
            ))
        }
    }
}

fn print_path_help() {
    eprintln!(
        "Uso: gesh path <subcomando> [opções]\n\n\
         SUBCOMANDOS:\n  \
           add [-a|--append] [-m|--move] [-s|--session] [-f|--force] [-n|--dry-run] [--shell] <dir...>\n  \
           rm|remove [-n|--dry-run] [--shell] <dir...>\n  \
           list\n  \
           export"
    );
}

/// Ponto de entrada CLI para `gesh env ...`.
pub fn run_env_cli(args: &[String]) -> Result<(), CliError> {
    let envs_dir = default_envs_dir();
    let mut out = Out(None);
    run_env_cli_with(args, &envs_dir, None, &mut out)
}

fn run_env_cli_with(
    args: &[String],
    envs_dir: &Path,
    stdin_override: Option<&[u8]>,
    out: &mut Out<'_>,
) -> Result<(), CliError> {
    match args.first().map(String::as_str) {
        Some("load") => {
            let mut shell = false;
            let mut files = Vec::new();
            let mut end_of_flags = false;
            for arg in &args[1..] {
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                } else if !end_of_flags && arg == "--shell" {
                    shell = true;
                } else if !end_of_flags && (arg == "--help" || arg == "-h") {
                    print_env_help();
                    return Ok(());
                } else if !end_of_flags && arg.starts_with('-') {
                    return Err(CliError::Usage(format!(
                        "Flag desconhecida em `env load`: {arg}"
                    )));
                } else {
                    files.push(arg.clone());
                }
            }
            if files.is_empty() {
                files.push(".env".to_string());
            }

            let mut merged: Vec<(String, String)> = Vec::new();
            let mut index: HashMap<String, usize> = HashMap::new();
            for file in &files {
                let raw = fs::read_to_string(file)
                    .map_err(|err| CliError::Runtime(format!("Erro ao ler '{file}': {err}")))?;
                let parsed = parse_dotenv(&raw)
                    .map_err(|err| CliError::Runtime(format!("Erro em '{file}': {err}")))?;
                for (k, v) in parsed {
                    upsert_kv(&mut merged, &mut index, k, v);
                }
            }

            if shell {
                let cmds = format_env_shell_commands(&merged).map_err(CliError::Runtime)?;
                out.write_str(&cmds)?;
                eprintln!(
                    "gesh env: {} variável(is) carregada(s) de {}.",
                    merged.len(),
                    format_sanitized_list(&files, ", ")
                );
            } else {
                out.writeln_str(&format!(
                    "gesh env: {} variável(is) lida(s) de {}:",
                    merged.len(),
                    format_sanitized_list(&files, ", ")
                ))?;
                out.write_str(&format_env_status(&merged, false))?;
            }
            Ok(())
        }
        Some("parse-stdin") => {
            let mut shell = false;
            let mut save_profile: Option<String> = None;
            let mut end_of_flags = false;
            let mut i = 1usize;
            while i < args.len() {
                let arg = &args[i];
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                if !end_of_flags {
                    if arg == "--shell" {
                        shell = true;
                    } else if arg == "--save" {
                        i += 1;
                        let Some(prof) = args.get(i) else {
                            return Err(CliError::Usage(
                                "Faltou nome do perfil após `--save`.".to_string(),
                            ));
                        };
                        save_profile = Some(prof.clone());
                    } else if let Some(prof) = arg.strip_prefix("--save=") {
                        save_profile = Some(prof.to_string());
                    } else if arg == "--help" || arg == "-h" {
                        print_env_help();
                        return Ok(());
                    } else if arg.starts_with('-') {
                        return Err(CliError::Usage(format!(
                            "Flag desconhecida em `env parse-stdin`: {arg}"
                        )));
                    } else {
                        return Err(CliError::Usage(format!(
                            "Argumento inesperado em `env parse-stdin`: {arg}"
                        )));
                    }
                } else {
                    return Err(CliError::Usage(format!(
                        "Argumento inesperado em `env parse-stdin`: {arg}"
                    )));
                }
                i += 1;
            }

            if let Some(ref prof) = save_profile {
                validate_profile_name(prof).map_err(CliError::Usage)?;
            }

            let raw = if let Some(bytes) = stdin_override {
                String::from_utf8(bytes.to_vec()).map_err(|err| {
                    CliError::Runtime(format!("Entrada padrão UTF-8 inválida: {err}"))
                })?
            } else {
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|err| CliError::Runtime(format!("Erro ao ler entrada padrão: {err}")))?;
                buf
            };
            let entries = parse_dotenv(&raw).map_err(CliError::Runtime)?;

            if let Some(ref prof) = save_profile {
                let path =
                    save_env_profile(envs_dir, prof, &entries, true).map_err(CliError::Runtime)?;
                eprintln!(
                    "gesh env: perfil '{prof}' atualizado em {} (0600).",
                    sanitize_terminal_path(&path)
                );
            }

            if shell {
                let cmds = format_env_shell_commands(&entries).map_err(CliError::Runtime)?;
                out.write_str(&cmds)?;
                eprintln!(
                    "gesh env: {} variável(is) aplicada(s) da entrada padrão.",
                    entries.len()
                );
            } else {
                out.writeln_str(&format!(
                    "gesh env: {} variável(is) analisada(s):",
                    entries.len()
                ))?;
                out.write_str(&format_env_status(&entries, false))?;
            }
            Ok(())
        }
        Some("save") => {
            let mut profile: Option<String> = None;
            let mut from_file: Option<String> = None;
            let mut from_nul = false;
            let mut merge = false;
            let mut end_of_flags = false;
            let mut i = 1usize;
            while i < args.len() {
                let arg = &args[i];
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                } else if !end_of_flags && arg == "--from-nul" {
                    from_nul = true;
                } else if !end_of_flags && arg == "--merge" {
                    merge = true;
                } else if !end_of_flags && arg == "--from" {
                    i += 1;
                    let Some(path) = args.get(i) else {
                        return Err(CliError::Usage(
                            "Faltou caminho após `--from`.".to_string(),
                        ));
                    };
                    from_file = Some(path.clone());
                } else if !end_of_flags && arg.starts_with("--from=") {
                    from_file = Some(arg["--from=".len()..].to_string());
                } else if !end_of_flags && (arg == "--help" || arg == "-h") {
                    print_env_help();
                    return Ok(());
                } else if !end_of_flags && arg.starts_with('-') {
                    return Err(CliError::Usage(format!(
                        "Flag desconhecida em `env save`: {arg}"
                    )));
                } else if profile.is_none() {
                    profile = Some(arg.clone());
                } else {
                    return Err(CliError::Usage(format!(
                        "Argumento extra inesperado em `env save`: {arg}"
                    )));
                }
                i += 1;
            }

            let Some(profile) = profile else {
                return Err(CliError::Usage(
                    "Uso: gesh env save <perfil> [--from <arquivo> | --from-nul]".to_string(),
                ));
            };
            validate_profile_name(&profile).map_err(CliError::Usage)?;

            if from_file.is_some() && from_nul {
                return Err(CliError::Usage(
                    "Use apenas um entre `--from <arquivo>` e `--from-nul`.".to_string(),
                ));
            }

            let entries = if let Some(path) = from_file {
                let raw = fs::read_to_string(&path)
                    .map_err(|err| CliError::Runtime(format!("Erro ao ler '{path}': {err}")))?;
                parse_dotenv(&raw)
                    .map_err(|err| CliError::Runtime(format!("Erro em '{path}': {err}")))?
            } else if from_nul {
                let buf = if let Some(bytes) = stdin_override {
                    bytes.to_vec()
                } else {
                    let mut v = Vec::new();
                    io::stdin().read_to_end(&mut v).map_err(|err| {
                        CliError::Runtime(format!("Erro ao ler stdin (--from-nul): {err}"))
                    })?;
                    v
                };
                parse_nul_pairs(&buf).map_err(CliError::Runtime)?
            } else {
                return Err(CliError::Usage(
                    "Informe `--from <arquivo>` ou `--from-nul` para salvar o perfil."
                        .to_string(),
                ));
            };

            let saved_path =
                save_env_profile(envs_dir, &profile, &entries, merge).map_err(CliError::Runtime)?;
            out.writeln_str(&format!(
                "Perfil '{profile}' salvo com {} variável(is) em {} (permissões 0600).",
                entries.len(),
                sanitize_terminal_path(&saved_path)
            ))?;
            Ok(())
        }
        Some("use") => {
            let mut shell = false;
            let mut profile: Option<String> = None;
            let mut end_of_flags = false;
            for arg in &args[1..] {
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                    continue;
                }
                if !end_of_flags && arg == "--shell" {
                    shell = true;
                } else if !end_of_flags && (arg == "--help" || arg == "-h") {
                    print_env_help();
                    return Ok(());
                } else if !end_of_flags && arg.starts_with('-') {
                    return Err(CliError::Usage(format!(
                        "Flag desconhecida em `env use`: {arg}"
                    )));
                } else if profile.is_none() {
                    profile = Some(arg.clone());
                } else {
                    return Err(CliError::Usage(format!(
                        "Argumento extra inesperado em `env use`: {arg}"
                    )));
                }
            }
            let Some(profile) = profile else {
                return Err(CliError::Usage(
                    "Uso: gesh env use [--shell] <perfil>".to_string(),
                ));
            };
            validate_profile_name(&profile).map_err(CliError::Usage)?;
            let entries = load_env_profile(envs_dir, &profile).map_err(CliError::Runtime)?;
            if shell {
                let cmds = format_env_shell_commands(&entries).map_err(CliError::Runtime)?;
                out.write_str(&cmds)?;
                eprintln!(
                    "gesh env: perfil '{profile}' aplicado ({} variável(is)).",
                    entries.len()
                );
            } else {
                out.writeln_str(&format!(
                    "Perfil '{profile}' ({} variável(is)):",
                    entries.len()
                ))?;
                out.write_str(&format_env_status(&entries, false))?;
            }
            Ok(())
        }
        Some("rm") => {
            let mut profile: Option<String> = None;
            let mut end_of_flags = false;
            for arg in &args[1..] {
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                    continue;
                }
                if !end_of_flags && (arg == "--help" || arg == "-h") {
                    print_env_help();
                    return Ok(());
                }
                if !end_of_flags && arg.starts_with('-') {
                    return Err(CliError::Usage(format!(
                        "Flag desconhecida em `env rm`: {arg}"
                    )));
                }
                if profile.is_none() {
                    profile = Some(arg.clone());
                } else {
                    return Err(CliError::Usage(format!(
                        "Argumento extra inesperado em `env rm`: {arg}"
                    )));
                }
            }
            let Some(profile) = profile else {
                return Err(CliError::Usage("Uso: gesh env rm <perfil>".to_string()));
            };
            validate_profile_name(&profile).map_err(CliError::Usage)?;
            let removed_path = remove_env_profile(envs_dir, &profile).map_err(CliError::Runtime)?;
            out.writeln_str(&format!(
                "Perfil '{profile}' removido ({}).",
                sanitize_terminal_path(&removed_path)
            ))?;
            Ok(())
        }
        Some("profiles") => {
            if check_no_extra_flags_or_args(&args[1..], "env profiles", print_env_help)? {
                return Ok(());
            }
            let profiles = list_env_profiles(envs_dir).map_err(CliError::Runtime)?;
            if profiles.is_empty() {
                out.writeln_str(&format!(
                    "Nenhum perfil salvo em {}.",
                    sanitize_terminal_path(envs_dir)
                ))?;
            } else {
                for p in profiles {
                    out.writeln_str(&p)?;
                }
            }
            Ok(())
        }
        Some("status") => {
            let mut from_nul = false;
            let mut reveal = false;
            let mut end_of_flags = false;
            for arg in &args[1..] {
                if !end_of_flags && arg == "--" {
                    end_of_flags = true;
                    continue;
                }
                if !end_of_flags {
                    match arg.as_str() {
                        "--from-nul" => from_nul = true,
                        "--reveal" => reveal = true,
                        "--help" | "-h" => {
                            print_env_help();
                            return Ok(());
                        }
                        other if other.starts_with('-') => {
                            return Err(CliError::Usage(format!(
                                "Flag desconhecida em `env status`: {other}"
                            )));
                        }
                        other => {
                            return Err(CliError::Usage(format!(
                                "Argumento inesperado em `env status`: {other}"
                            )));
                        }
                    }
                } else {
                    return Err(CliError::Usage(format!(
                        "Argumento inesperado em `env status`: {arg}"
                    )));
                }
            }
            let entries = if from_nul {
                let buf = if let Some(bytes) = stdin_override {
                    bytes.to_vec()
                } else {
                    let mut v = Vec::new();
                    io::stdin().read_to_end(&mut v).map_err(|err| {
                        CliError::Runtime(format!("Erro ao ler stdin (--from-nul): {err}"))
                    })?;
                    v
                };
                parse_nul_pairs(&buf).map_err(CliError::Runtime)?
            } else {
                Vec::new()
            };
            out.write_str(&format_env_status(&entries, reveal))?;
            Ok(())
        }
        Some("--help" | "-h" | "help") => {
            print_env_help();
            Ok(())
        }
        Some(other) => Err(CliError::Usage(format!(
            "Subcomando desconhecido para `env`: '{other}'. Use `gesh env --help`."
        ))),
        None => {
            print_env_help();
            Err(CliError::Usage(
                "Informe um subcomando para `gesh env`.".to_string(),
            ))
        }
    }
}

fn print_env_help() {
    eprintln!(
        "Uso: gesh env <subcomando> [opções]\n\n\
         SUBCOMANDOS:\n  \
           load [--shell] [arquivo...]              (padrão: .env)\n  \
           parse-stdin [--shell] [--save <perfil>]\n  \
           save <perfil> [--from <arq> | --from-nul]\n  \
           use [--shell] <perfil>\n  \
           rm <perfil>\n  \
           profiles\n  \
           status [--from-nul] [--reveal]"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn path_add_dedup_order_move_and_rm() {
        let mut store = PathStore::default();
        let initial = vec!["/usr/bin".to_string(), "/bin".to_string()];

        // Prepend /opt/a e depois /opt/b -> /opt/b fica na frente de /opt/a
        let r1 = apply_path_add(
            &mut store,
            &initial,
            &["/opt/a".to_string()],
            AddPathOptions::default(),
        );
        assert!(r1.path_changed && r1.store_changed);
        assert_eq!(r1.new_path_entries, vec!["/opt/a", "/usr/bin", "/bin"]);
        assert_eq!(store.prepend, vec!["/opt/a"]);

        let r2 = apply_path_add(
            &mut store,
            &r1.new_path_entries,
            &["/opt/b".to_string()],
            AddPathOptions::default(),
        );
        assert_eq!(
            r2.new_path_entries,
            vec!["/opt/b", "/opt/a", "/usr/bin", "/bin"]
        );
        assert_eq!(store.prepend, vec!["/opt/b", "/opt/a"]);

        // Re-adicionar sem -m não duplica nem move
        let r3 = apply_path_add(
            &mut store,
            &r2.new_path_entries,
            &["/opt/a".to_string()],
            AddPathOptions::default(),
        );
        assert!(!r3.path_changed && !r3.store_changed);
        assert_eq!(r3.skipped_existing, vec!["/opt/a"]);
        assert_eq!(
            r3.new_path_entries,
            vec!["/opt/b", "/opt/a", "/usr/bin", "/bin"]
        );

        // -m reposiciona para o início; -a -m move para o fim (append)
        let r4 = apply_path_add(
            &mut store,
            &r3.new_path_entries,
            &["/opt/a".to_string()],
            AddPathOptions {
                move_existing: true,
                ..Default::default()
            },
        );
        assert_eq!(
            r4.new_path_entries,
            vec!["/opt/a", "/opt/b", "/usr/bin", "/bin"]
        );
        assert_eq!(store.prepend, vec!["/opt/a", "/opt/b"]);

        let r5 = apply_path_add(
            &mut store,
            &r4.new_path_entries,
            &["/opt/a".to_string()],
            AddPathOptions {
                append: true,
                move_existing: true,
                ..Default::default()
            },
        );
        assert_eq!(
            r5.new_path_entries,
            vec!["/opt/b", "/usr/bin", "/bin", "/opt/a"]
        );
        assert_eq!(store.prepend, vec!["/opt/b"]);
        assert_eq!(store.append, vec!["/opt/a"]);

        // --session não altera store
        let r6 = apply_path_add(
            &mut store,
            &r5.new_path_entries,
            &["/tmp/sess".to_string()],
            AddPathOptions {
                session_only: true,
                ..Default::default()
            },
        );
        assert!(r6.path_changed);
        assert!(!r6.store_changed);
        assert_eq!(
            r6.new_path_entries,
            vec!["/tmp/sess", "/opt/b", "/usr/bin", "/bin", "/opt/a"]
        );
        assert_eq!(store.prepend, vec!["/opt/b"]);
        assert_eq!(store.append, vec!["/opt/a"]);

        // merge_paths preserva prepend[0] primeiro, sessão no meio, append no fim, sem duplicatas
        let merged = merge_paths(
            &store,
            &[
                "/usr/bin".to_string(),
                "/opt/a".to_string(),
                "/bin".to_string(),
                "/usr/bin".to_string(),
            ],
        );
        assert_eq!(merged, vec!["/opt/b", "/usr/bin", "/bin", "/opt/a"]);

        // rm remove tanto da sessão quanto de paths.toml
        let r7 = apply_path_rm(
            &mut store,
            &r6.new_path_entries,
            &[vec!["/opt/b".to_string()], vec!["/opt/a".to_string()]],
        );
        assert!(r7.path_changed && r7.store_changed);
        assert_eq!(r7.new_path_entries, vec!["/tmp/sess", "/usr/bin", "/bin"]);
        assert!(store.prepend.is_empty());
        assert!(store.append.is_empty());
    }

    #[test]
    fn path_resolution_tilde_relative_force_and_nul_rejection() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let work = home.join("work");
        let existing = work.join("bin");
        fs::create_dir_all(&existing).unwrap();

        let home_str = home.to_string_lossy().into_owned();
        let work_str = work.to_string_lossy().into_owned();

        // Tilde + relativo contra $PWD
        let r_tilde = resolve_dir_path("~/work/bin", "/somewhere", &home_str, false).unwrap();
        assert_eq!(Path::new(&r_tilde), fs::canonicalize(&existing).unwrap());

        let r_rel = resolve_dir_path("./bin", &work_str, &home_str, false).unwrap();
        assert_eq!(Path::new(&r_rel), fs::canonicalize(&existing).unwrap());

        // Inexistente falha sem --force e normaliza lexicalmente com --force
        assert!(resolve_dir_path("./missing/../ghost", &work_str, &home_str, false).is_err());
        let r_forced =
            resolve_dir_path("./missing/../ghost", &work_str, &home_str, true).unwrap();
        assert_eq!(r_forced, format!("{work_str}/ghost"));

        // Arquivo comum é rejeitado mesmo com --force
        let regular_file = work.join("file.txt");
        fs::write(&regular_file, b"hi").unwrap();
        assert!(resolve_dir_path("file.txt", &work_str, &home_str, true).is_err());

        // Byte NUL rejeitado
        assert!(resolve_dir_path("bin\0evil", &work_str, &home_str, true).is_err());
    }

    #[test]
    fn path_store_atomic_roundtrip_and_osc_sanitization() {
        let tmp = TempDir::new().unwrap();
        let toml_path = tmp.path().join("gesh").join("paths.toml");
        let store = PathStore {
            prepend: vec!["/home/u/.local/bin".to_string(), "/opt/tools".to_string()],
            append: vec!["/opt/legacy".to_string()],
        };
        save_path_store(&toml_path, &store).unwrap();
        let loaded = load_path_store(&toml_path).unwrap();
        assert_eq!(loaded, store);

        // Quote POSIX sem OSC 1337 redundante (init.bash emite gesh_path autenticado após eval)
        let shell_out = format_path_shell_commands(&[
            "/dir with 'quote'".to_string(),
            "/bad\x07\x1b\r\npath".to_string(),
        ]);
        assert_eq!(
            shell_out,
            "export PATH='/dir with '\\''quote'\\'':/bad\x07\x1b\r\npath'\n"
        );
        assert!(!shell_out.contains("1337;gesh_path"));
    }

    #[test]
    fn parse_dotenv_handles_quotes_comments_crlf_and_blocks_shell_injection() {
        let tmp = TempDir::new().unwrap();
        let pwn_marker = tmp.path().join("pwned");
        let input = format!(
            "\u{feff}# Comentário inicial\r\n\
             \r\n\
             export SIMPLE=hello_world\r\n\
             TRIMMED =  spaced value   # comentário inline\r\n\
             HASH_INSIDE=foo#bar\r\n\
             WITH_EQ=postgres://user:pass@localhost:5432/db?sslmode=require\r\n\
             SINGLE='literal\\n$(touch {})#not_comment'\r\n\
             DOUBLE=\"line1\\nline2\\t\\\"quoted\\\"\\\\end\" # trailing\r\n\
             UNQUOTED_CMD=$(touch {})\r\n\
             BACKTICK=`touch {}`\r\n",
            pwn_marker.display(),
            pwn_marker.display(),
            pwn_marker.display(),
        );

        let parsed = parse_dotenv(&input).unwrap();
        assert!(!pwn_marker.exists(), "parse_dotenv não pode executar shell!");

        let map: HashMap<_, _> = parsed.iter().cloned().collect();
        assert_eq!(map["SIMPLE"], "hello_world");
        assert_eq!(map["TRIMMED"], "spaced value");
        assert_eq!(map["HASH_INSIDE"], "foo#bar");
        assert_eq!(
            map["WITH_EQ"],
            "postgres://user:pass@localhost:5432/db?sslmode=require"
        );
        assert_eq!(
            map["SINGLE"],
            format!("literal\\n$(touch {})#not_comment", pwn_marker.display())
        );
        assert_eq!(map["DOUBLE"], "line1\nline2\t\"quoted\"\\end");
        assert_eq!(map["UNQUOTED_CMD"], format!("$(touch {})", pwn_marker.display()));
        assert_eq!(map["BACKTICK"], format!("`touch {}`", pwn_marker.display()));

        // Nomes inválidos são rejeitados
        assert!(parse_dotenv("123BAD=1").is_err());
        assert!(parse_dotenv("BAD-NAME=1").is_err());
        assert!(parse_dotenv("NO_EQUALS").is_err());
        assert!(parse_dotenv("UNCLOSED=\"abc").is_err());
        assert!(parse_dotenv("UNCLOSED='abc").is_err());

        // Roundtrip de serialização preserva caracteres especiais
        let serialized = serialize_dotenv(&parsed).unwrap();
        let reparsed = parse_dotenv(&serialized).unwrap();
        assert_eq!(reparsed, parsed);

        // Saída Bash usa __gesh_env_apply_kv com single-quotes POSIX
        let bash = format_env_shell_commands(&[("A".into(), "x'$(id)".into())]).unwrap();
        assert_eq!(bash, "__gesh_env_apply_kv 'A' 'x'\\''$(id)'\n");
    }

    #[test]
    fn profile_validation_rejects_traversal_and_sets_strict_unix_perms() {
        for bad in [
            "",
            ".",
            "..",
            "a..b",
            "../evil",
            "foo/bar",
            "foo\\bar",
            ".hidden",
            "-dash",
            "bad name",
            "bad\0name",
        ] {
            assert!(
                validate_profile_name(bad).is_err(),
                "Perfil '{bad}' deveria ser rejeitado"
            );
        }

        for good in ["dev", "prod-1", "staging_us.east"] {
            assert!(validate_profile_name(good).is_ok());
        }

        let tmp = TempDir::new().unwrap();
        let envs_dir = tmp.path().join("envs");
        let entries = vec![
            ("OPENAI_API_KEY".to_string(), "sk-proj1234567890abcd".to_string()),
            ("APP_ENV".to_string(), "prod".to_string()),
        ];

        let saved_path = save_env_profile(&envs_dir, "prod", &entries, false).unwrap();
        assert_eq!(saved_path, envs_dir.join("prod.env"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&envs_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "envs/ deve ter permissão 0700");
            assert_eq!(file_mode, 0o600, "perfil .env deve ter permissão 0600");
        }

        let loaded = load_env_profile(&envs_dir, "prod").unwrap();
        assert_eq!(loaded, entries);
        assert_eq!(list_env_profiles(&envs_dir).unwrap(), vec!["prod"]);

        // Merge preserva chaves anteriores e atualiza existentes
        let updated_path = save_env_profile(
            &envs_dir,
            "prod",
            &[("APP_ENV".to_string(), "staging".to_string()), ("PORT".to_string(), "8080".to_string())],
            true,
        )
        .unwrap();
        assert_eq!(updated_path, saved_path);
        let reloaded = load_env_profile(&envs_dir, "prod").unwrap();
        assert_eq!(
            reloaded,
            vec![
                ("OPENAI_API_KEY".to_string(), "sk-proj1234567890abcd".to_string()),
                ("APP_ENV".to_string(), "staging".to_string()),
                ("PORT".to_string(), "8080".to_string()),
            ]
        );

        remove_env_profile(&envs_dir, "prod").unwrap();
        assert!(list_env_profiles(&envs_dir).unwrap().is_empty());
    }

    #[test]
    fn from_nul_and_secret_masking() {
        let nul_bytes = b"API_KEY\0sk-proj-secret8f2a\0EMPTY\0\0MULTI\0line1\nline2\0APP_NAME\0gesh\0";
        let pairs = parse_nul_pairs(nul_bytes).unwrap();
        assert_eq!(
            pairs,
            vec![
                ("API_KEY".to_string(), "sk-proj-secret8f2a".to_string()),
                ("EMPTY".to_string(), String::new()),
                ("MULTI".to_string(), "line1\nline2".to_string()),
                ("APP_NAME".to_string(), "gesh".to_string()),
            ]
        );

        assert!(parse_nul_pairs(b"KEY_ONLY").is_err());
        assert!(parse_nul_pairs(b"KEY\0UNTERM").is_err());
        assert!(parse_nul_pairs(b"BAD-KEY\0val\0").is_err());

        // Mascaramento
        assert_eq!(mask_value("sk-proj-secret8f2a"), "sk-p***8f2a");
        assert_eq!(mask_value("short123"), "***");
        assert_eq!(mask_value("123456789"), "1234***6789");

        assert!(is_sensitive_env("OPENAI_API_KEY", "anything"));
        assert!(is_sensitive_env("TOKEN", "abc"));
        assert!(is_sensitive_env("MY_VAR", "ghp_1234567890"));
        assert!(is_sensitive_env("CUSTOM", "Bearer xyz123456789"));
        assert!(!is_sensitive_env("APP_NAME", "gesh"));

        let masked = format_env_status(&pairs, false);
        assert!(masked.contains("API_KEY=sk-p***8f2a"));
        assert!(masked.contains("APP_NAME=gesh"));
        assert!(masked.contains("--reveal"));

        let revealed = format_env_status(&pairs, true);
        assert!(revealed.contains("API_KEY=sk-proj-secret8f2a"));
        assert!(!revealed.contains("--reveal"));
    }

    #[test]
    fn path_list_tags_multi_arg_add_and_dotenv_edge_cases() {
        let tmp = TempDir::new().unwrap();
        let existing_dir = tmp.path().join("ok");
        fs::create_dir_all(&existing_dir).unwrap();
        let ok_str = existing_dir.to_string_lossy().into_owned();
        let missing_pre = tmp.path().join("missing_pre").to_string_lossy().into_owned();
        let missing_app = tmp.path().join("missing_app").to_string_lossy().into_owned();

        let mut store = PathStore::default();
        let rep = apply_path_add(
            &mut store,
            std::slice::from_ref(&ok_str),
            &[missing_pre.clone(), "/tmp/second".to_string()],
            AddPathOptions {
                force: true,
                ..Default::default()
            },
        );
        assert_eq!(rep.new_path_entries, vec![missing_pre.clone(), "/tmp/second".to_string(), ok_str.clone()]);
        assert_eq!(store.prepend, vec![missing_pre.clone(), "/tmp/second".to_string()]);
        store.append.push(missing_app.clone());

        let list_txt = format_path_list(&store, &[missing_pre.clone(), ok_str.clone()]);
        assert!(list_txt.contains("[persist:prepend] [ausente]"));
        assert!(list_txt.contains("[sessão]"));
        assert!(list_txt.contains("[persist:append] [ausente]"));

        // export_dir não deve ser interpretado como prefixo `export `
        let edge_env = "export_dir=/tmp/exports\nEMPTY_D=\"\"\nEMPTY_S=''\nMULTI=\"a\nb\"\nDUP=1\nDUP=2\n";
        let parsed = parse_dotenv(edge_env).unwrap();
        assert_eq!(
            parsed,
            vec![
                ("export_dir".to_string(), "/tmp/exports".to_string()),
                ("EMPTY_D".to_string(), String::new()),
                ("EMPTY_S".to_string(), String::new()),
                ("MULTI".to_string(), "a\nb".to_string()),
                ("DUP".to_string(), "2".to_string()),
            ]
        );
    }

    #[test]
    fn dotenv_key_denylist_blocks_dangerous_keys_case_insensitively() {
        let blocked = [
            "_GESH_ENV_KEYS",
            "_gesh_internal",
            "GESH_BIN",
            "gesh_active",
            "BASH_FUNC_myfn",
            "bash_func_x",
            "LD_PRELOAD",
            "ld_preload",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "LD_DEBUG",
            "ld_custom",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "dyld_framework_path",
            "HOME",
            "home",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_STATE_HOME",
            "ZDOTDIR",
            "TMPDIR",
            "PATH",
            "path",
            "CDPATH",
            "FPATH",
            "BASH_ENV",
            "bash_env",
            "ENV",
            "env",
            "BASH",
            "PROMPT_COMMAND",
            "PROMPT_DIRTRIM",
            "PS0",
            "PS1",
            "PS2",
            "PS3",
            "PS4",
            "IFS",
            "SHELLOPTS",
            "BASHOPTS",
            "GLOBIGNORE",
            "EXECIGNORE",
            "HISTFILE",
            "HISTCONTROL",
            "HISTIGNORE",
            "GLIBC_TUNABLES",
            "GCONV_PATH",
            "HOSTALIASES",
        ];

        for key in blocked {
            assert!(
                !is_safe_dotenv_key(key),
                "Chave perigosa '{key}' deveria ser bloqueada"
            );

            let dotenv_line = format!("{key}=evil_value\n");
            let err = parse_dotenv(&dotenv_line).unwrap_err();
            assert!(
                err.contains(key),
                "Erro de parse_dotenv deveria citar '{key}': {err}"
            );

            let mut nul = Vec::new();
            nul.extend_from_slice(key.as_bytes());
            nul.extend_from_slice(b"\0evil\0");
            assert!(
                parse_nul_pairs(&nul).is_err(),
                "parse_nul_pairs deveria rejeitar '{key}'"
            );

            let entries = vec![(key.to_string(), "evil".to_string())];
            assert!(
                serialize_dotenv(&entries).is_err(),
                "serialize_dotenv deveria rejeitar '{key}'"
            );
            assert!(
                format_env_shell_commands(&entries).is_err(),
                "format_env_shell_commands deveria rejeitar '{key}'"
            );
        }

        for safe in ["APP_NAME", "MY_PATH", "PATH_EXTRA", "ENV_NAME", "export_dir", "GESH"] {
            assert!(
                is_safe_dotenv_key(safe),
                "Chave segura '{safe}' deveria ser permitida"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_env_profile_refuses_symlink_target() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let envs_dir = tmp.path().join("envs");
        ensure_envs_dir(&envs_dir).unwrap();

        let outside = tmp.path().join("outside.env");
        fs::write(&outside, "SECRET=keep\n").unwrap();
        let link_path = envs_dir.join("dev.env");
        symlink(&outside, &link_path).unwrap();

        let err = save_env_profile(
            &envs_dir,
            "dev",
            &[("APP_NAME".to_string(), "gesh".to_string())],
            true,
        )
        .unwrap_err();
        assert!(
            err.contains("symlink"),
            "save_env_profile deveria recusar symlink: {err}"
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "SECRET=keep\n");
    }

    #[test]
    fn save_path_store_sets_0600_and_rejects_symlink_parent() {
        let tmp = TempDir::new().unwrap();
        let store_dir = tmp.path().join("gesh_cfg");
        let toml_path = store_dir.join("paths.toml");
        let store = PathStore {
            prepend: vec!["/opt/bin".to_string()],
            append: vec![],
        };
        save_path_store(&toml_path, &store).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let dir_mode = fs::symlink_metadata(&store_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::symlink_metadata(&toml_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "diretório pai deve ter modo 0700");
            assert_eq!(file_mode, 0o600, "paths.toml deve ter modo 0600");

            let real_dir = tmp.path().join("real_target");
            fs::create_dir_all(&real_dir).unwrap();
            let link_dir = tmp.path().join("link_dir");
            symlink(&real_dir, &link_dir).unwrap();

            assert!(ensure_envs_dir(&link_dir).is_err());
            let err = atomic_write_bytes(&link_dir.join("secret.env"), b"A=1\n", Some(0o600))
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn is_sensitive_env_detects_urls_jwts_pem_and_tokens() {
        // Credential URLs
        assert!(is_sensitive_env(
            "DATABASE_URL",
            "postgres://admin:hunter2@db.example.com:5432/app"
        ));
        assert!(is_sensitive_env(
            "WEBHOOK_DEST",
            "https://user:pass@example.com/cb?next=https://other.com"
        ));
        assert!(!is_sensitive_env("PUBLIC_URL", "https://example.com/v1"));
        assert!(!is_sensitive_env(
            "DB_TEMPLATE",
            "postgres://admin:$PGPASS@localhost/db"
        ));

        // JWTs
        assert!(is_sensitive_env(
            "SESSION_DATA",
            "eyJhbGciOiJIUzI1NiJ9.eyJ1c2VyIjoiYWxpY2UifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        ));
        assert!(is_sensitive_env(
            "PADDED_JWT",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0=.sig12345="
        ));
        assert!(!is_sensitive_env("NOT_JWT", "eyJ.a.b"));

        // PEM headers
        assert!(is_sensitive_env(
            "CERT_BODY",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE..."
        ));
        assert!(is_sensitive_env(
            "SSH_DATA",
            "-----BEGIN OPENSSH PRIVATE KEY-----"
        ));
        assert!(!is_sensitive_env(
            "PUBLIC_CERT",
            "-----BEGIN CERTIFICATE-----"
        ));

        // Additional token prefixes and trimmed Bearer
        assert!(is_sensitive_env("GITLAB", "glpat-abc12345"));
        assert!(is_sensitive_env("SLACK_BOT", "xoxb-1234-5678"));
        assert!(is_sensitive_env("SLACK_USER", "xoxp-1234-5678"));
        assert!(is_sensitive_env("NPM", "npm_AbCdEf123456"));
        assert!(is_sensitive_env("HEADER", "  bearer mytoken123  "));

        let masked = format_env_status(
            &[
                (
                    "DATABASE_URL".to_string(),
                    "postgres://admin:hunter2@db.example.com:5432/app".to_string(),
                ),
                ("GITLAB".to_string(), "glpat-supersecret99".to_string()),
                ("APP_NAME".to_string(), "gesh".to_string()),
            ],
            false,
        );
        assert!(masked.contains("DATABASE_URL=post***/app"));
        assert!(masked.contains("GITLAB=glpa***et99"));
        assert!(masked.contains("APP_NAME=gesh"));
    }

    #[test]
    fn env_cli_supports_end_of_flags_and_distinguishes_usage_errors() {
        let tmp = TempDir::new().unwrap();
        let envs_dir = tmp.path().join("envs");
        let dotenv_path = tmp.path().join("sample.env");
        fs::write(&dotenv_path, "APP_ENV=prod\nAPI_KEY=sk-proj12345678\n").unwrap();
        let dotenv_str = dotenv_path.to_string_lossy().into_owned();

        let svec = |items: &[&str]| -> Vec<String> {
            items.iter().map(|s| (*s).to_string()).collect()
        };

        // save with `--` before profile name
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        run_env_cli_with(
            &svec(&["save", "--from", &dotenv_str, "--", "prod"]),
            &envs_dir,
            None,
            &mut target,
        )
        .unwrap();
        assert!(envs_dir.join("prod.env").exists());

        // save with `-- -bad` must fail validation (not unknown flag)
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        let err = run_env_cli_with(
            &svec(&["save", "--from", &dotenv_str, "--", "-bad"]),
            &envs_dir,
            None,
            &mut target,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("Nome de perfil inválido"));

        // save with `--from-nul -- prod2`
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        run_env_cli_with(
            &svec(&["save", "--from-nul", "--", "prod2"]),
            &envs_dir,
            Some(b"FOO\0bar\0"),
            &mut target,
        )
        .unwrap();
        assert!(envs_dir.join("prod2.env").exists());

        // use `--shell -- prod`
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        run_env_cli_with(
            &svec(&["use", "--shell", "--", "prod"]),
            &envs_dir,
            None,
            &mut target,
        )
        .unwrap();
        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("__gesh_env_apply_kv 'APP_ENV' 'prod'"));
        assert!(out_str.contains("__gesh_env_apply_kv 'API_KEY' 'sk-proj12345678'"));

        // use `-- -bad` -> profile validation error, not unknown flag
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        let err = run_env_cli_with(
            &svec(&["use", "--", "-bad"]),
            &envs_dir,
            None,
            &mut target,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("Nome de perfil inválido"));

        // use missing -> Runtime error (exit 1)
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        let err = run_env_cli_with(&svec(&["use", "nonexistent"]), &envs_dir, None, &mut target)
            .unwrap_err();
        assert_eq!(err.exit_code(), 1);

        // rm `-- prod2`
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        run_env_cli_with(&svec(&["rm", "--", "prod2"]), &envs_dir, None, &mut target).unwrap();
        assert!(!envs_dir.join("prod2.env").exists());

        // rm `-- -bad` -> profile validation, not unknown flag
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        let err = run_env_cli_with(&svec(&["rm", "--", "-bad"]), &envs_dir, None, &mut target)
            .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("Nome de perfil inválido"));

        // rm `--bogus` -> unknown flag (exit 2)
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        let err =
            run_env_cli_with(&svec(&["rm", "--bogus"]), &envs_dir, None, &mut target).unwrap_err();
        assert_eq!(err.exit_code(), 2);

        // status `--from-nul --` succeeds, `-- --reveal` rejects positional arg after `--`
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        run_env_cli_with(
            &svec(&["status", "--from-nul", "--"]),
            &envs_dir,
            Some(b"FOO\0bar\0"),
            &mut target,
        )
        .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("FOO=bar"));

        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        let err = run_env_cli_with(
            &svec(&["status", "--", "--reveal"]),
            &envs_dir,
            None,
            &mut target,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);

        // parse-stdin `--shell --` succeeds, `-- --shell` rejects positional arg after `--`
        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        run_env_cli_with(
            &svec(&["parse-stdin", "--shell", "--"]),
            &envs_dir,
            Some(b"HELLO=world\n"),
            &mut target,
        )
        .unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("__gesh_env_apply_kv 'HELLO' 'world'"));

        let mut out = Vec::new();
        let mut target = Out(Some(&mut out));
        let err = run_env_cli_with(
            &svec(&["parse-stdin", "--", "--shell"]),
            &envs_dir,
            Some(b"HELLO=world\n"),
            &mut target,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn ansi_and_control_chars_sanitized_in_display_but_preserved_in_shell() {
        let evil_path = "/tmp/dir\x1b[31mRED\x07\u{009b}CSI\nFAKE".to_string();
        let store = PathStore {
            prepend: vec![evil_path.clone()],
            append: vec![],
        };
        let list_txt = format_path_list(&store, std::slice::from_ref(&evil_path));
        for line in list_txt.lines() {
            assert!(
                !line.chars().any(char::is_control),
                "Linha não deveria conter caracteres de controle: {line:?}"
            );
        }
        assert!(!list_txt.contains('\x1b'));
        assert!(!list_txt.contains('\x07'));
        assert!(!list_txt.contains('\u{009b}'));

        let env_entries = vec![
            (
                "EVIL_VAL".to_string(),
                "abc\x1b]52;c;ZHVtbXk=\x07\u{009b}xyz\nNEXT=1".to_string(),
            ),
            (
                "SECRET_TOKEN".to_string(),
                "\x1b[31msecret_mid_\x07end".to_string(),
            ),
        ];
        for reveal in [false, true] {
            let status = format_env_status(&env_entries, reveal);
            for line in status.lines() {
                assert!(
                    !line.chars().any(char::is_control),
                    "Status (reveal={reveal}) não deveria conter controle: {line:?}"
                );
            }
            assert!(!status.contains('\x1b'));
            assert!(!status.contains('\x07'));
            assert!(!status.contains('\u{009b}'));
        }

        // `--shell` preserva valor cru dentro de aspas simples POSIX
        let shell_cmds = format_env_shell_commands(&env_entries).unwrap();
        assert!(shell_cmds.contains('\x1b'));
        assert!(shell_cmds.contains("EVIL_VAL"));
    }

    #[test]
    fn write_to_safe_handles_broken_pipe() {
        struct MockWriter(io::ErrorKind);
        impl Write for MockWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(self.0, "mock io error"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut broken = MockWriter(io::ErrorKind::BrokenPipe);
        assert!(write_to_safe(&mut broken, "hello\n").is_ok());

        let mut other = MockWriter(io::ErrorKind::PermissionDenied);
        assert_eq!(
            write_to_safe(&mut other, "hello\n").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

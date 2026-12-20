use std::fs::DirEntry;
use std::path::{Path, PathBuf};

const MAX_TRAVERSED_DIRS: usize = 64;
const MAX_CANDIDATES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathFilter {
    Any,
    DirsOnly,
    ReadFile,
    FilesFirst,
    EnvFile,
    None,
}

fn count_positional_args<'a>(args: impl Iterator<Item = &'a str>) -> usize {
    let mut count = 0;
    let mut after_double_dash = false;
    for arg in args {
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                continue;
            }
            if arg.starts_with('-') && arg != "-" {
                continue;
            }
        }
        count += 1;
    }
    count
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlinePathCandidate {
    pub token_start: usize,
    pub replacement: String,
    pub ghost_suffix: String,
    pub is_dir: bool,
}

/// Determina o filtro de candidatos de caminho conforme o comando atual antes de `token_start`.
pub fn path_filter_for_buffer(buffer: &str, token_start: usize) -> PathFilter {
    let before = &buffer[..token_start.min(buffer.len())];
    let seg_start = before.rfind([';', '&', '|']).map(|i| i + 1).unwrap_or(0);
    let mut iter = before[seg_start..].split_whitespace();

    while let Some(tok) = iter.next() {
        if tok.contains('=') && !tok.starts_with('=') {
            continue;
        }
        let name = tok.rsplit('/').next().unwrap_or(tok);
        if matches!(name, "sudo" | "env" | "time" | "command") {
            continue;
        }
        return match name {
            "cd" | "pushd" | "gesh_add_path" | "add_path" => {
                if count_positional_args(iter) >= 1 {
                    PathFilter::None
                } else {
                    PathFilter::DirsOnly
                }
            }
            "rmdir" => PathFilter::DirsOnly,
            "cat" | "bat" | "less" | "more" | "head" | "tail" | "source" | "." | "wc" | "jq" => {
                PathFilter::ReadFile
            }
            "nvim" | "vim" | "vi" | "nano" | "code" | "micro" | "hx" | "emacs" | "rm" | "cp"
            | "mv" | "chmod" | "chown" => PathFilter::FilesFirst,
            "load_env" => {
                if count_positional_args(iter) >= 1 {
                    PathFilter::None
                } else {
                    PathFilter::EnvFile
                }
            }
            "gesh_env" => {
                let mut subcmd: Option<&str> = None;
                let mut saw_from = false;
                for arg in iter {
                    if subcmd.is_none() && !arg.starts_with('-') {
                        subcmd = Some(arg);
                    }
                    if arg == "--from" {
                        saw_from = true;
                    }
                }
                if subcmd == Some("load") || saw_from {
                    PathFilter::EnvFile
                } else {
                    PathFilter::Any
                }
            }
            _ => PathFilter::Any,
        };
    }

    PathFilter::Any
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathCandidate {
    pub display: String,
    pub replacement: String,
    pub is_dir: bool,
    pub is_command: bool,
    pub is_flag: bool,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResult {
    pub token_start: usize,
    pub common_replacement: Option<String>,
    pub candidates: Vec<PathCandidate>,
}

/// Fallback de completion de arquivos/diretórios quando o usuário aperta Tab
/// e não há sugestão vinda da árvore.
/// Retorna a string a ser inserida na posição do cursor (sufixo faltante).
#[allow(dead_code)]
pub fn complete_path(buffer: &str, cursor: usize, pwd: &str) -> Option<String> {
    let cursor = cursor.min(buffer.len());
    if !buffer.is_char_boundary(cursor) {
        return None;
    }
    let res = complete_path_detailed(buffer, cursor, pwd)?;
    let token = &buffer[res.token_start..cursor];

    if res.candidates.len() == 1 {
        let cand = &res.candidates[0];
        let suffix = cand.replacement.strip_prefix(token)?;
        if cand.is_dir {
            return if suffix.is_empty() {
                None
            } else {
                Some(suffix.to_string())
            };
        }
        return Some(format!("{suffix} "));
    }

    let common = res.common_replacement?;
    let suffix = common.strip_prefix(token)?;
    if suffix.is_empty() {
        None
    } else {
        Some(suffix.to_string())
    }
}

/// Completion detalhado estilo Zsh (`cd d/p/b` -> `cd Documentos/Projetos/ble/`)
/// com smart-case (tudo minúsculo = case-insensitive; qualquer maiúscula = case-sensitive).
pub fn complete_path_detailed(buffer: &str, cursor: usize, pwd: &str) -> Option<CompletionResult> {
    let home = std::env::var("HOME").ok();
    complete_path_detailed_with_home(buffer, cursor, pwd, home.as_deref())
}

pub(crate) fn complete_path_detailed_with_home(
    buffer: &str,
    cursor: usize,
    pwd: &str,
    home_dir: Option<&str>,
) -> Option<CompletionResult> {
    let cursor = cursor.min(buffer.len());
    if !buffer.is_char_boundary(cursor) {
        return None;
    }

    let before = &buffer[..cursor];
    let token_start = before
        .rfind(|c: char| c.is_whitespace())
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let token = &before[token_start..];
    let filter = path_filter_for_buffer(buffer, token_start);
    if filter == PathFilter::None {
        return None;
    }

    if token == "~" {
        if let Some(home) = home_dir {
            if Path::new(home).is_dir() {
                return Some(CompletionResult {
                    token_start,
                    common_replacement: Some("~/".to_string()),
                    candidates: vec![PathCandidate {
                        display: "~/".to_string(),
                        replacement: "~/".to_string(),
                        is_dir: true,
                        is_command: false,
                        is_flag: false,
                        description: None,
                    }],
                });
            }
        }
        return None;
    }

    let (base_dir, rep_prefix, remainder) = if let Some(rest) = token.strip_prefix("~/") {
        let home = home_dir?;
        (PathBuf::from(home), "~/".to_string(), rest)
    } else if let Some(rest) = token.strip_prefix('/') {
        (PathBuf::from("/"), "/".to_string(), rest)
    } else {
        (PathBuf::from(pwd), String::new(), token)
    };

    let raw_segments: Vec<&str> = remainder.split('/').collect();
    let last_idx = raw_segments.len() - 1;

    struct DirState {
        fs_path: PathBuf,
        rep_path: String,
    }

    let mut active_dirs = vec![DirState {
        fs_path: base_dir,
        rep_path: rep_prefix,
    }];

    for &seg in &raw_segments[..last_idx] {
        if seg.is_empty() {
            continue;
        }
        let mut next_dirs = Vec::new();
        if seg == "." || seg == ".." {
            for dir in active_dirs {
                let next_fs = dir.fs_path.join(seg);
                if next_fs.is_dir() {
                    next_dirs.push(DirState {
                        fs_path: next_fs,
                        rep_path: push_segment(&dir.rep_path, seg),
                    });
                    if next_dirs.len() >= MAX_TRAVERSED_DIRS {
                        break;
                    }
                }
            }
        } else {
            for dir in active_dirs {
                let Ok(entries) = std::fs::read_dir(&dir.fs_path) else {
                    continue;
                };
                let mut submatches: Vec<(String, PathBuf)> = Vec::new();
                for entry in entries.flatten() {
                    let Ok(name) = entry.file_name().into_string() else {
                        continue;
                    };
                    if name.starts_with('.') && !seg.starts_with('.') {
                        continue;
                    }
                    if !segment_matches(&name, seg) {
                        continue;
                    }
                    if entry_is_dir(&entry) {
                        submatches.push((name, entry.path()));
                    }
                }
                submatches.sort_by(|a, b| a.0.cmp(&b.0));
                for (name, path) in submatches {
                    next_dirs.push(DirState {
                        fs_path: path,
                        rep_path: push_segment(&dir.rep_path, &name),
                    });
                    if next_dirs.len() >= MAX_TRAVERSED_DIRS {
                        break;
                    }
                }
                if next_dirs.len() >= MAX_TRAVERSED_DIRS {
                    break;
                }
            }
        }
        if next_dirs.is_empty() {
            return None;
        }
        active_dirs = next_dirs;
    }

    let last_seg = raw_segments[last_idx];
    let token_dir_part = match token.rfind('/') {
        Some(idx) => &token[..=idx],
        None => "",
    };
    let show_leaf_only =
        active_dirs.len() == 1 && dir_prefix_with_slash(&active_dirs[0].rep_path) == token_dir_part;

    let mut candidates: Vec<PathCandidate> = Vec::new();

    if last_seg == ".." {
        for dir in &active_dirs {
            if dir.fs_path.join("..").is_dir() {
                let mut rep = push_segment(&dir.rep_path, "..");
                rep.push('/');
                let display = if show_leaf_only {
                    "../".to_string()
                } else {
                    rep.clone()
                };
                candidates.push(PathCandidate {
                    display,
                    replacement: rep,
                    is_dir: true,
                    is_command: false,
                    is_flag: false,
                    description: None,
                });
                if candidates.len() >= MAX_CANDIDATES {
                    break;
                }
            }
        }
    } else {
        for dir in &active_dirs {
            let Ok(entries) = std::fs::read_dir(&dir.fs_path) else {
                continue;
            };
            let mut dir_items: Vec<(String, bool)> = Vec::new();
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let is_dir = entry_is_dir(&entry);
                if filter == PathFilter::DirsOnly && !is_dir {
                    continue;
                }
                let allow_env_dotfile = filter == PathFilter::EnvFile
                    && last_seg.is_empty()
                    && !is_dir
                    && is_env_dotfile(&name);
                if name.starts_with('.') && !last_seg.starts_with('.') && !allow_env_dotfile {
                    continue;
                }
                if !segment_matches(&name, last_seg) {
                    continue;
                }
                dir_items.push((name, is_dir));
            }
            match filter {
                PathFilter::EnvFile => {
                    dir_items.sort_by(|a, b| {
                        env_sort_rank(&a.0, a.1)
                            .cmp(&env_sort_rank(&b.0, b.1))
                            .then_with(|| a.0.cmp(&b.0))
                    });
                }
                PathFilter::ReadFile | PathFilter::FilesFirst => {
                    dir_items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                }
                PathFilter::Any | PathFilter::DirsOnly | PathFilter::None => {
                    dir_items.sort_by(|a, b| a.0.cmp(&b.0));
                }
            }

            for (name, is_dir) in dir_items {
                let mut rep = push_segment(&dir.rep_path, &name);
                if is_dir {
                    rep.push('/');
                }
                let display = if show_leaf_only {
                    if is_dir {
                        format!("{name}/")
                    } else {
                        name
                    }
                } else {
                    rep.clone()
                };
                candidates.push(PathCandidate {
                    display,
                    replacement: rep,
                    is_dir,
                    is_command: false,
                    is_flag: false,
                    description: None,
                });
                if candidates.len() >= MAX_CANDIDATES {
                    break;
                }
            }
            if candidates.len() >= MAX_CANDIDATES {
                break;
            }
        }
    }

    if candidates.is_empty() {
        return None;
    }

    match filter {
        PathFilter::EnvFile => {
            candidates.sort_by(|a, b| {
                candidate_env_rank(a)
                    .cmp(&candidate_env_rank(b))
                    .then_with(|| a.replacement.cmp(&b.replacement))
            });
        }
        PathFilter::ReadFile | PathFilter::FilesFirst => {
            candidates.sort_by(|a, b| {
                a.is_dir
                    .cmp(&b.is_dir)
                    .then_with(|| a.replacement.cmp(&b.replacement))
            });
        }
        PathFilter::Any | PathFilter::DirsOnly | PathFilter::None => {
            if active_dirs.len() > 1 {
                candidates.sort_by(|a, b| a.replacement.cmp(&b.replacement));
            }
        }
    }

    let common_replacement = if candidates.len() == 1 {
        let rep = &candidates[0].replacement;
        if rep != token {
            Some(rep.clone())
        } else {
            None
        }
    } else {
        let lcp = longest_common_prefix_candidates(&candidates);
        if is_valid_lcp_improvement(&lcp, token) {
            Some(lcp)
        } else {
            None
        }
    };

    Some(CompletionResult {
        token_start,
        common_replacement,
        candidates,
    })
}

/// Sugere candidatos inline de path ordenados por contexto para cascata `histórico -> completion`.
pub fn suggest_inline_paths(
    buffer: &str,
    cursor: usize,
    pwd: &str,
    max_results: usize,
) -> Vec<InlinePathCandidate> {
    let home = std::env::var("HOME").ok();
    suggest_inline_paths_with_home(buffer, cursor, pwd, max_results, home.as_deref())
}

pub(crate) fn suggest_inline_paths_with_home(
    buffer: &str,
    cursor: usize,
    pwd: &str,
    max_results: usize,
    home_dir: Option<&str>,
) -> Vec<InlinePathCandidate> {
    let cursor = cursor.min(buffer.len());
    if max_results == 0 || cursor != buffer.len() || !buffer.is_char_boundary(cursor) {
        return Vec::new();
    }

    let Some(res) = complete_path_detailed_with_home(buffer, cursor, pwd, home_dir) else {
        return Vec::new();
    };
    let token = &buffer[res.token_start..cursor];
    if token.is_empty() && res.token_start == 0 {
        return Vec::new();
    }

    let filter = path_filter_for_buffer(buffer, res.token_start);
    let has_file = res.candidates.iter().any(|c| !c.is_dir);

    let mut out = Vec::new();
    for cand in res.candidates {
        if matches!(filter, PathFilter::ReadFile | PathFilter::EnvFile) && has_file && cand.is_dir {
            continue;
        }
        let Some(ghost_suffix) = inline_ghost_suffix(&cand.replacement, token) else {
            continue;
        };
        out.push(InlinePathCandidate {
            token_start: res.token_start,
            replacement: cand.replacement,
            ghost_suffix,
            is_dir: cand.is_dir,
        });
        if out.len() >= max_results {
            break;
        }
    }
    out
}

/// Sugere sufixo inline de path para cascata `histórico -> completion` (ghost text).
#[allow(dead_code)]
pub fn suggest_inline_path(buffer: &str, cursor: usize, pwd: &str) -> Option<String> {
    suggest_inline_paths(buffer, cursor, pwd, 1)
        .into_iter()
        .next()
        .map(|c| c.ghost_suffix)
}

fn inline_ghost_suffix(replacement: &str, token: &str) -> Option<String> {
    if token.is_empty() {
        return (!replacement.is_empty()).then(|| replacement.to_string());
    }
    if let Some(suffix) = replacement.strip_prefix(token) {
        return (!suffix.is_empty()).then(|| suffix.to_string());
    }
    if token.chars().any(char::is_uppercase) {
        return None;
    }

    let mut r_chars = replacement.char_indices();
    for tc in token.chars() {
        let (_, rc) = r_chars.next()?;
        if !rc.to_lowercase().eq(tc.to_lowercase()) {
            return None;
        }
    }
    let (next_byte, _) = r_chars.next()?;
    Some(replacement[next_byte..].to_string())
}

fn is_env_dotfile(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.")
}

fn env_sort_rank(name: &str, is_dir: bool) -> u8 {
    if is_dir {
        2
    } else if is_env_dotfile(name) {
        0
    } else {
        1
    }
}

fn candidate_env_rank(cand: &PathCandidate) -> u8 {
    if cand.is_dir {
        return 2;
    }
    let leaf = cand
        .replacement
        .rsplit('/')
        .next()
        .unwrap_or(&cand.replacement);
    if is_env_dotfile(leaf) {
        0
    } else {
        1
    }
}

fn entry_is_dir(entry: &DirEntry) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_dir() => true,
        Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
        _ => false,
    }
}

fn push_segment(rep_path: &str, seg: &str) -> String {
    if rep_path.is_empty() || rep_path.ends_with('/') {
        format!("{rep_path}{seg}")
    } else {
        format!("{rep_path}/{seg}")
    }
}

fn dir_prefix_with_slash(rep_path: &str) -> String {
    if rep_path.is_empty() || rep_path.ends_with('/') {
        rep_path.to_string()
    } else {
        format!("{rep_path}/")
    }
}

fn segment_matches(name: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let case_sensitive = pattern.chars().any(|c| c.is_uppercase());
    if case_sensitive {
        return name.starts_with(pattern);
    }

    let mut name_chars = name.chars();
    for pc in pattern.chars() {
        let Some(nc) = name_chars.next() else {
            return false;
        };
        if !nc.to_lowercase().eq(pc.to_lowercase()) {
            return false;
        }
    }
    true
}

fn is_valid_lcp_improvement(lcp: &str, token: &str) -> bool {
    if lcp.is_empty() || lcp == token {
        return false;
    }
    if lcp.starts_with(token) {
        return lcp.len() > token.len();
    }
    let lcp_segs: Vec<&str> = lcp.split('/').collect();
    let tok_segs: Vec<&str> = token.split('/').collect();
    if lcp_segs.len() != tok_segs.len() {
        return false;
    }
    lcp_segs
        .iter()
        .zip(tok_segs.iter())
        .all(|(ls, ts)| ls.len() >= ts.len() && segment_matches(ls, ts))
}

fn longest_common_prefix_candidates(items: &[PathCandidate]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut prefix = first.replacement.as_str();
    for item in &items[1..] {
        let common_bytes = prefix
            .char_indices()
            .zip(item.replacement.chars())
            .take_while(|((_, ca), cb)| ca == cb)
            .map(|((idx, ca), _)| idx + ca.len_utf8())
            .last()
            .unwrap_or(0);
        prefix = &prefix[..common_bytes];
        if prefix.is_empty() {
            break;
        }
    }
    prefix.to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        complete_path, complete_path_detailed, complete_path_detailed_with_home,
        path_filter_for_buffer, suggest_inline_path, suggest_inline_paths,
        suggest_inline_paths_with_home, InlinePathCandidate, PathFilter,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "gesh-completion-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn zsh_multi_segment_completion_cd_d_p_b() {
        let tmp = TempDir::new("multiseg");
        fs::create_dir_all(tmp.0.join("Documentos/Projetos/ble")).unwrap();
        fs::create_dir_all(tmp.0.join("downloads/other")).unwrap();

        let res = complete_path_detailed("cd d/p/b", 8, tmp.path()).unwrap();
        assert_eq!(res.token_start, 3);
        assert_eq!(
            res.common_replacement.as_deref(),
            Some("Documentos/Projetos/ble/")
        );
        assert_eq!(res.candidates.len(), 1);
        assert_eq!(res.candidates[0].replacement, "Documentos/Projetos/ble/");
        assert_eq!(res.candidates[0].display, "Documentos/Projetos/ble/");
        assert!(res.candidates[0].is_dir);
    }

    #[test]
    fn smart_case_lowercase_vs_uppercase() {
        let tmp = TempDir::new("smartcase");
        fs::create_dir_all(tmp.0.join("Documentos")).unwrap();
        fs::create_dir_all(tmp.0.join("downloads")).unwrap();

        // Lowercase matches both Documentos and downloads (case-insensitive)
        let lower = complete_path_detailed("cd d", 4, tmp.path()).unwrap();
        let reps: Vec<&str> = lower
            .candidates
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(reps, vec!["Documentos/", "downloads/"]);
        assert_eq!(lower.common_replacement, None);

        // Any uppercase triggers case-sensitive matching
        let upper = complete_path_detailed("cd D", 4, tmp.path()).unwrap();
        assert_eq!(upper.candidates.len(), 1);
        assert_eq!(upper.candidates[0].replacement, "Documentos/");
        assert_eq!(upper.common_replacement.as_deref(), Some("Documentos/"));

        // Non-matching case when uppercase is present
        assert!(complete_path_detailed("cd Down", 7, tmp.path()).is_none());
    }

    #[test]
    fn home_tilde_and_absolute_paths() {
        let tmp = TempDir::new("abs_tilde");
        let abs_dir = tmp.0.join("alpha/beta");
        fs::create_dir_all(&abs_dir).unwrap();
        fs::write(abs_dir.join("target.txt"), b"ok").unwrap();

        let query = format!("cat {}/a/b/t", tmp.path());
        let res = complete_path_detailed(&query, query.len(), "/").unwrap();
        assert_eq!(res.token_start, 4);
        assert_eq!(res.candidates.len(), 1);
        assert_eq!(
            res.candidates[0].replacement,
            format!("{}/alpha/beta/target.txt", tmp.path())
        );
        assert!(!res.candidates[0].is_dir);

        // Deterministic `~` and `~/` completion tests with custom home_dir
        let tilde = complete_path_detailed_with_home("cd ~", 4, "/", Some(tmp.path())).unwrap();
        assert_eq!(tilde.common_replacement.as_deref(), Some("~/"));

        let tilde_sub =
            complete_path_detailed_with_home("cat ~/a/b/t", 11, "/", Some(tmp.path())).unwrap();
        assert_eq!(tilde_sub.token_start, 4);
        assert_eq!(tilde_sub.candidates.len(), 1);
        assert_eq!(
            tilde_sub.candidates[0].replacement,
            "~/alpha/beta/target.txt"
        );
        assert_eq!(
            tilde_sub.common_replacement.as_deref(),
            Some("~/alpha/beta/target.txt")
        );

        let inline_tilde =
            suggest_inline_paths_with_home("cat ~/alpha/beta/t", 18, "/", 5, Some(tmp.path()));
        assert_eq!(
            inline_tilde,
            vec![InlinePathCandidate {
                token_start: 4,
                replacement: "~/alpha/beta/target.txt".to_string(),
                ghost_suffix: "arget.txt".to_string(),
                is_dir: false,
            }]
        );
    }

    #[test]
    fn multiple_candidates_lcp_and_complete_path_compat() {
        let tmp = TempDir::new("lcp");
        fs::write(tmp.0.join("config_alpha.toml"), b"").unwrap();
        fs::write(tmp.0.join("config_beta.toml"), b"").unwrap();

        let res = complete_path_detailed("cat con", 7, tmp.path()).unwrap();
        assert_eq!(res.candidates.len(), 2);
        assert_eq!(res.common_replacement.as_deref(), Some("config_"));
        assert_eq!(
            complete_path("cat con", 7, tmp.path()).as_deref(),
            Some("fig_")
        );

        // Unique file adds trailing space in complete_path
        assert_eq!(
            complete_path("cat config_a", 12, tmp.path()).as_deref(),
            Some("lpha.toml ")
        );

        // Inline ghost suggestion returns suffix for exact-case prefix
        assert_eq!(
            suggest_inline_path("cat config_a", 12, tmp.path()).as_deref(),
            Some("lpha.toml")
        );
        // Empty token after `cat ` now suggests the first matching file in $PWD
        assert_eq!(
            suggest_inline_path("cat ", 4, tmp.path()).as_deref(),
            Some("config_alpha.toml")
        );
        // Empty token at command position (no leading command) never suggests files
        assert_eq!(suggest_inline_path("", 0, tmp.path()), None);
    }

    #[test]
    fn context_aware_filtering_and_smart_case_inline_paths() {
        let tmp = TempDir::new("ctx_filter");
        fs::write(tmp.0.join("Cargo.lock"), b"").unwrap();
        fs::write(tmp.0.join("Cargo.toml"), b"").unwrap();
        fs::write(tmp.0.join("README.md"), b"").unwrap();
        fs::create_dir_all(tmp.0.join("bindings")).unwrap();
        fs::create_dir_all(tmp.0.join("crates")).unwrap();

        assert_eq!(path_filter_for_buffer("cd ", 3), PathFilter::DirsOnly);
        assert_eq!(path_filter_for_buffer("sudo cat ", 9), PathFilter::ReadFile);
        assert_eq!(path_filter_for_buffer("nvim ", 5), PathFilter::FilesFirst);

        // `cat ` suggests ONLY files (skipping bindings/ and crates/)
        let cat_cands = suggest_inline_paths("cat ", 4, tmp.path(), 10);
        let cat_names: Vec<&str> = cat_cands.iter().map(|c| c.replacement.as_str()).collect();
        assert_eq!(cat_names, vec!["Cargo.lock", "Cargo.toml", "README.md"]);

        // `cat cr` still suggests `crates/` because no file matches `cr`
        let cat_cr = suggest_inline_paths("cat cr", 6, tmp.path(), 10);
        assert_eq!(
            cat_cr,
            vec![InlinePathCandidate {
                token_start: 4,
                replacement: "crates/".to_string(),
                ghost_suffix: "ates/".to_string(),
                is_dir: true,
            }]
        );

        // `cd ` suggests ONLY directories in both inline and detailed completion
        let cd_inline = suggest_inline_paths("cd ", 3, tmp.path(), 10);
        let cd_names: Vec<&str> = cd_inline.iter().map(|c| c.replacement.as_str()).collect();
        assert_eq!(cd_names, vec!["bindings/", "crates/"]);

        let cd_detailed = complete_path_detailed("cd ", 3, tmp.path()).unwrap();
        let cd_det_names: Vec<&str> = cd_detailed
            .candidates
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(cd_det_names, vec!["bindings/", "crates/"]);

        // Smart-case `cat r` -> `README.md` with ghost `EADME.md`
        let smart = suggest_inline_paths("cat r", 5, tmp.path(), 10);
        assert_eq!(
            smart,
            vec![InlinePathCandidate {
                token_start: 4,
                replacement: "README.md".to_string(),
                ghost_suffix: "EADME.md".to_string(),
                is_dir: false,
            }]
        );
    }

    #[test]
    fn hidden_dotfiles_require_leading_dot() {
        let tmp = TempDir::new("dotfiles");
        fs::write(tmp.0.join(".env"), b"").unwrap();
        fs::create_dir_all(tmp.0.join(".git")).unwrap();
        fs::write(tmp.0.join("visible.txt"), b"").unwrap();

        // Empty or non-dot token skips dotfiles
        let all = complete_path_detailed("ls ", 3, tmp.path()).unwrap();
        assert_eq!(all.candidates.len(), 1);
        assert_eq!(all.candidates[0].replacement, "visible.txt");

        assert!(complete_path_detailed("cat e", 5, tmp.path()).is_none());

        // Leading dot matches dotfiles
        let dots = complete_path_detailed("ls .", 4, tmp.path()).unwrap();
        let reps: Vec<&str> = dots
            .candidates
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(reps, vec![".env", ".git/"]);

        let git = complete_path_detailed("cd .g", 5, tmp.path()).unwrap();
        assert_eq!(git.candidates.len(), 1);
        assert_eq!(git.candidates[0].replacement, ".git/");
    }

    #[test]
    fn env_and_path_command_filters_and_env_file_priority() {
        let tmp = TempDir::new("env_path_filters");
        fs::write(tmp.0.join(".env"), b"A=1\n").unwrap();
        fs::write(tmp.0.join(".env.staging"), b"B=2\n").unwrap();
        fs::write(tmp.0.join(".gitignore"), b"target/\n").unwrap();
        fs::write(tmp.0.join("app.env"), b"C=3\n").unwrap();
        fs::write(tmp.0.join("notes.txt"), b"hi\n").unwrap();
        fs::create_dir_all(tmp.0.join("bin")).unwrap();
        fs::create_dir_all(tmp.0.join("envs")).unwrap();

        // Filter detection
        assert_eq!(
            path_filter_for_buffer("gesh_add_path ", 14),
            PathFilter::DirsOnly
        );
        assert_eq!(path_filter_for_buffer("add_path ", 9), PathFilter::DirsOnly);
        assert_eq!(path_filter_for_buffer("load_env ", 9), PathFilter::EnvFile);
        assert_eq!(
            path_filter_for_buffer("gesh_env load ", 14),
            PathFilter::EnvFile
        );
        assert_eq!(
            path_filter_for_buffer("gesh_env save staging --from ", 29),
            PathFilter::EnvFile
        );
        assert_eq!(path_filter_for_buffer("gesh_env use ", 13), PathFilter::Any);

        // `gesh_add_path ` / `add_path ` suggest ONLY directories
        let add_path_cands = suggest_inline_paths("add_path ", 9, tmp.path(), 10);
        let add_path_names: Vec<&str> = add_path_cands
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(add_path_names, vec!["bin/", "envs/"]);

        let gesh_add_detailed = complete_path_detailed("gesh_add_path ", 14, tmp.path()).unwrap();
        let gesh_add_names: Vec<&str> = gesh_add_detailed
            .candidates
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(gesh_add_names, vec!["bin/", "envs/"]);

        // `load_env ` / `gesh_env load ` / `gesh_env save staging --from ` include `.env*` on empty token,
        // prioritize `.env` / `.env.*` before regular files, and skip unrelated dotfiles like `.gitignore`
        let load_detailed = complete_path_detailed("load_env ", 9, tmp.path()).unwrap();
        let load_names: Vec<&str> = load_detailed
            .candidates
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(
            load_names,
            vec![
                ".env",
                ".env.staging",
                "app.env",
                "notes.txt",
                "bin/",
                "envs/"
            ]
        );

        let gesh_env_load_inline = suggest_inline_paths("gesh_env load ", 14, tmp.path(), 10);
        let inline_names: Vec<&str> = gesh_env_load_inline
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(
            inline_names,
            vec![".env", ".env.staging", "app.env", "notes.txt"]
        );

        let save_from =
            complete_path_detailed("gesh_env save staging --from ", 29, tmp.path()).unwrap();
        let save_from_names: Vec<&str> = save_from
            .candidates
            .iter()
            .map(|c| c.replacement.as_str())
            .collect();
        assert_eq!(
            save_from_names,
            vec![
                ".env",
                ".env.staging",
                "app.env",
                "notes.txt",
                "bin/",
                "envs/"
            ]
        );
    }

    #[test]
    fn single_arg_commands_stop_completing_after_first_positional_arg() {
        let tmp = TempDir::new("single_arg");
        fs::create_dir_all(tmp.0.join("android")).unwrap();
        fs::create_dir_all(tmp.0.join("docs")).unwrap();
        fs::write(tmp.0.join("file1"), b"a").unwrap();
        fs::write(tmp.0.join("alpha.txt"), b"b").unwrap();

        // Single-argument commands stop after 1 positional arg
        assert_eq!(path_filter_for_buffer("cd dir/ a", 8), PathFilter::None);
        assert_eq!(path_filter_for_buffer("cd dir/ ", 8), PathFilter::None);
        assert_eq!(complete_path_detailed("cd dir/ a", 9, tmp.path()), None);
        assert!(suggest_inline_paths("cd dir/ a", 9, tmp.path(), 5).is_empty());
        assert!(suggest_inline_paths("cd dir/ ", 8, tmp.path(), 5).is_empty());

        // Flags do not count as positional arguments; `-` does
        assert_eq!(path_filter_for_buffer("cd -L ", 6), PathFilter::DirsOnly);
        assert_eq!(path_filter_for_buffer("cd -L dir/ a", 11), PathFilter::None);
        assert_eq!(path_filter_for_buffer("cd - a", 5), PathFilter::None);

        // Other single-argument commands
        assert_eq!(path_filter_for_buffer("pushd dir/ a", 11), PathFilter::None);
        assert_eq!(
            path_filter_for_buffer("load_env .env a", 14),
            PathFilter::None
        );

        // Multi-argument commands keep completing paths for 2nd+ args
        assert_eq!(
            path_filter_for_buffer("cp file1 a", 9),
            PathFilter::FilesFirst
        );
        assert_eq!(
            path_filter_for_buffer("cp file1 ", 9),
            PathFilter::FilesFirst
        );
        let cp_cands = suggest_inline_paths("cp file1 a", 10, tmp.path(), 5);
        assert!(!cp_cands.is_empty());
        assert_eq!(cp_cands[0].replacement, "alpha.txt");

        // New command segment resets positional count
        assert_eq!(
            path_filter_for_buffer("cd dir/ && cp ", 14),
            PathFilter::FilesFirst
        );
    }
}

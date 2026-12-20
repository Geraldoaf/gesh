use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const MAX_PATH_CACHE_ENTRIES: usize = 1024;

#[derive(Default)]
struct PathExistsCache {
    pwd: String,
    entries: HashMap<String, bool>,
    stack_cmds: Option<Vec<&'static str>>,
}

const COMMON_COMMANDS: &[&str] = &[
    "cd",
    "clear",
    "ls",
    "git",
    "cat",
    "rg",
    "grep",
    "find",
    "nvim",
    "vim",
    "code",
    "cargo",
    "go",
    "node",
    "npm",
    "npx",
    "python3",
    "docker",
    "curl",
    "ssh",
    "sudo",
    "mkdir",
    "rm",
    "cp",
    "mv",
    "touch",
    "chmod",
    "chown",
    "tar",
    "less",
    "head",
    "tail",
    "echo",
    "export",
    "source",
    "which",
    "man",
    "make",
    "htop",
    "ps",
    "kill",
    "yay",
    "pacman",
    "systemctl",
];

/// Syntax highlighter básico para linha de comando Bash:
/// - Comando válido ($PATH / builtin / caminho executável): verde
/// - Comando desconhecido: vermelho
/// - Strings entre aspas: amarelo
/// - Flags (-x / --flag): ciano
/// - Operadores (|, &&, ||, ;, >, <): magenta
/// - Caminhos existentes em argumentos: sublinhado
pub struct Highlighter {
    base_commands: HashSet<String>,
    path_commands: HashSet<String>,
    last_path: String,
    dir_cache: HashMap<PathBuf, (Option<SystemTime>, Vec<String>)>,
    path_cache: RefCell<PathExistsCache>,
    home_dir: Option<PathBuf>,
    #[cfg(test)]
    rescan_count: usize,
}

const BASH_BUILTINS: &[&str] = &[
    ".",
    ":",
    "[",
    "[[",
    "alias",
    "bg",
    "bind",
    "break",
    "builtin",
    "caller",
    "case",
    "cd",
    "command",
    "compgen",
    "complete",
    "compopt",
    "continue",
    "coproc",
    "declare",
    "dirs",
    "disown",
    "echo",
    "enable",
    "eval",
    "exec",
    "exit",
    "export",
    "false",
    "fc",
    "fg",
    "for",
    "function",
    "getopts",
    "hash",
    "help",
    "history",
    "if",
    "jobs",
    "kill",
    "let",
    "local",
    "logout",
    "mapfile",
    "popd",
    "printf",
    "pushd",
    "pwd",
    "read",
    "readarray",
    "readonly",
    "return",
    "select",
    "set",
    "shift",
    "shopt",
    "source",
    "suspend",
    "test",
    "time",
    "times",
    "trap",
    "true",
    "type",
    "typeset",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "until",
    "wait",
    "while",
];

fn is_env_assignment(word: &str) -> bool {
    let Some((lhs, _rhs)) = word.split_once('=') else {
        return false;
    };
    let name = lhs.strip_suffix('+').unwrap_or(lhs);
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl Highlighter {
    pub fn new() -> Self {
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::with_home(home_dir)
    }

    fn with_home(home_dir: Option<PathBuf>) -> Self {
        let base_commands: HashSet<String> =
            BASH_BUILTINS.iter().map(|s| (*s).to_string()).collect();

        let env_path = std::env::var("PATH").unwrap_or_default();
        let mut hl = Self {
            base_commands,
            path_commands: HashSet::new(),
            last_path: String::new(),
            dir_cache: HashMap::new(),
            path_cache: RefCell::new(PathExistsCache::default()),
            home_dir,
            #[cfg(test)]
            rescan_count: 0,
        };
        if !env_path.is_empty() {
            hl.update_path(&env_path);
        }
        hl
    }

    /// Atualiza os executáveis conhecidos a partir de uma string `$PATH` dinâmica,
    /// reutilizando diretórios já cacheados cujo `mtime` não mudou.
    pub fn update_path(&mut self, path_var: &str) {
        let mut active_dirs: Vec<PathBuf> = Vec::new();
        let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
        let mut any_dir_rescanned = false;

        for dir in path_var.split(':') {
            if dir.is_empty() {
                continue;
            }
            let dir_path = PathBuf::from(dir);
            if !seen_dirs.insert(dir_path.clone()) {
                continue;
            }
            active_dirs.push(dir_path.clone());

            let mtime = std::fs::metadata(&dir_path)
                .ok()
                .and_then(|m| m.modified().ok());
            let cache_hit = self
                .dir_cache
                .get(&dir_path)
                .is_some_and(|(cached_mtime, _)| *cached_mtime == mtime);

            if !cache_hit {
                any_dir_rescanned = true;
                let cmds = scan_single_dir(&dir_path);
                #[cfg(test)]
                {
                    self.rescan_count += 1;
                }
                self.dir_cache.insert(dir_path, (mtime, cmds));
            }
        }

        let path_changed = path_var != self.last_path;
        if !any_dir_rescanned && !path_changed {
            return;
        }

        self.last_path.clear();
        self.last_path.push_str(path_var);
        self.dir_cache.retain(|k, _| seen_dirs.contains(k));

        self.path_commands.clear();
        for dir_path in &active_dirs {
            if let Some((_, cmds)) = self.dir_cache.get(dir_path) {
                for cmd in cmds {
                    self.path_commands.insert(cmd.clone());
                }
            }
        }
    }

    /// Registra aliases/funções do shell para destacá-los como comandos válidos (verde).
    pub fn add_commands<I, S>(&mut self, cmds: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for cmd in cmds {
            let name = cmd.into();
            if !name.is_empty() {
                self.base_commands.insert(name);
            }
        }
    }

    /// Verifica se o nome existe como builtin, executável no `$PATH` ou alias/função registrado.
    pub fn is_known_command(&self, word: &str) -> bool {
        self.base_commands.contains(word) || self.path_commands.contains(word)
    }

    /// Itera sobre todos os comandos conhecidos (builtins, aliases/funções e executáveis no `$PATH`).
    pub fn known_commands_iter(&self) -> impl Iterator<Item = &str> {
        self.base_commands
            .iter()
            .chain(self.path_commands.iter())
            .map(String::as_str)
    }

    pub fn is_valid_command(&self, word: &str, pwd: &str) -> bool {
        if word.is_empty() {
            return true;
        }
        if self.is_known_command(word) {
            return true;
        }
        // Atribuição de variável de ambiente antes do comando (ex: FOO=bar cmd)
        if is_env_assignment(word) {
            return true;
        }
        // Caminho relativo/absoluto (ex: ./script.sh, /usr/bin/ls, ~/bin/foo)
        if word.contains('/') {
            return resolve_path_for_pwd_with_home(word, pwd, self.home_dir.as_deref())
                .is_some_and(|p| p.exists());
        }
        false
    }

    fn path_exists(&self, token: &str, pwd: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let mut cache = self.path_cache.borrow_mut();
        if cache.pwd != pwd {
            cache.pwd.clear();
            cache.pwd.push_str(pwd);
            cache.entries.clear();
            cache.stack_cmds = None;
        }
        if let Some(&exists) = cache.entries.get(token) {
            return exists;
        }
        let exists = resolve_path_for_pwd_with_home(token, pwd, self.home_dir.as_deref())
            .is_some_and(|p| p.exists());
        if cache.entries.len() >= MAX_PATH_CACHE_ENTRIES {
            cache.entries.clear();
        }
        cache.entries.insert(token.to_string(), exists);
        exists
    }

    /// Sugere até `max_results` comandos instalados/builtins/aliases para `prefix`,
    /// ordenados por stack imediata de `pwd`, comandos comuns do dia a dia e demais entradas.
    pub fn suggest_commands(&self, prefix: &str, pwd: &str, max_results: usize) -> Vec<String> {
        if max_results == 0
            || prefix.is_empty()
            || prefix.contains('/')
            || prefix.contains('=')
            || prefix.chars().any(char::is_whitespace)
            || self.is_known_command(prefix)
        {
            return Vec::new();
        }

        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();

        // Tier 1: executáveis relevantes para a stack imediata de `pwd`.
        {
            let mut cache = self.path_cache.borrow_mut();
            if cache.pwd != pwd {
                cache.pwd.clear();
                cache.pwd.push_str(pwd);
                cache.entries.clear();
                cache.stack_cmds = None;
            }
            let stack_cmds = cache
                .stack_cmds
                .get_or_insert_with(|| detect_immediate_stack_cmds(pwd));
            for &cmd in stack_cmds.iter() {
                if cmd.len() > prefix.len()
                    && cmd.starts_with(prefix)
                    && self.is_known_command(cmd)
                    && seen.insert(cmd)
                {
                    out.push(cmd.to_string());
                    if out.len() >= max_results {
                        return out;
                    }
                }
            }
        }

        // Tier 2: comandos cotidianos comuns.
        for &cmd in COMMON_COMMANDS {
            if cmd.len() > prefix.len()
                && cmd.starts_with(prefix)
                && self.is_known_command(cmd)
                && seen.insert(cmd)
            {
                out.push(cmd.to_string());
                if out.len() >= max_results {
                    return out;
                }
            }
        }

        // Tier 3: demais executáveis/builtins/aliases conhecidos (mais curto primeiro).
        let mut rest: Vec<&str> = self
            .base_commands
            .iter()
            .chain(self.path_commands.iter())
            .map(String::as_str)
            .filter(|c| c.len() > prefix.len() && c.starts_with(prefix) && !seen.contains(c))
            .collect();
        rest.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        rest.dedup();
        for cmd in rest {
            out.push(cmd.to_string());
            if out.len() >= max_results {
                break;
            }
        }

        out
    }

    /// Sugere o sufixo do comando #1 instalado/builtin/alias para `prefix`.
    #[allow(dead_code)]
    pub fn suggest_command_suffix(&self, prefix: &str, pwd: &str) -> Option<String> {
        self.suggest_commands(prefix, pwd, 1)
            .into_iter()
            .next()
            .map(|cmd| cmd[prefix.len()..].to_string())
    }

    /// Acrescenta a string com códigos ANSI de cor diretamente ao final de `out`.
    pub fn highlight_into(&self, input: &str, pwd: &str, out: &mut String) {
        let bytes = input.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        let mut expect_cmd = true;

        while i < len {
            // Espaços (quebra de linha reinicia expect_cmd para destacar comandos na linha seguinte)
            if bytes[i].is_ascii_whitespace() {
                let start = i;
                while i < len && bytes[i].is_ascii_whitespace() {
                    if bytes[i] == b'\n' {
                        expect_cmd = true;
                    }
                    i += 1;
                }
                out.push_str(&input[start..i]);
                continue;
            }

            // Strings entre aspas simples ou duplas
            if bytes[i] == b'\'' || bytes[i] == b'"' {
                let quote = bytes[i];
                let start = i;
                i += 1;
                while i < len {
                    if quote == b'"' && bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                out.push_str("\x1b[33m");
                out.push_str(&input[start..i]);
                out.push_str("\x1b[0m");
                expect_cmd = false;
                continue;
            }

            // Operadores de shell
            if matches!(bytes[i], b'|' | b'&' | b';' | b'>' | b'<') {
                let start = i;
                let ch = bytes[i];
                i += 1;
                if i < len && bytes[i] == ch && matches!(ch, b'|' | b'&' | b'>' | b'<') {
                    i += 1;
                }
                out.push_str("\x1b[35m");
                out.push_str(&input[start..i]);
                out.push_str("\x1b[0m");
                if matches!(ch, b'|' | b'&' | b';') {
                    expect_cmd = true;
                }
                continue;
            }

            // Token normal
            let start = i;
            while i < len
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'|' | b'&' | b';' | b'>' | b'<' | b'\'' | b'"')
            {
                i += 1;
            }
            let token = &input[start..i];

            if expect_cmd {
                if is_env_assignment(token) {
                    // Env var assignment mantém expect_cmd = true para o próximo token
                    out.push_str("\x1b[36m");
                    out.push_str(token);
                    out.push_str("\x1b[0m");
                } else {
                    if self.is_valid_command(token, pwd) {
                        out.push_str("\x1b[32m");
                    } else {
                        out.push_str("\x1b[31m");
                    }
                    out.push_str(token);
                    out.push_str("\x1b[0m");
                    expect_cmd = false;
                }
            } else if token.starts_with('-') {
                out.push_str("\x1b[36m");
                out.push_str(token);
                out.push_str("\x1b[0m");
            } else if self.path_exists(token, pwd) {
                out.push_str("\x1b[4m");
                out.push_str(token);
                out.push_str("\x1b[24m");
            } else {
                out.push_str(token);
            }
        }
    }

    /// Retorna a string pronta com códigos ANSI de cor.
    #[allow(dead_code)]
    pub fn highlight(&self, input: &str, pwd: &str) -> String {
        let mut out = String::with_capacity(input.len() + 32);
        self.highlight_into(input, pwd, &mut out);
        out
    }
}

fn scan_single_dir(dir: &Path) -> Vec<String> {
    let mut cmds = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                cmds.push(name);
            }
        }
    }
    cmds
}

fn resolve_path_for_pwd_with_home(
    word: &str,
    pwd: &str,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if word == "~" {
        return home_dir.map(Path::to_path_buf);
    }
    if let Some(rest) = word.strip_prefix("~/") {
        return home_dir.map(|home| home.join(rest));
    }
    let p = Path::new(word);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(Path::new(pwd).join(p))
    }
}

fn detect_immediate_stack_cmds(pwd: &str) -> Vec<&'static str> {
    let dir = Path::new(pwd);
    let mut cmds = Vec::new();
    if dir.join("Cargo.toml").exists() {
        cmds.extend_from_slice(&["cargo", "rustc", "rustup"]);
    }
    if dir.join("go.mod").exists() {
        cmds.extend_from_slice(&["go", "gofmt"]);
    }
    if dir.join("package.json").exists() {
        cmds.extend_from_slice(&["npm", "npx", "pnpm", "yarn", "node", "bun"]);
    }
    if dir.join("pyproject.toml").exists() || dir.join("requirements.txt").exists() {
        cmds.extend_from_slice(&["python3", "python", "pytest", "pip", "uv"]);
    }
    if dir.join("Dockerfile").exists() || dir.join("docker-compose.yml").exists() {
        cmds.extend_from_slice(&["docker", "docker-compose"]);
    }
    if dir.join(".git").exists() {
        cmds.push("git");
    }
    cmds
}

#[cfg(test)]
mod tests {
    use super::Highlighter;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("gesh-highlight-{label}-{}-{n}", std::process::id()));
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
    fn highlight_into_appends_and_matches_highlight() {
        let hl = Highlighter::new();
        let input = "echo -n \"hi\" | definitely_not_a_real_cmd_xyz";
        let expected = hl.highlight(input, "/");

        let mut buf = String::from("PREFIX:");
        hl.highlight_into(input, "/", &mut buf);
        assert_eq!(buf, format!("PREFIX:{expected}"));
    }

    #[test]
    fn add_commands_marks_aliases_and_functions_green() {
        let mut hl = Highlighter::new();
        let cmd = "gesh_custom_alias_fn_xyz";

        assert_eq!(hl.highlight(cmd, "/"), format!("\x1b[31m{cmd}\x1b[0m"));
        hl.add_commands([cmd, ""]);
        assert_eq!(hl.highlight(cmd, "/"), format!("\x1b[32m{cmd}\x1b[0m"));
    }

    #[test]
    fn path_underlining_and_pwd_cache_invalidation() {
        let dir1 = TempDir::new("dir1");
        let dir2 = TempDir::new("dir2");
        fs::write(dir1.0.join("existing.txt"), b"ok").unwrap();
        fs::create_dir_all(dir1.0.join("subdir")).unwrap();
        fs::write(dir2.0.join("only_dir2.txt"), b"ok").unwrap();

        let hl = Highlighter::new();

        // Existing paths underlined, nonexistent path plain
        let out = hl.highlight("cat existing.txt subdir missing.txt", dir1.path());
        assert_eq!(
            out,
            "\x1b[32mcat\x1b[0m \x1b[4mexisting.txt\x1b[24m \x1b[4msubdir\x1b[24m missing.txt"
        );

        // Cached false in dir1 for `only_dir2.txt`
        let out1 = hl.highlight("cat only_dir2.txt", dir1.path());
        assert_eq!(out1, "\x1b[32mcat\x1b[0m only_dir2.txt");

        // Changing pwd invalidates cache so `only_dir2.txt` is underlined in dir2
        let out2 = hl.highlight("cat only_dir2.txt", dir2.path());
        assert_eq!(out2, "\x1b[32mcat\x1b[0m \x1b[4monly_dir2.txt\x1b[24m");
    }

    #[test]
    fn suggest_command_suffix_prefers_project_stack_then_common_commands() {
        let rust_dir = TempDir::new("rust_stack");
        fs::write(rust_dir.0.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        let plain_dir = TempDir::new("plain");

        let mut hl = Highlighter::new();
        hl.add_commands(["cargo", "cat", "cal", "clear"]);

        // In Rust dir with Cargo.toml, `"ca"` prefers `"cargo"` over `"cat"`/`"cal"`.
        assert_eq!(
            hl.suggest_command_suffix("ca", rust_dir.path()),
            Some("rgo".to_string())
        );
        // Exact match returns None.
        assert_eq!(hl.suggest_command_suffix("cargo", rust_dir.path()), None);
        // In plain dir without Cargo.toml, `"cl"` picks common `"clear"`.
        assert_eq!(
            hl.suggest_command_suffix("cl", plain_dir.path()),
            Some("ear".to_string())
        );
        // Paths or whitespace never trigger command suffix completion.
        assert_eq!(hl.suggest_command_suffix("./ca", rust_dir.path()), None);
        assert_eq!(hl.suggest_command_suffix("cat ", rust_dir.path()), None);

        // Multi-candidate suggest_commands orders stack first, then common commands.
        let cmds = hl.suggest_commands("ca", rust_dir.path(), 5);
        assert_eq!(cmds[0], "cargo");
        assert!(cmds.contains(&"cat".to_string()));
        assert!(cmds.len() >= 2);
    }

    #[test]
    fn update_path_reflects_added_and_removed_binaries() {
        let bin_dir = TempDir::new("dyn_path");
        let tool_path = bin_dir.0.join("gesh_dyn_test_tool");
        fs::write(&tool_path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut hl = Highlighter::new();
        hl.add_commands(["my_shell_alias_kept"]);

        // Initially absent from PATH -> red and not suggested
        assert_eq!(
            hl.highlight("gesh_dyn_test_tool", "/"),
            "\x1b[31mgesh_dyn_test_tool\x1b[0m"
        );
        assert!(!hl
            .suggest_commands("gesh_dyn_test", "/", 10)
            .contains(&"gesh_dyn_test_tool".to_string()));

        // Adding bin_dir via update_path -> green and suggested
        hl.update_path(bin_dir.path());
        assert_eq!(
            hl.highlight("gesh_dyn_test_tool", "/"),
            "\x1b[32mgesh_dyn_test_tool\x1b[0m"
        );
        assert!(hl
            .suggest_commands("gesh_dyn_test", "/", 10)
            .contains(&"gesh_dyn_test_tool".to_string()));
        // Fast no-op preserves everything
        hl.update_path(bin_dir.path());
        assert!(hl.is_known_command("gesh_dyn_test_tool"));

        // Removing bin_dir from path_var -> turns red and disappears from suggestions, while base_commands remain
        hl.update_path("/nonexistent_gesh_empty_dir");
        assert_eq!(
            hl.highlight("gesh_dyn_test_tool", "/"),
            "\x1b[31mgesh_dyn_test_tool\x1b[0m"
        );
        assert!(!hl
            .suggest_commands("gesh_dyn_test", "/", 10)
            .contains(&"gesh_dyn_test_tool".to_string()));
        assert_eq!(
            hl.highlight("my_shell_alias_kept", "/"),
            "\x1b[32mmy_shell_alias_kept\x1b[0m"
        );
        assert!(hl.is_known_command("echo"));
    }

    #[test]
    fn dir_cache_reuses_unchanged_mtime_and_detects_new_binary_on_mtime_change() {
        let bin_dir = TempDir::new("mtime_cache");
        let tool1 = bin_dir.0.join("gesh_cached_tool_1");
        fs::write(&tool1, b"#!/bin/sh\n").unwrap();

        let mut hl = Highlighter::new();
        let before_count = hl.rescan_count;

        // First scan of `bin_dir` misses cache -> +1 rescan
        hl.update_path(bin_dir.path());
        assert_eq!(hl.rescan_count, before_count + 1);
        assert!(hl.is_known_command("gesh_cached_tool_1"));

        // Second call with identical PATH & unchanged mtime -> cache hit (0 rescans)
        hl.update_path(bin_dir.path());
        assert_eq!(hl.rescan_count, before_count + 1);

        // Even with a different path_var string containing `bin_dir` + another dir,
        // `bin_dir` hits cache (only the new dir is scanned once)
        let extra_dir = TempDir::new("mtime_extra");
        let combined = format!("{}:{}", bin_dir.path(), extra_dir.path());
        hl.update_path(&combined);
        assert_eq!(hl.rescan_count, before_count + 2);
        hl.update_path(&combined);
        assert_eq!(hl.rescan_count, before_count + 2);

        // Add a new binary inside `bin_dir` and ensure directory mtime advances
        let prev_mtime = fs::metadata(&bin_dir.0).unwrap().modified().unwrap();
        let tool2 = bin_dir.0.join("gesh_cached_tool_2");
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let _ = fs::remove_file(&tool2);
            fs::write(&tool2, b"#!/bin/sh\n").unwrap();
            if fs::metadata(&bin_dir.0).unwrap().modified().unwrap() != prev_mtime {
                break;
            }
        }
        assert_ne!(
            fs::metadata(&bin_dir.0).unwrap().modified().unwrap(),
            prev_mtime,
            "directory mtime must advance after creating new binary"
        );

        // Now `update_path` rescans `bin_dir` (+1), keeps `extra_dir` cached (0), and finds `tool2`
        hl.update_path(&combined);
        assert_eq!(hl.rescan_count, before_count + 3);
        assert_eq!(
            hl.highlight("gesh_cached_tool_2", "/"),
            "\x1b[32mgesh_cached_tool_2\x1b[0m"
        );
        assert!(hl
            .suggest_commands("gesh_cached_tool_", "/", 10)
            .contains(&"gesh_cached_tool_2".to_string()));
    }

    #[test]
    fn cached_home_resolves_tilde_commands_and_argument_paths() {
        let home = TempDir::new("cached_home");
        fs::create_dir_all(home.0.join("bin")).unwrap();
        fs::write(home.0.join("bin/tool.sh"), b"#!/bin/sh\n").unwrap();
        fs::write(home.0.join("notes.txt"), b"hi\n").unwrap();

        let hl = Highlighter::with_home(Some(home.0.clone()));
        assert_eq!(
            hl.highlight("~/bin/tool.sh ~/notes.txt ~/missing.txt", "/"),
            "\x1b[32m~/bin/tool.sh\x1b[0m \x1b[4m~/notes.txt\x1b[24m ~/missing.txt"
        );
    }

    #[test]
    fn is_valid_command_rejects_flags_with_equals_and_fake_builtins() {
        let hl = Highlighter::new();
        assert!(!hl.is_valid_command("--color=auto", "/"));
        assert!(!hl.is_valid_command("-x=y", "/"));
        assert!(!hl.is_valid_command("./dir=1/script.sh", "/"));
        assert!(hl.is_valid_command("FOO=bar", "/"));
        assert!(hl.is_valid_command("FOO+=bar", "/"));
        assert!(!super::BASH_BUILTINS.contains(&"sudo"));
        assert!(!super::BASH_BUILTINS.contains(&"clear"));
        assert_eq!(
            hl.highlight("--color=auto", "/"),
            "\x1b[31m--color=auto\x1b[0m"
        );
        assert_eq!(
            hl.highlight("FOO=bar echo ok", "/"),
            "\x1b[36mFOO=bar\x1b[0m \x1b[32mecho\x1b[0m ok"
        );
    }
}

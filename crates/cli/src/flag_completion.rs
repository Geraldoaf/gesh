use gesh_engine::fs_util::{atomic_write_bytes, ensure_private_dir};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_HELP_BYTES: usize = 128 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 120;

const SHELL_BUILTINS: &[&str] = &[
    "cd", "exit", "export", "alias", "unalias", "source", ".", "exec", "eval", "set", "unset",
    "fg", "bg", "jobs", "read", "wait", "pushd", "popd", "dirs", "history", "return", "break",
    "continue", "shift", "trap", "umask", "local", "declare", "typeset", "readonly", "shopt",
    "complete", "compgen", "builtin", "command", "type", "hash", "ulimit", "times", "suspend",
    "logout",
];

const COMMAND_WRAPPERS: &[&str] = &["sudo", "env", "time", "command", "nohup", "nice"];

const PATH_FIRST_COMMANDS: &[&str] = &[
    "cd", "pushd", "rmdir", "cat", "bat", "less", "more", "head", "tail", "source", ".", "nvim",
    "vim", "vi", "nano", "code", "rm", "cp", "mv", "load_env",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlagSpec {
    pub flag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FlagFile {
    #[serde(default)]
    flags: Vec<FlagSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagContext<'a> {
    pub command: &'a str,
    pub token_start: usize,
    pub token: &'a str,
}

pub struct FlagCompletionStore {
    config_dir: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    mem_cache: HashMap<String, Vec<FlagSpec>>,
    allow_probe: bool,
}

impl Default for FlagCompletionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FlagCompletionStore {
    pub fn new() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")))
            .map(|d| d.join("gesh").join("completions"));
        let cache_dir = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".cache")))
            .map(|d| d.join("gesh").join("completions"));

        Self {
            config_dir,
            cache_dir,
            mem_cache: HashMap::new(),
            allow_probe: true,
        }
    }

    #[cfg(test)]
    pub fn with_dirs(config_dir: PathBuf, cache_dir: PathBuf, allow_probe: bool) -> Self {
        Self {
            config_dir: Some(config_dir),
            cache_dir: Some(cache_dir),
            mem_cache: HashMap::new(),
            allow_probe,
        }
    }

    pub fn complete_flags(
        &mut self,
        buffer: &str,
        cursor: usize,
        max_results: usize,
    ) -> Option<(usize, Vec<FlagSpec>)> {
        if max_results == 0 {
            return None;
        }
        let ctx = extract_flag_context(buffer, cursor)?;
        if ctx.token.is_empty() && PATH_FIRST_COMMANDS.contains(&ctx.command) {
            return None;
        }
        let cmd = ctx.command.to_string();
        let token = ctx.token.to_string();
        let token_start = ctx.token_start;

        let flags = self.flags_for_command(&cmd);
        let matches: Vec<FlagSpec> = flags
            .iter()
            .filter(|f| f.flag.starts_with(&token) && f.flag != token)
            .take(max_results)
            .cloned()
            .collect();

        if matches.is_empty() {
            // If exact match exists (e.g. user typed `-S`), still return None for ghost text
            return None;
        }
        Some((token_start, matches))
    }

    fn flags_for_command(&mut self, cmd: &str) -> &[FlagSpec] {
        if !self.mem_cache.contains_key(cmd) {
            let loaded = self.load_or_probe(cmd);
            self.mem_cache.insert(cmd.to_string(), loaded);
        }
        self.mem_cache.get(cmd).map(Vec::as_slice).unwrap_or(&[])
    }

    fn load_cached(&self, cmd: &str) -> Option<Vec<FlagSpec>> {
        if !is_safe_command_name(cmd) {
            return Some(Vec::new());
        }

        // 1. User custom completions (highest priority)
        if let Some(ref config_dir) = self.config_dir {
            let path = config_dir.join(format!("{cmd}.toml"));
            if let Some(flags) = load_flag_file(&path) {
                return Some(flags);
            }
        }

        // 2. Disk cache
        if let Some(ref cache_dir) = self.cache_dir {
            let path = cache_dir.join(format!("{cmd}.toml"));
            if let Some(flags) = load_flag_file(&path) {
                return Some(flags);
            }
        }

        None
    }

    fn load_or_probe(&self, cmd: &str) -> Vec<FlagSpec> {
        if let Some(flags) = self.load_cached(cmd) {
            return flags;
        }

        // 3. Automatic `--help` discovery (skip shell builtins)
        if !self.allow_probe || SHELL_BUILTINS.contains(&cmd) {
            return Vec::new();
        }

        let discovered = probe_command_help(cmd);
        if let Some(ref cache_dir) = self.cache_dir {
            let _ = save_flag_file(&cache_dir.join(format!("{cmd}.toml")), &discovered);
        }
        discovered
    }
}

pub fn extract_flag_context(buffer: &str, cursor: usize) -> Option<FlagContext<'_>> {
    let cursor = cursor.min(buffer.len());
    if !buffer.is_char_boundary(cursor) {
        return None;
    }

    let before = &buffer[..cursor];
    let seg_start = before.rfind([';', '&', '|']).map(|i| i + 1).unwrap_or(0);
    let token_start = before
        .rfind(|c: char| c.is_whitespace())
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);

    if token_start <= seg_start {
        return None;
    }

    let prefix = &before[seg_start..token_start];
    let mut command: Option<&str> = None;
    for tok in prefix.split_whitespace() {
        if tok.contains('=') && !tok.starts_with('=') {
            continue;
        }
        let name = tok.rsplit('/').next().unwrap_or(tok);
        if COMMAND_WRAPPERS.contains(&name) {
            continue;
        }
        command = Some(name);
        break;
    }

    let command = command?;
    let token = &before[token_start..];
    if !token.is_empty() && !token.starts_with('-') {
        return None;
    }

    Some(FlagContext {
        command,
        token_start,
        token,
    })
}

pub fn parse_help_flags(help_text: &str) -> Vec<FlagSpec> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut brace_fallback = Vec::new();

    for raw_line in help_text.lines() {
        let trimmed = raw_line.trim_start();
        if !trimmed.starts_with('-') {
            if let Some((flags, description)) = parse_brace_flag_line(trimmed) {
                for flag in flags {
                    brace_fallback.push(FlagSpec {
                        flag,
                        description: description.clone(),
                    });
                }
            }
            continue;
        }
        if trimmed.starts_with("---") {
            continue;
        }
        let Some((flag_part, desc_part)) = split_flag_and_description(trimmed) else {
            continue;
        };
        let description = normalize_description(desc_part);
        let flags = extract_flags_from_spec(flag_part);
        for flag in flags {
            if seen.insert(flag.clone()) {
                out.push(FlagSpec {
                    flag,
                    description: description.clone(),
                });
            }
        }
    }

    for spec in brace_fallback {
        if seen.insert(spec.flag.clone()) {
            out.push(spec);
        }
    }

    out
}

/// Faz o parse de linhas no formato `pacman {-S --sync} [opções] [pacote(s)]`.
fn parse_brace_flag_line(trimmed: &str) -> Option<(Vec<String>, Option<String>)> {
    let open = trimmed.find('{')?;
    let before = trimmed[..open].trim_end();
    if before.is_empty() || before.contains(' ') || before.contains('"') {
        return None;
    }
    let rest = &trimmed[open + 1..];
    let close = rest.find('}')?;
    let inner = &rest[..close];
    let after = &rest[close + 1..];

    let mut flags = Vec::new();
    for tok in inner.split(|c: char| c.is_whitespace() || c == ',') {
        if tok.is_empty() {
            continue;
        }
        let flag = clean_flag_token(tok)?;
        flags.push(flag);
    }
    if flags.is_empty() {
        return None;
    }

    Some((flags, normalize_description(after)))
}

fn split_flag_and_description(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\t' {
            let flag_part = line[..i].trim_end();
            let desc_part = line[i..].trim();
            return Some((flag_part, desc_part));
        }
        if bytes[i] == b' ' && i + 1 < bytes.len() && bytes[i + 1] == b' ' {
            let flag_part = line[..i].trim_end();
            let desc_part = line[i..].trim();
            return Some((flag_part, desc_part));
        }
        i += 1;
    }
    Some((line.trim_end(), ""))
}

fn normalize_description(desc: &str) -> Option<String> {
    let trimmed = desc.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() > MAX_DESCRIPTION_CHARS {
        let truncated: String = clean.chars().take(MAX_DESCRIPTION_CHARS - 1).collect();
        Some(format!("{truncated}…"))
    } else {
        Some(clean)
    }
}

fn extract_flags_from_spec(spec: &str) -> Vec<String> {
    let mut flags = Vec::new();
    for segment in spec.split(',') {
        let seg = segment.trim();
        let Some(first_tok) = seg.split_whitespace().next() else {
            continue;
        };
        if let Some(flag) = clean_flag_token(first_tok) {
            flags.push(flag);
        }
    }
    flags
}

fn clean_flag_token(token: &str) -> Option<String> {
    if !token.starts_with('-') {
        return None;
    }
    // Strip value suffixes like `--color[=WHEN]`, `--file=<FILE>`, `-f<arg>`
    let cut = token.find(['=', '[', '<']).unwrap_or(token.len());
    let base = token[..cut].trim_end_matches([';', ':', '.']);

    if let Some(rest) = base.strip_prefix("--") {
        if rest.is_empty()
            || !rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            || !rest
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            return None;
        }
        Some(base.to_string())
    } else if let Some(rest) = base.strip_prefix('-') {
        let mut chars = rest.chars();
        let ch = chars.next()?;
        if chars.next().is_some() || !ch.is_ascii_alphanumeric() {
            return None;
        }
        Some(base.to_string())
    } else {
        None
    }
}

fn is_safe_command_name(cmd: &str) -> bool {
    !cmd.is_empty()
        && !cmd.contains('/')
        && !cmd.contains('\\')
        && !cmd.contains('\0')
        && !cmd.chars().any(char::is_whitespace)
        && cmd != "."
        && cmd != ".."
        && !cmd.contains("..")
}

fn load_flag_file(path: &Path) -> Option<Vec<FlagSpec>> {
    let content = fs::read_to_string(path).ok()?;
    let parsed: FlagFile = toml::from_str(&content).ok()?;
    Some(parsed.flags)
}

fn save_flag_file(path: &Path, flags: &[FlagSpec]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let file = FlagFile {
        flags: flags.to_vec(),
    };
    let serialized = toml::to_string(&file).map_err(std::io::Error::other)?;
    atomic_write_bytes(path, serialized.as_bytes(), Some(0o600), false)
}

fn read_pipe_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = reader.by_ref().take(cap as u64).read_to_end(&mut out);
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    out
}

fn probe_command_help(cmd: &str) -> Vec<FlagSpec> {
    let Ok(mut child) = Command::new(cmd)
        .arg("--help")
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return Vec::new();
    };

    let stdout_handle = child
        .stdout
        .take()
        .map(|stdout| thread::spawn(move || read_pipe_capped(stdout, MAX_HELP_BYTES)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| thread::spawn(move || read_pipe_capped(stderr, MAX_HELP_BYTES)));

    let mut timed_out_or_err = false;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out_or_err = true;
                    break;
                }
                thread::sleep(PROBE_POLL_INTERVAL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                timed_out_or_err = true;
                break;
            }
        }
    }

    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if timed_out_or_err {
        return Vec::new();
    }

    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let flags = parse_help_flags(&stdout_text);
    if !flags.is_empty() {
        return flags;
    }

    let stderr_text = String::from_utf8_lossy(&stderr_bytes);
    parse_help_flags(&stderr_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn extract_context_handles_wrappers_env_and_pipes() {
        assert_eq!(
            extract_flag_context("pacman ", 7),
            Some(FlagContext {
                command: "pacman",
                token_start: 7,
                token: "",
            })
        );
        assert_eq!(
            extract_flag_context("pacman -", 8),
            Some(FlagContext {
                command: "pacman",
                token_start: 7,
                token: "-",
            })
        );
        assert_eq!(
            extract_flag_context("sudo pacman -S", 14),
            Some(FlagContext {
                command: "pacman",
                token_start: 12,
                token: "-S",
            })
        );
        assert_eq!(
            extract_flag_context("FOO=1 pacman ", 13),
            Some(FlagContext {
                command: "pacman",
                token_start: 13,
                token: "",
            })
        );
        assert_eq!(
            extract_flag_context("ls | grep -", 11),
            Some(FlagContext {
                command: "grep",
                token_start: 10,
                token: "-",
            })
        );
        assert_eq!(extract_flag_context("pacman", 6), None);
        assert_eq!(extract_flag_context("pacman foo", 10), None);
        assert_eq!(extract_flag_context("", 0), None);
    }

    #[test]
    fn parse_help_flags_handles_pacman_gnu_and_clap_styles() {
        let pacman_help = "\
usage:  pacman <operation> [...]
operations:
    pacman {-S --sync}           [options] [package(s)]
options:
    -S, --sync           Synchronize packages
    -h, --help           Print help
        --noconfirm      Do not ask for any confirmation
    -q, --quiet          Show less information
";
        let flags = parse_help_flags(pacman_help);
        assert!(flags.contains(&FlagSpec {
            flag: "-S".to_string(),
            description: Some("Synchronize packages".to_string()),
        }));
        assert!(flags.contains(&FlagSpec {
            flag: "--sync".to_string(),
            description: Some("Synchronize packages".to_string()),
        }));
        assert!(flags.contains(&FlagSpec {
            flag: "--noconfirm".to_string(),
            description: Some("Do not ask for any confirmation".to_string()),
        }));

        let gnu_help = "\
  -a, --all                  do not ignore entries starting with .
      --color[=WHEN]         color the output WHEN
  -f, --file <FILE>          read from file
";
        let gnu_flags = parse_help_flags(gnu_help);
        assert!(gnu_flags.iter().any(|f| f.flag == "--color"));
        assert!(gnu_flags.iter().any(|f| f.flag == "-f"));
        assert!(gnu_flags.iter().any(|f| f.flag == "--file"));
    }

    #[test]
    fn parse_help_flags_handles_pacman_brace_operations() {
        let real_pacman_help = r#"uso:  pacman <operação> [...]
operações:
    pacman {-h --help}
    pacman {-V --version}
    pacman {-D --database} <opções> <pacote(s)>
    pacman {-F --files}    [opções] [arquivo(s)]
    pacman {-Q --query}    [opções] [pacote(s)]
    pacman {-R --remove}   [opções] <pacote(s)>
    pacman {-S --sync}     [opções] [pacote(s)]
    pacman {-T --deptest}  [opções] [pacote(s)]
    pacman {-U --upgrade}  [opções] <arquivo(s)>

use "pacman {-h --help}" com uma operação para ver as opções disponíveis
"#;
        let flags = parse_help_flags(real_pacman_help);
        for expected in [
            "-h",
            "--help",
            "-V",
            "--version",
            "-D",
            "--database",
            "-F",
            "--files",
            "-Q",
            "--query",
            "-R",
            "--remove",
            "-S",
            "--sync",
            "-T",
            "--deptest",
            "-U",
            "--upgrade",
        ] {
            assert!(
                flags.iter().any(|f| f.flag == expected),
                "missing flag {expected} in {flags:?}"
            );
        }
    }

    #[test]
    fn config_overrides_cache_without_probing() {
        let tmp = TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        fs::write(
            cache_dir.join("mycmd.toml"),
            "[[flags]]\nflag = '--from-cache'\ndescription = 'Cached'\n",
        )
        .unwrap();
        fs::write(
            config_dir.join("mycmd.toml"),
            "[[flags]]\nflag = '--from-config'\ndescription = 'Custom'\n",
        )
        .unwrap();

        let mut store = FlagCompletionStore::with_dirs(config_dir, cache_dir, false);
        let (start, matches) = store.complete_flags("mycmd -", 7, 10).unwrap();
        assert_eq!(start, 6);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].flag, "--from-config");
        assert_eq!(matches[0].description.as_deref(), Some("Custom"));
    }

    #[test]
    fn reads_cache_when_config_missing() {
        let tmp = TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        fs::write(
            cache_dir.join("cachedcmd.toml"),
            "[[flags]]\nflag = '-z'\ndescription = 'Zip'\n",
        )
        .unwrap();

        let mut store = FlagCompletionStore::with_dirs(config_dir, cache_dir, false);
        let (_, matches) = store.complete_flags("cachedcmd ", 10, 10).unwrap();
        assert_eq!(matches[0].flag, "-z");
    }
}

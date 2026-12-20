use crate::config::EngineConfig;
use crate::radix::CommandStats;
use std::path::{Path, PathBuf};

/// Calcula o score de frecency (frequência + recência) para um comando em um contexto.
pub fn compute_score(
    stats: &CommandStats,
    context_weight: f64,
    now_secs: u64,
    config: &EngineConfig,
) -> f64 {
    let elapsed = now_secs.saturating_sub(stats.last_used) as f64;
    let half_life = config.half_life_secs.max(1.0);
    let decay = 1.0 / (1.0 + elapsed / half_life);

    let exit_weight = if stats.last_exit_code == 0 {
        1.0
    } else {
        config.error_penalty
    };

    context_weight * exit_weight * (stats.count as f64) * decay
}

/// Calcula um limite superior admissível para o score de qualquer nó na subárvore.
///
/// Usa `config.error_penalty.max(1.0)` para permanecer estritamente admissível mesmo quando
/// `error_penalty > 1.0`, e `saturating_sub` para preservar monotonicidade sob clock skew.
pub fn compute_upper_bound(
    max_count: u32,
    max_last_used: u64,
    context_weight: f64,
    now_secs: u64,
    config: &EngineConfig,
) -> f64 {
    let elapsed = now_secs.saturating_sub(max_last_used) as f64;
    let half_life = config.half_life_secs.max(1.0);
    let decay = 1.0 / (1.0 + elapsed / half_life);
    let max_exit_weight = config.error_penalty.max(1.0);

    context_weight * max_exit_weight * (max_count as f64) * decay
}

/// Valida se um comando `cd <alvo>` aponta para um diretório existente a partir de `pwd`.
/// Para comandos que não são `cd`, retorna `true`.
pub fn is_valid_cd_for_pwd(cmd: &str, pwd: &str) -> bool {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    is_valid_cd_for_pwd_with_home(cmd, pwd, home.as_deref())
}

/// Versão de `is_valid_cd_for_pwd` usando `home_dir` pré-resolvido (evita consultar `HOME` por candidato).
pub fn is_valid_cd_for_pwd_with_home(cmd: &str, pwd: &str, home_dir: Option<&Path>) -> bool {
    let trimmed = cmd.trim();
    let rest = match trimmed.strip_prefix("cd ") {
        Some(r) => r.trim(),
        None => return true,
    };

    // Comandos compostos (ex: `cd foo && ls`, `cd foo || exit 1`): valida apenas o argumento do `cd`
    let mut target_raw = rest
        .split("&&")
        .next()
        .unwrap_or(rest)
        .split("||")
        .next()
        .unwrap_or(rest)
        .split('|')
        .next()
        .unwrap_or(rest)
        .split(';')
        .next()
        .unwrap_or(rest)
        .trim();

    // Ignora flags iniciais de `cd` (`-L`, `-P`, `--`).
    while let Some(after) = target_raw
        .strip_prefix("-- ")
        .or_else(|| target_raw.strip_prefix("-L "))
        .or_else(|| target_raw.strip_prefix("-P "))
    {
        target_raw = after.trim();
    }

    if target_raw.is_empty() || target_raw == "-" || target_raw == "~" {
        return true;
    }

    // Remove aspas simples/duplas se envolverem o caminho inteiro; se não estiver em aspas simples,
    // desescapa espaços escapados (`Minha\ Pasta`).
    let is_single_quoted =
        target_raw.len() >= 2 && target_raw.starts_with('\'') && target_raw.ends_with('\'');
    let unquoted = strip_matching_quotes(target_raw);
    let normalized = if !is_single_quoted && unquoted.contains("\\ ") {
        std::borrow::Cow::Owned(unquoted.replace("\\ ", " "))
    } else {
        std::borrow::Cow::Borrowed(unquoted)
    };

    // Não descarta `~user`, variáveis de ambiente ($VAR), subshells ou globs.
    if normalized.starts_with('~') && !normalized.starts_with("~/") && normalized.as_ref() != "~" {
        return true;
    }
    if normalized.contains('$') || normalized.contains('`') || normalized.contains('*') {
        return true;
    }

    resolve_target_path(normalized.as_ref(), pwd, home_dir).is_none_or(|p| p.is_dir())
}

/// Fator multiplicador de validade do caminho de destino relativo a `pwd`:
/// - `cd <dir>` inexistente -> `0.0` (descartado)
/// - comandos de leitura/inspeção (`cat`, `bat`, `less`, `head`, `tail`, `ls`, `rm`, `source`, `.`)
///   cujo primeiro argumento de caminho não existe -> `0.25`
/// - comandos de edição/criação e demais comandos -> `1.0`
pub fn path_validity_factor(cmd: &str, pwd: &str, home_dir: Option<&Path>) -> f64 {
    let trimmed = cmd.trim();
    if trimmed.starts_with("cd ") {
        return if is_valid_cd_for_pwd_with_home(trimmed, pwd, home_dir) {
            1.0
        } else {
            0.0
        };
    }

    let mut parts = trimmed.split_whitespace();
    let Some(verb) = parts.next() else {
        return 1.0;
    };

    let is_read_inspect = matches!(
        verb,
        "cat" | "bat" | "less" | "head" | "tail" | "ls" | "rm" | "source" | "."
    );
    if !is_read_inspect {
        return 1.0;
    }

    let mut skip_next_value = false;
    for raw_arg in parts {
        if matches!(raw_arg, "|" | "||" | "&&" | ";" | ">" | ">>" | "<" | "2>") {
            break;
        }
        if skip_next_value {
            skip_next_value = false;
            continue;
        }
        if raw_arg.starts_with('-') {
            // Flags like `head -n 20 file.txt` or `tail -c 100 file.txt` take a numeric count next.
            if matches!(raw_arg, "-n" | "-c" | "--lines" | "--bytes") {
                skip_next_value = true;
            }
            continue;
        }

        let unquoted = strip_matching_quotes(raw_arg);
        if unquoted.is_empty()
            || unquoted == "-"
            || unquoted.contains('$')
            || unquoted.contains('`')
            || unquoted.contains('*')
            || unquoted.contains('?')
        {
            return 1.0;
        }

        return match resolve_target_path(unquoted, pwd, home_dir) {
            Some(resolved) if !resolved.exists() => 0.25,
            _ => 1.0,
        };
    }

    1.0
}

fn resolve_target_path(unquoted: &str, pwd: &str, home_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(after_tilde) = unquoted.strip_prefix("~/") {
        home_dir.map(|home| home.join(after_tilde))
    } else if unquoted == "~" {
        home_dir.map(Path::to_path_buf)
    } else if Path::new(unquoted).is_absolute() {
        Some(PathBuf::from(unquoted))
    } else {
        Some(Path::new(pwd).join(unquoted))
    }
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2 {
        let bytes = s.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            return &s[1..s.len() - 1];
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frequent_old_beats_single_recent_in_same_dir() {
        let cfg = EngineConfig::default();
        let now = 1_700_000_000;
        let two_days_ago = now - 2 * 86_400;
        let one_hour_ago = now - 3_600;

        let proj = CommandStats {
            count: 30,
            last_used: two_days_ago,
            last_exit_code: 0,
        };
        let tmp = CommandStats {
            count: 1,
            last_used: one_hour_ago,
            last_exit_code: 0,
        };

        let s_proj = compute_score(&proj, cfg.weight_exact_dir, now, &cfg);
        let s_tmp = compute_score(&tmp, cfg.weight_exact_dir, now, &cfg);
        assert!(s_proj > s_tmp, "proj={s_proj} should beat tmp={s_tmp}");
    }

    #[test]
    fn cd_validation_filters_missing_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("Projetos");
        std::fs::create_dir(&sub).unwrap();

        let pwd = dir.path().to_str().unwrap();
        assert!(is_valid_cd_for_pwd("cd Projetos", pwd));
        assert!(!is_valid_cd_for_pwd("cd NaoExiste", pwd));
        assert!(is_valid_cd_for_pwd("cd -", pwd));
        assert!(is_valid_cd_for_pwd("ls -la", pwd));
    }

    #[test]
    fn path_validity_factor_distinguishes_cd_read_and_edit_commands() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let existing_file = dir.path().join("notes.txt");
        std::fs::write(&existing_file, "hello").unwrap();

        let pwd = dir.path().to_str().unwrap();

        assert_eq!(path_validity_factor("cd sub", pwd, None), 1.0);
        assert_eq!(path_validity_factor("cd missing", pwd, None), 0.0);

        assert_eq!(path_validity_factor("cat notes.txt", pwd, None), 1.0);
        assert_eq!(path_validity_factor("cat missing.txt", pwd, None), 0.25);
        assert_eq!(
            path_validity_factor("head -n 20 missing.txt", pwd, None),
            0.25
        );
        assert_eq!(path_validity_factor("ls -la sub", pwd, None), 1.0);
        assert_eq!(path_validity_factor("ls -la missing", pwd, None), 0.25);
        assert_eq!(path_validity_factor("ls -la", pwd, None), 1.0);
        assert_eq!(path_validity_factor(". missing.sh", pwd, None), 0.25);

        // Edit/create commands must never be penalized even if target doesn't exist yet.
        assert_eq!(path_validity_factor("nvim brand_new.rs", pwd, None), 1.0);
        assert_eq!(path_validity_factor("touch new_file.txt", pwd, None), 1.0);
        assert_eq!(path_validity_factor("mkdir new_dir", pwd, None), 1.0);
    }

    #[test]
    fn upper_bound_is_admissible_with_high_error_penalty_and_clock_skew() {
        let cfg = EngineConfig {
            error_penalty: 2.5,
            ..Default::default()
        };
        let now = 1_700_000_000;

        for (count, last_used, exit) in [
            (1, now - 10_000, 0),
            (10, now - 100, 1),
            (5, now + 5_000, 1), // clock skew into the future
        ] {
            let stats = CommandStats {
                count,
                last_used,
                last_exit_code: exit,
            };
            let s = compute_score(&stats, cfg.weight_exact_dir, now, &cfg);
            let ub =
                compute_upper_bound(count + 2, last_used + 100, cfg.weight_exact_dir, now, &cfg);
            assert!(ub >= s, "upper bound {ub} must be >= score {s}");
        }
    }

    #[test]
    fn cd_validator_handles_escaped_spaces_flags_or_and_tilde_user() {
        let dir = tempfile::tempdir().unwrap();
        let space_dir = dir.path().join("Minha Pasta");
        std::fs::create_dir_all(&space_dir).unwrap();
        let pwd = dir.path().to_str().unwrap();

        assert!(is_valid_cd_for_pwd_with_home("cd Minha\\ Pasta", pwd, None));
        assert!(is_valid_cd_for_pwd_with_home(
            "cd -P Minha\\ Pasta",
            pwd,
            None
        ));
        assert!(is_valid_cd_for_pwd_with_home(
            "cd -- Minha\\ Pasta",
            pwd,
            None
        ));
        assert!(is_valid_cd_for_pwd_with_home(
            "cd Minha\\ Pasta || exit 1",
            pwd,
            None
        ));
        assert!(is_valid_cd_for_pwd_with_home("cd ~root", pwd, None));
        assert!(!is_valid_cd_for_pwd_with_home("cd Nao\\ Existe", pwd, None));
    }
}

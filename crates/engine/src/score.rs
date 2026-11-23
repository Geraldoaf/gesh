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

    // Comandos compostos (ex: `cd foo && ls`): valida apenas o argumento do `cd`
    let target_raw = rest
        .split("&&")
        .next()
        .unwrap_or(rest)
        .split(';')
        .next()
        .unwrap_or(rest)
        .trim();

    if target_raw.is_empty() || target_raw == "-" || target_raw == "~" {
        return true;
    }

    // Remove aspas simples/duplas simples se envolverem o caminho inteiro
    let unquoted = strip_matching_quotes(target_raw);

    // Se contém variáveis de ambiente ($VAR) ou subshells, não descartamos
    if unquoted.contains('$') || unquoted.contains('`') || unquoted.contains('*') {
        return true;
    }

    if let Some(after_tilde) = unquoted.strip_prefix("~/") {
        if let Some(home) = home_dir {
            home.join(after_tilde).is_dir()
        } else {
            true
        }
    } else if Path::new(unquoted).is_absolute() {
        Path::new(unquoted).is_dir()
    } else {
        Path::new(pwd).join(unquoted).is_dir()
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
            let ub = compute_upper_bound(count + 2, last_used + 100, cfg.weight_exact_dir, now, &cfg);
            assert!(ub >= s, "upper bound {ub} must be >= score {s}");
        }
    }
}

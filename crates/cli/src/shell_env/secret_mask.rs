use crate::cli_io::{posix_single_quote, sanitize_terminal_text};
use super::dotenv::{is_safe_dotenv_key, is_valid_env_key};
use gesh_engine::scrub::{contains_secret, looks_like_credential_url, looks_like_jwt};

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

    contains_secret(trimmed)
}

/// Mascara um valor sensível preservando no máximo os 4 primeiros e 4 últimos caracteres (`sk-p***8f2a`), ou `***` se `<= 8` chars.
pub fn mask_value(val: &str) -> String {
    if val.chars().count() <= 12 {
        return "***".to_string();
    }
    let prefix_end = val.char_indices().nth(4).map_or(val.len(), |(i, _)| i);
    let suffix_start = val.char_indices().rev().nth(3).map_or(0, |(i, _)| i);
    format!("{}***{}", &val[..prefix_end], &val[suffix_start..])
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

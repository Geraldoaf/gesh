use crate::cli_io::sanitize_terminal_text;
use std::collections::HashMap;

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
            | "NODE_OPTIONS"
            | "PYTHONPATH"
            | "RUBYOPT"
            | "PERL5OPT"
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

pub(super) fn upsert_kv(
    entries: &mut Vec<(String, String)>,
    index: &mut HashMap<String, usize>,
    k: String,
    v: String,
) {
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
            return Err(format!("Linha {entry_line}: esperado formato CHAVE=VALOR."));
        };

        let key = header[..eq_rel].trim();
        if !is_valid_env_key(key) {
            return Err(format!(
                "Linha {entry_line}: nome de variável inválido '{}'.",
                sanitize_terminal_text(key)
            ));
        }
        if !is_safe_dotenv_key(key) {
            return Err(format!(
                "Linha {entry_line}: variável protegida/perigosa não permitida em .env: '{}'.",
                sanitize_terminal_text(key)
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
            return Err(format!(
                "Nome de variável inválido na entrada --from-nul: '{}'.",
                sanitize_terminal_text(key)
            ));
        }
        if !is_safe_dotenv_key(key) {
            return Err(format!(
                "Variável protegida/perigosa não permitida na entrada --from-nul: '{}'.",
                sanitize_terminal_text(key)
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

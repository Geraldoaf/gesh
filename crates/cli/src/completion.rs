use std::path::{Path, PathBuf};

/// Fallback de completion de arquivos/diretórios quando o usuário aperta Tab
/// e não há sugestão vinda da árvore.
/// Retorna a string a ser inserida na posição do cursor (sufixo faltante).
pub fn complete_path(buffer: &str, cursor: usize, pwd: &str) -> Option<String> {
    let before = &buffer[..cursor];
    let token_start = before
        .rfind(|c: char| c.is_whitespace())
        .map(|i| i + 1)
        .unwrap_or(0);
    let token = &before[token_start..];

    let (dir_part, file_prefix) = match token.rfind('/') {
        Some(idx) => (&token[..=idx], &token[idx + 1..]),
        None => ("", token),
    };

    let search_dir: PathBuf = if dir_part.is_empty() {
        PathBuf::from(pwd)
    } else if let Some(after_tilde) = dir_part.strip_prefix("~/") {
        let home = std::env::var("HOME").ok()?;
        Path::new(&home).join(after_tilde)
    } else if dir_part == "~" {
        let home = std::env::var("HOME").ok()?;
        PathBuf::from(home)
    } else if Path::new(dir_part).is_absolute() {
        PathBuf::from(dir_part)
    } else {
        Path::new(pwd).join(dir_part)
    };

    let entries = std::fs::read_dir(&search_dir).ok()?;
    let mut matches: Vec<(String, bool)> = Vec::new();

    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // Ignora dotfiles a menos que o usuário tenha digitado '.' explicitamente
        if name.starts_with('.') && !file_prefix.starts_with('.') {
            continue;
        }
        if name.starts_with(file_prefix) {
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            matches.push((name, is_dir));
        }
    }

    if matches.is_empty() {
        return None;
    }

    matches.sort_by(|a, b| a.0.cmp(&b.0));

    if matches.len() == 1 {
        let (name, is_dir) = &matches[0];
        let mut suffix = name[file_prefix.len()..].to_string();
        if *is_dir {
            suffix.push('/');
        } else {
            suffix.push(' ');
        }
        return Some(suffix);
    }

    // Múltiplos matches: insere o maior prefixo comum
    let lcp = longest_common_prefix(&matches);
    if lcp.len() > file_prefix.len() {
        Some(lcp[file_prefix.len()..].to_string())
    } else {
        None
    }
}

fn longest_common_prefix(items: &[(String, bool)]) -> String {
    let Some((first, _)) = items.first() else {
        return String::new();
    };
    let mut prefix = first.as_str();
    for (s, _) in &items[1..] {
        let common_bytes = prefix
            .char_indices()
            .zip(s.chars())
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

use crate::cli_io::shell_quote;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

pub(super) fn find_command_word_at_cursor(buffer: &str, cursor: usize) -> Option<(usize, usize)> {
    let cursor = cursor.min(buffer.len());
    if !buffer.is_char_boundary(cursor) {
        return None;
    }
    if cursor < buffer.len() && !buffer[cursor..].starts_with(char::is_whitespace) {
        return None;
    }
    let before = &buffer[..cursor];
    let word_start = before
        .rfind(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|'))
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    if word_start == cursor {
        return None;
    }

    let prefix = before[..word_start].trim_end();
    if prefix.is_empty()
        || prefix.ends_with(';')
        || prefix.ends_with("&&")
        || prefix.ends_with("||")
        || prefix.ends_with('|')
    {
        Some((word_start, cursor))
    } else {
        None
    }
}

pub(super) fn sanitize_ghost_suffix(suffix: &str) -> Cow<'_, str> {
    if !suffix.chars().any(char::is_control) {
        return Cow::Borrowed(suffix);
    }
    let mut out = String::with_capacity(suffix.len());
    for ch in suffix.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Versão do buffer para render: mantém `\n` (multi-linha), troca `\r`/`\t`
/// por espaço e descarta os demais caracteres de controle (ESC/OSC/CSI/BEL),
/// mapeando junto o offset do cursor para a string sanitizada. Sem controles,
/// devolve borrow com o cursor intacto (custo zero no caso comum).
pub(super) fn sanitize_buffer_view(buffer: &str, cursor: usize) -> (Cow<'_, str>, usize) {
    let cursor = cursor.min(buffer.len());
    if !buffer.chars().any(|c| c.is_control() && c != '\n') {
        return (Cow::Borrowed(buffer), cursor);
    }
    let mut out = String::with_capacity(buffer.len());
    let mut view_cursor = 0usize;
    for (idx, ch) in buffer.char_indices() {
        if idx == cursor {
            view_cursor = out.len();
        }
        match ch {
            '\n' => out.push('\n'),
            '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    if cursor == buffer.len() {
        view_cursor = out.len();
    }
    (Cow::Owned(out), view_cursor)
}

pub(super) fn resolve_path_for_pwd_with_home(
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

pub(super) fn shell_quote_tilde_safe(s: &str) -> String {
    if s == "~" {
        return "~".to_string();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return format!("~/{}", shell_quote(rest));
    }
    shell_quote(s)
}

/// Quoteia um caminho aceito via completion apenas quando ele contém metacaracteres
/// do shell (espaço, `$`, crase, parênteses, globs...) ou caracteres de controle,
/// preservando `~`/`~/` fora das aspas e nomes UTF-8 com acentos sem aspas desnecessárias.
pub(super) fn quote_completed_path(rep: &str) -> String {
    let needs_quote = rep.char_indices().any(|(idx, ch)| {
        ch.is_control()
            || matches!(
                ch,
                ' ' | '\t'
                    | '$'
                    | '`'
                    | '"'
                    | '\''
                    | '\\'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '*'
                    | '?'
                    | '&'
                    | '|'
                    | ';'
                    | '<'
                    | '>'
                    | '!'
                    | '#'
                    | '='
            )
            || (ch == '~' && idx > 0)
    });
    if needs_quote {
        shell_quote_tilde_safe(rep)
    } else {
        rep.to_string()
    }
}

pub(super) fn sanitize_pasted_text(text: &str) -> String {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
        } else if ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if ch.is_control() {
            // Descarta caracteres de controle arbitrários (ESC/CSI/OSC/BEL/C1)
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1);
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub(super) fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

pub(super) fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let before = &s[..idx.min(s.len())];
    let mut iter = before.char_indices().rev().peekable();
    // Pula espaços à esquerda
    while let Some(&(_, c)) = iter.peek() {
        if c.is_whitespace() {
            iter.next();
        } else {
            break;
        }
    }
    // Pula caracteres da palavra
    while let Some(&(_, c)) = iter.peek() {
        if !c.is_whitespace() && c != '/' {
            iter.next();
        } else {
            break;
        }
    }
    iter.peek().map(|&(i, c)| i + c.len_utf8()).unwrap_or(0)
}

pub(super) fn next_word_boundary(s: &str, idx: usize) -> usize {
    let after = &s[idx..];
    let mut iter = after.char_indices().peekable();
    while let Some(&(_, c)) = iter.peek() {
        if c.is_whitespace() {
            iter.next();
        } else {
            break;
        }
    }
    while let Some(&(rel, c)) = iter.peek() {
        if !c.is_whitespace() && c != '/' {
            iter.next();
        } else {
            return idx + rel + if c == '/' { c.len_utf8() } else { 0 };
        }
    }
    s.len()
}

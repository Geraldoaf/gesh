use crate::highlight::Highlighter;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gesh_engine::Engine;
use std::net::IpAddr;
use unicode_width::UnicodeWidthChar;

const COMMON_PRIORITY_COMMANDS: &[&str] = &[
    "rm",
    "vim",
    "nvim",
    "git",
    "ssh",
    "ls",
    "cd",
    "cat",
    "grep",
    "rg",
    "cargo",
    "sudo",
    "mkdir",
    "cp",
    "mv",
    "docker",
    "python3",
    "npm",
    "node",
    "curl",
    "tar",
    "less",
    "htop",
    "pacman",
    "systemctl",
];

const COMMAND_WRAPPERS: &[&str] = &["sudo", "doas", "time", "command", "nohup", "exec"];

/// Opções de `sudo`/`doas` que consomem o próximo token como argumento.
const SUDO_VALUE_OPTIONS: &[&str] = &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-T", "-U"];

/// Opções do `ssh` que consomem o próximo token como argumento.
const SSH_VALUE_OPTIONS: &[&str] = &[
    "-b", "-B", "-c", "-D", "-E", "-F", "-i", "-I", "-J", "-l", "-L", "-m", "-o", "-O", "-p", "-Q",
    "-R", "-S", "-w", "-W",
];

/// Correção sugerida para uma linha de comando antes da execução.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Correction {
    pub original: String,
    pub corrected: String,
    pub summary: String,
}

/// Ação retornada pelo prompt de confirmação de correção.
#[derive(Debug, PartialEq, Eq)]
pub enum CorrectionAction {
    Continue,
    Accept(String),
    RunOriginal(String),
    Edit(String),
    Cancel,
}

/// Overlay de linha única abaixo do prompt para confirmar correções no Enter.
pub struct CorrectionPrompt {
    active: Option<Correction>,
}

impl Default for CorrectionPrompt {
    fn default() -> Self {
        Self::new()
    }
}

impl CorrectionPrompt {
    pub fn new() -> Self {
        Self { active: None }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn open(&mut self, correction: Correction) {
        self.active = Some(correction);
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> CorrectionAction {
        let Some(ref active) = self.active else {
            return CorrectionAction::Continue;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        match key.code {
            KeyCode::Enter
            | KeyCode::Char('s')
            | KeyCode::Char('S')
            | KeyCode::Char('y')
            | KeyCode::Char('Y')
                if !ctrl =>
            {
                let corrected = active.corrected.clone();
                self.active = None;
                CorrectionAction::Accept(corrected)
            }
            KeyCode::Char('n') | KeyCode::Char('N') if !ctrl => {
                let original = active.original.clone();
                self.active = None;
                CorrectionAction::RunOriginal(original)
            }
            KeyCode::Char('e') | KeyCode::Char('E') if !ctrl => {
                let corrected = active.corrected.clone();
                self.active = None;
                CorrectionAction::Edit(corrected)
            }
            KeyCode::Esc => {
                self.active = None;
                CorrectionAction::Cancel
            }
            KeyCode::Char('c') if ctrl => {
                self.active = None;
                CorrectionAction::Cancel
            }
            _ => CorrectionAction::Continue,
        }
    }

    pub fn rendered_row_count(&self) -> usize {
        usize::from(self.active.is_some())
    }

    pub fn render_into(&self, out: &mut String, term_cols: usize) {
        let Some(ref active) = self.active else {
            return;
        };
        if term_cols == 0 {
            return;
        }

        let prefix = "Corrigir: ";
        let suffix = " [S/n/e]";
        let safe_summary = sanitize_inline(&active.summary);

        let prefix_w = text_width(prefix);
        let suffix_w = text_width(suffix);
        let available = term_cols.saturating_sub(prefix_w + suffix_w);

        out.push_str("\x1b[33m");
        out.push_str(prefix);
        out.push_str("\x1b[0m");

        if available > 0 {
            let mut used = 0usize;
            for ch in safe_summary.chars() {
                let w = ch.width().unwrap_or(0);
                if used + w > available {
                    if available >= 1 && used < available {
                        out.push('…');
                    }
                    break;
                }
                out.push(ch);
                used += w;
            }
        }

        out.push_str("\x1b[90m");
        out.push_str(suffix);
        out.push_str("\x1b[0m");
    }
}

fn sanitize_inline(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn text_width(s: &str) -> usize {
    s.chars().filter_map(UnicodeWidthChar::width).sum()
}

/// Distância de Damerau-Levenshtein (Optimal String Alignment).
/// Trata inserção, remoção, substituição e transposição adjacente como custo 1.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();

    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    let stride = n + 1;
    let mut dp = vec![0usize; (m + 1) * stride];

    for i in 0..=m {
        dp[i * stride] = i;
    }
    for (j, cell) in dp.iter_mut().enumerate().take(n + 1) {
        *cell = j;
    }

    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let del = dp[(i - 1) * stride + j] + 1;
            let ins = dp[i * stride + (j - 1)] + 1;
            let sub = dp[(i - 1) * stride + (j - 1)] + cost;
            let mut best = del.min(ins).min(sub);

            if i > 1
                && j > 1
                && a_chars[i - 1] == b_chars[j - 2]
                && a_chars[i - 2] == b_chars[j - 1]
            {
                let trans = dp[(i - 2) * stride + (j - 2)] + 1;
                best = best.min(trans);
            }

            dp[i * stride + j] = best;
        }
    }

    dp[m * stride + n]
}

/// Retorna uma correção sugerida para `line`, se houver erro reconhecido.
pub fn suggest_correction(
    line: &str,
    pwd: &str,
    highlighter: &Highlighter,
    engine: &Engine,
) -> Option<Correction> {
    if line.contains('\n') {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let (first_start, first_end) = next_token_span(line, 0)?;
    let initial = &line[first_start..first_end];

    // Regra 1: `cd..` -> `cd ..`
    if initial == "cd.." {
        let mut corrected = String::with_capacity(line.len() + 1);
        corrected.push_str(&line[..first_start]);
        corrected.push_str("cd ..");
        corrected.push_str(&line[first_end..]);
        return Some(Correction {
            original: line.to_string(),
            corrected,
            summary: "'cd..' -> 'cd ..'".to_string(),
        });
    }

    let (start, end) = unwrap_command_span(line, first_start, first_end)?;
    let first = &line[start..end];

    // Regra 2: `ssh ip@usuario` -> `ssh usuario@ip`
    if first == "ssh" {
        return suggest_ssh_swap(line, end);
    }

    // Regra 3: typo no nome do comando
    if first.len() < 2 || first.contains('/') || first.contains('=') {
        return None;
    }
    if highlighter.is_valid_command(first, pwd) {
        return None;
    }

    let first_len = first.chars().count();
    let max_dist = if first_len <= 3 { 1 } else { 2 };

    let mut min_dist = max_dist + 1;
    let mut candidates: Vec<(&str, usize, usize)> = Vec::new();

    for cand in highlighter.known_commands_iter() {
        if cand == first {
            continue;
        }
        let cand_len = cand.chars().count();
        let len_diff = first_len.abs_diff(cand_len);
        if len_diff > max_dist || len_diff > min_dist {
            continue;
        }
        let dist = damerau_levenshtein(first, cand);
        if dist == 0 || dist > max_dist || dist > min_dist {
            continue;
        }
        if dist < min_dist {
            min_dist = dist;
            candidates.clear();
        }
        candidates.push((cand, dist, len_diff));
    }

    let mut best: Option<(&str, usize, bool, bool, bool, usize)> = None;
    for (cand, dist, len_diff) in candidates {
        let in_history = engine
            .suggest(pwd, cand, 1)
            .first()
            .is_some_and(|s| s.command.starts_with(cand));
        let anagram = is_anagram(first, cand);
        let is_common = COMMON_PRIORITY_COMMANDS.contains(&cand);

        let key = (dist, !in_history, !anagram, !is_common, len_diff, cand);
        match best {
            None => best = Some((cand, dist, in_history, anagram, is_common, len_diff)),
            Some((b_cand, b_dist, b_hist, b_anagram, b_common, b_ldiff)) => {
                let b_key = (b_dist, !b_hist, !b_anagram, !b_common, b_ldiff, b_cand);
                if key < b_key {
                    best = Some((cand, dist, in_history, anagram, is_common, len_diff));
                }
            }
        }
    }

    let (best_cmd, _, _, _, _, _) = best?;
    let mut corrected = String::with_capacity(line.len() + best_cmd.len());
    corrected.push_str(&line[..start]);
    corrected.push_str(best_cmd);
    corrected.push_str(&line[end..]);

    Some(Correction {
        original: line.to_string(),
        corrected,
        summary: format!("'{first}' -> '{best_cmd}'"),
    })
}

fn unwrap_command_span(line: &str, mut start: usize, mut end: usize) -> Option<(usize, usize)> {
    while COMMAND_WRAPPERS.contains(&&line[start..end]) {
        let wrapper = &line[start..end];
        let has_value_opts = matches!(wrapper, "sudo" | "doas");
        let mut pos = end;
        let mut skip_next = false;
        let mut next_cmd = None;

        while let Some((tok_start, tok_end)) = next_token_span(line, pos) {
            pos = tok_end;
            let tok = &line[tok_start..tok_end];

            if skip_next {
                skip_next = false;
                continue;
            }
            if tok == "--" {
                continue;
            }
            if tok.starts_with('-') && tok.len() >= 2 {
                if has_value_opts && tok.len() == 2 && SUDO_VALUE_OPTIONS.contains(&tok) {
                    skip_next = true;
                }
                continue;
            }
            if tok.contains('=') {
                continue;
            }
            next_cmd = Some((tok_start, tok_end));
            break;
        }

        let (ns, ne) = next_cmd?;
        start = ns;
        end = ne;
    }

    Some((start, end))
}

fn suggest_ssh_swap(line: &str, after_ssh: usize) -> Option<Correction> {
    let mut pos = after_ssh;
    let mut skip_next = false;

    while let Some((start, end)) = next_token_span(line, pos) {
        pos = end;
        let tok = &line[start..end];

        if skip_next {
            skip_next = false;
            continue;
        }
        if tok == "--" {
            // Próximo token é o destino; continua para avaliá-lo.
            continue;
        }
        if tok.starts_with('-') && tok.len() >= 2 {
            if tok.len() == 2 && SSH_VALUE_OPTIONS.contains(&tok) {
                skip_next = true;
            }
            continue;
        }

        // Primeiro token posicional é o destino do ssh.
        let mut parts = tok.split('@');
        let (Some(left), Some(right), None) = (parts.next(), parts.next(), parts.next()) else {
            return None;
        };
        if left.is_empty() || right.is_empty() || left.contains('/') || right.contains('/') {
            return None;
        }

        if looks_like_host_or_ip(left) && looks_like_username(right) {
            let swapped = format!("{right}@{left}");
            let mut corrected = String::with_capacity(line.len());
            corrected.push_str(&line[..start]);
            corrected.push_str(&swapped);
            corrected.push_str(&line[end..]);
            return Some(Correction {
                original: line.to_string(),
                corrected,
                summary: format!("'{tok}' -> '{swapped}'"),
            });
        }

        return None;
    }

    None
}

fn is_anagram(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut ac: Vec<char> = a.chars().collect();
    let mut bc: Vec<char> = b.chars().collect();
    ac.sort_unstable();
    bc.sort_unstable();
    ac == bc
}

fn looks_like_host_or_ip(s: &str) -> bool {
    if s.parse::<IpAddr>().is_ok() {
        return true;
    }
    if let Some(inner) = s.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        if inner.parse::<IpAddr>().is_ok() {
            return true;
        }
    }
    s.contains('.')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
}

fn looks_like_username(s: &str) -> bool {
    if s.contains('.') || s.contains(':') {
        return false;
    }
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn next_token_span(s: &str, from: usize) -> Option<(usize, usize)> {
    let rest = s.get(from..)?;
    let start_rel = rest.find(|c: char| !c.is_whitespace())?;
    let start = from + start_rel;
    let tail = &s[start..];
    let end_rel = tail.find(char::is_whitespace).unwrap_or(tail.len());
    Some((start, start + end_rel))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gesh_engine::config::EngineConfig;

    fn test_highlighter() -> Highlighter {
        let mut h = Highlighter::new();
        h.add_commands([
            "rm", "vim", "nvim", "git", "ssh", "cd", "ls", "cargo", "sudo", "pacman",
        ]);
        h
    }

    fn test_engine() -> Engine {
        Engine::in_memory(EngineConfig::default())
    }

    #[test]
    fn damerau_levenshtein_handles_transpositions_and_substitutions() {
        assert_eq!(damerau_levenshtein("mr", "rm"), 1);
        assert_eq!(damerau_levenshtein("vin", "vim"), 1);
        assert_eq!(damerau_levenshtein("gti", "git"), 1);
        assert_eq!(damerau_levenshtein("vim", "vim"), 0);
        assert_eq!(damerau_levenshtein("ca", "cat"), 1);
    }

    #[test]
    fn suggests_command_typos() {
        let h = test_highlighter();
        let e = test_engine();

        let mr = suggest_correction("mr arquivo.txt", "/tmp", &h, &e).unwrap();
        assert_eq!(mr.corrected, "rm arquivo.txt");
        assert_eq!(mr.summary, "'mr' -> 'rm'");

        let vin = suggest_correction("vin main.rs", "/tmp", &h, &e).unwrap();
        assert_eq!(vin.corrected, "vim main.rs");
        assert_eq!(vin.summary, "'vin' -> 'vim'");
    }

    #[test]
    fn suggests_cd_dot_dot() {
        let h = test_highlighter();
        let e = test_engine();

        let corr = suggest_correction("cd..", "/tmp", &h, &e).unwrap();
        assert_eq!(corr.corrected, "cd ..");
        assert_eq!(corr.summary, "'cd..' -> 'cd ..'");
    }

    #[test]
    fn suggests_ssh_user_host_swap() {
        let h = test_highlighter();
        let e = test_engine();

        let ip = suggest_correction("ssh 192.168.1.10@root", "/tmp", &h, &e).unwrap();
        assert_eq!(ip.corrected, "ssh root@192.168.1.10");
        assert_eq!(ip.summary, "'192.168.1.10@root' -> 'root@192.168.1.10'");

        let with_port = suggest_correction("ssh -p 2222 10.0.0.5@admin", "/tmp", &h, &e).unwrap();
        assert_eq!(with_port.corrected, "ssh -p 2222 admin@10.0.0.5");

        let domain = suggest_correction("ssh server.example.com@deploy", "/tmp", &h, &e).unwrap();
        assert_eq!(domain.corrected, "ssh deploy@server.example.com");
    }

    #[test]
    fn unwraps_sudo_and_wrappers() {
        let h = test_highlighter();
        let e = test_engine();

        let p = suggest_correction("sudo pacma -Syu", "/tmp", &h, &e).unwrap();
        assert_eq!(p.corrected, "sudo pacman -Syu");
        assert_eq!(p.summary, "'pacma' -> 'pacman'");

        let p_flag = suggest_correction("sudo -u root pacma -Syu", "/tmp", &h, &e).unwrap();
        assert_eq!(p_flag.corrected, "sudo -u root pacman -Syu");

        let ssh = suggest_correction("sudo ssh 10.0.0.1@root", "/tmp", &h, &e).unwrap();
        assert_eq!(ssh.corrected, "sudo ssh root@10.0.0.1");

        assert!(suggest_correction("sudo pacman -Syu", "/tmp", &h, &e).is_none());
    }

    #[test]
    fn ignores_valid_commands_and_valid_ssh() {
        let h = test_highlighter();
        let e = test_engine();

        assert!(suggest_correction("rm arquivo.txt", "/tmp", &h, &e).is_none());
        assert!(suggest_correction("vim main.rs", "/tmp", &h, &e).is_none());
        assert!(suggest_correction("ssh root@192.168.1.10", "/tmp", &h, &e).is_none());
        assert!(suggest_correction("# comentario", "/tmp", &h, &e).is_none());
        assert!(suggest_correction("echo oi\necho tchau", "/tmp", &h, &e).is_none());
    }
}

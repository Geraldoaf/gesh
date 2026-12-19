use super::{HistoryEvent, Storage};
use crate::scrub::contains_secret;
use std::fs;
use std::path::Path;

impl Storage {
    /// Importa comandos de um arquivo `~/.bash_history` como seed no histórico global.
    pub fn import_bash_history(
        &mut self,
        bash_history: &Path,
        now_secs: u64,
        scrub_secrets: bool,
    ) -> std::io::Result<usize> {
        let bytes = fs::read(bash_history)?;
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let mut pending_ts: Option<u64> = None;
        let mut events = Vec::new();

        for (i, raw) in lines.iter().enumerate() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(ts_str) = line.strip_prefix('#') {
                if let Ok(ts) = ts_str.parse::<u64>() {
                    pending_ts = Some(ts);
                    continue;
                }
            }
            if scrub_secrets && contains_secret(line) {
                pending_ts = None;
                continue;
            }

            let ts = pending_ts
                .take()
                .unwrap_or_else(|| fallback_ts(now_secs, total, i));
            push_imported_event(&mut events, ts, line);
        }

        self.append_imported_events(events)
    }

    /// Importa histórico do Zsh (`: <ts>:<dur>;<cmd>` e linhas simples).
    pub fn import_zsh_history(
        &mut self,
        zsh_history: &Path,
        now_secs: u64,
        scrub_secrets: bool,
    ) -> std::io::Result<usize> {
        let bytes = fs::read(zsh_history)?;
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let mut events = Vec::new();

        for (i, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (ts_opt, cmd) = parse_zsh_line(trimmed);
            if cmd.is_empty() || (scrub_secrets && contains_secret(cmd)) {
                continue;
            }
            let ts = ts_opt.unwrap_or_else(|| fallback_ts(now_secs, total, i));
            push_imported_event(&mut events, ts, cmd);
        }

        self.append_imported_events(events)
    }

    /// Importa histórico do Fish (`- cmd: ...` + `when: <ts>` estilo YAML, desescapando `\n`/`\\`).
    pub fn import_fish_history(
        &mut self,
        fish_history: &Path,
        now_secs: u64,
        scrub_secrets: bool,
    ) -> std::io::Result<usize> {
        let bytes = fs::read(fish_history)?;
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();

        let mut events = Vec::new();
        let mut pending_cmd: Option<(String, usize)> = None;
        let mut pending_ts: Option<u64> = None;

        let flush_entry = |pending_cmd: &mut Option<(String, usize)>,
                           pending_ts: &mut Option<u64>,
                           events: &mut Vec<HistoryEvent>| {
            if let Some((cmd, line_idx)) = pending_cmd.take() {
                let ts = pending_ts
                    .take()
                    .unwrap_or_else(|| fallback_ts(now_secs, total, line_idx));
                let trimmed = cmd.trim();
                if !trimmed.is_empty() && !(scrub_secrets && contains_secret(trimmed)) {
                    push_imported_event(events, ts, trimmed);
                }
            } else {
                *pending_ts = None;
            }
        };

        for (i, raw) in lines.iter().enumerate() {
            let line = raw.trim_end_matches('\r');
            if let Some(raw_cmd) = line.strip_prefix("- cmd: ") {
                flush_entry(&mut pending_cmd, &mut pending_ts, &mut events);
                pending_cmd = Some((unescape_fish_cmd(raw_cmd), i));
            } else if let Some(when_raw) = line.trim_start().strip_prefix("when:") {
                if pending_cmd.is_some() {
                    if let Ok(ts) = when_raw.trim().parse::<u64>() {
                        pending_ts = Some(ts);
                    }
                }
            }
        }
        flush_entry(&mut pending_cmd, &mut pending_ts, &mut events);

        self.append_imported_events(events)
    }
}

#[inline]
fn fallback_ts(now_secs: u64, total: usize, line_idx: usize) -> u64 {
    let offset = (total.saturating_sub(line_idx)) as u64 * 60;
    now_secs.saturating_sub(offset)
}

#[inline]
fn push_imported_event(events: &mut Vec<HistoryEvent>, ts: u64, cmd: &str) {
    events.push(HistoryEvent {
        ts,
        pwd: String::new(),
        cmd: cmd.to_string(),
        exit: 0,
        prev: None,
    });
}

fn parse_zsh_line(line: &str) -> (Option<u64>, &str) {
    if let Some(rest) = line.strip_prefix(": ") {
        if let Some((meta, cmd)) = rest.split_once(';') {
            if let Some(ts_part) = meta.split(':').next() {
                if let Ok(ts) = ts_part.trim().parse::<u64>() {
                    return (Some(ts), cmd.trim());
                }
            }
        }
    }
    (None, line.trim())
}

fn unescape_fish_cmd(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

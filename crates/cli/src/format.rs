use crate::cli_io::sanitize_terminal_text;
use gesh_engine::{EngineStats, ForgetReport, Suggestion};
use std::fmt::Write as _;

pub(crate) fn format_stats_report(stats: &EngineStats) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "gesh — Estatísticas do Histórico");
    let _ = writeln!(out, "  Comandos únicos : {}", stats.unique_commands);
    let _ = writeln!(out, "  Diretórios      : {}", stats.total_directories);
    let _ = writeln!(out, "  WAL (events)    : {}", format_bytes(stats.wal_bytes));
    match stats.snapshot_bytes {
        Some(snap_b) => {
            if stats.wal_bytes > 0 && snap_b > 0 {
                let ratio = snap_b as f64 / stats.wal_bytes as f64 * 100.0;
                let factor = stats.wal_bytes as f64 / snap_b as f64;
                let _ = writeln!(
                    out,
                    "  Snapshot (bin)  : {} ({ratio:.1}% do WAL, compressão {factor:.2}x)",
                    format_bytes(snap_b)
                );
            } else {
                let _ = writeln!(out, "  Snapshot (bin)  : {}", format_bytes(snap_b));
            }
        }
        None => {
            let _ = writeln!(
                out,
                "  Snapshot (bin)  : não gerado (execute `gesh compact`)"
            );
        }
    }
    if !stats.top_directories.is_empty() {
        let _ = writeln!(out, "\nTop diretórios:");
        for (i, (dir, count)) in stats.top_directories.iter().enumerate() {
            let _ = writeln!(
                out,
                "  {}. {} ({} comandos)",
                i + 1,
                sanitize_terminal_text(dir),
                count
            );
        }
    }
    if !stats.top_commands.is_empty() {
        let _ = writeln!(out, "\nTop comandos:");
        for (i, (cmd, count)) in stats.top_commands.iter().enumerate() {
            let _ = writeln!(
                out,
                "  {}. {} ({}x)",
                i + 1,
                sanitize_terminal_text(cmd),
                count
            );
        }
    }
    out
}

pub(crate) fn format_suggest_report(res: &[Suggestion]) -> String {
    let mut out = String::new();
    for (i, s) in res.iter().enumerate() {
        let _ = writeln!(
            out,
            "{}. {}  (score={:.2}, count={}, src={:?})",
            i + 1,
            sanitize_terminal_text(&s.command),
            s.score,
            s.count,
            s.source
        );
    }
    out
}

pub(crate) fn format_forget_report(report: &ForgetReport, dry_run: bool) -> String {
    if report.matched_events == 0 {
        return "Nenhum evento encontrado para o padrão informado.\n".to_string();
    }
    let mut out = String::new();
    if dry_run {
        let _ = writeln!(
            out,
            "[dry-run] {} evento(s) ({} comando(s) único(s)) seriam removidos:",
            report.matched_events, report.matched_unique_commands
        );
    } else {
        let _ = writeln!(
            out,
            "Removido(s) {} evento(s) ({} comando(s) único(s)) de events.jsonl e snapshot.bin atualizado:",
            report.matched_events, report.matched_unique_commands
        );
    }
    for cmd in &report.sample_commands {
        let _ = writeln!(out, "  - {}", sanitize_terminal_text(cmd));
    }
    if report.matched_unique_commands > report.sample_commands.len() {
        let _ = writeln!(
            out,
            "  ... e mais {} comando(s) único(s).",
            report.matched_unique_commands - report.sample_commands.len()
        );
    }
    out
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MB {
        format!("{:.2} MB ({bytes} B)", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.1} KB ({bytes} B)", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

#![forbid(unsafe_code)]

mod completion;
mod editor;
mod highlight;
mod pager;
mod pty;
mod search_ui;
mod shell_env;

use gesh_engine::{config::EngineConfig, Engine, EngineStats, ForgetReport, Suggestion};
use shell_env::{sanitize_terminal_path, sanitize_terminal_text, write_stdout, writeln_stdout, CliError};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const INIT_BASH: &str = include_str!("../../../shell/init.bash");

fn out_write(s: &str) {
    if let Err(err) = write_stdout(s) {
        eprintln!("gesh: erro ao escrever em stdout: {err}");
        std::process::exit(1);
    }
}

fn out_writeln(s: &str) {
    if let Err(err) = writeln_stdout(s) {
        eprintln!("gesh: erro ao escrever em stdout: {err}");
        std::process::exit(1);
    }
}

fn open_engine_or_exit() -> Engine {
    match Engine::open_default() {
        Ok(e) => e,
        Err(err) => {
            eprintln!("gesh: erro ao abrir banco de histórico: {err}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    match args.get(1).map(|s| s.as_str()) {
        None => {
            if let Err(err) = pty::run_pty_session_parallel() {
                eprintln!("gesh: erro na sessão PTY: {err}");
                std::process::exit(1);
            }
        }
        Some("init") => match parse_init_args(&args[2..]) {
            Ok(InitAction::Bash) => out_write(INIT_BASH),
            Ok(InitAction::Help) => out_writeln("Uso: gesh init [bash]"),
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(err.exit_code());
            }
        },
        Some("config") => match parse_config_args(&args[2..]) {
            Ok(ConfigAction::Help) => out_writeln("Uso: gesh config init [--force]"),
            Ok(ConfigAction::Init { force }) => {
                let path = gesh_engine::default_config_path();
                if let Err(err) = init_config_at(&path, force) {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
                out_writeln(&format!(
                    "Configuração padrão gravada em {}",
                    sanitize_terminal_path(&path)
                ));
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(err.exit_code());
            }
        },
        Some("stats") => {
            match check_no_extra_args(&args[2..], "Uso: gesh stats") {
                Ok(true) => {
                    out_writeln("Uso: gesh stats");
                    return;
                }
                Ok(false) => {}
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
            }
            let engine = open_engine_or_exit();
            let stats = engine.stats();
            out_write(&format_stats_report(&stats));
        }
        Some("import-bash") => {
            let hist_path = match parse_import_args(&args[2..], "import-bash") {
                Ok(ImportAction::Help) => {
                    out_writeln("Uso: gesh import-bash [caminho]");
                    return;
                }
                Ok(ImportAction::Path(Some(p))) => p,
                Ok(ImportAction::Path(None)) => {
                    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                    PathBuf::from(home).join(".bash_history")
                }
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
            };
            let mut engine = open_engine_or_exit();
            match engine.import_bash_history(&hist_path) {
                Ok(n) => out_writeln(&format!(
                    "Importados {n} comandos de {} ({} comandos únicos na árvore).",
                    sanitize_terminal_text(&hist_path.to_string_lossy()),
                    engine.global_command_count()
                )),
                Err(err) => {
                    eprintln!("Erro ao importar {}: {err}", sanitize_terminal_path(&hist_path));
                    std::process::exit(1);
                }
            }
        }
        Some("import-zsh") => {
            let hist_path = match parse_import_args(&args[2..], "import-zsh") {
                Ok(ImportAction::Help) => {
                    out_writeln("Uso: gesh import-zsh [caminho]");
                    return;
                }
                Ok(ImportAction::Path(Some(p))) => p,
                Ok(ImportAction::Path(None)) => {
                    if let Ok(zdotdir) = std::env::var("ZDOTDIR") {
                        if !zdotdir.is_empty() {
                            PathBuf::from(zdotdir).join(".zsh_history")
                        } else {
                            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                            PathBuf::from(home).join(".zsh_history")
                        }
                    } else {
                        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                        PathBuf::from(home).join(".zsh_history")
                    }
                }
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
            };
            let mut engine = open_engine_or_exit();
            match engine.import_zsh_history(&hist_path) {
                Ok(n) => out_writeln(&format!(
                    "Importados {n} comandos de {} ({} comandos únicos na árvore).",
                    sanitize_terminal_text(&hist_path.to_string_lossy()),
                    engine.global_command_count()
                )),
                Err(err) => {
                    eprintln!("Erro ao importar {}: {err}", sanitize_terminal_path(&hist_path));
                    std::process::exit(1);
                }
            }
        }
        Some("import-fish") => {
            let hist_path = match parse_import_args(&args[2..], "import-fish") {
                Ok(ImportAction::Help) => {
                    out_writeln("Uso: gesh import-fish [caminho]");
                    return;
                }
                Ok(ImportAction::Path(Some(p))) => p,
                Ok(ImportAction::Path(None)) => {
                    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
                        if !xdg.is_empty() {
                            PathBuf::from(xdg).join("fish").join("fish_history")
                        } else {
                            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                            PathBuf::from(home)
                                .join(".local")
                                .join("share")
                                .join("fish")
                                .join("fish_history")
                        }
                    } else {
                        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                        PathBuf::from(home)
                            .join(".local")
                            .join("share")
                            .join("fish")
                            .join("fish_history")
                    }
                }
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
            };
            let mut engine = open_engine_or_exit();
            match engine.import_fish_history(&hist_path) {
                Ok(n) => out_writeln(&format!(
                    "Importados {n} comandos de {} ({} comandos únicos na árvore).",
                    sanitize_terminal_text(&hist_path.to_string_lossy()),
                    engine.global_command_count()
                )),
                Err(err) => {
                    eprintln!("Erro ao importar {}: {err}", sanitize_terminal_path(&hist_path));
                    std::process::exit(1);
                }
            }
        }
        Some("suggest") => {
            // Subcomando útil para debug/benchmark rápido via CLI:
            // gesh suggest "<prefix>" [pwd]
            let (prefix, pwd_opt) = match parse_suggest_args(&args[2..]) {
                Ok(SuggestAction::Help) => {
                    out_writeln("Uso: gesh suggest [prefixo] [pwd]");
                    return;
                }
                Ok(SuggestAction::Query { prefix, pwd }) => (prefix, pwd),
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
            };
            let pwd = pwd_opt.unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "/".to_string())
            });
            let engine = open_engine_or_exit();
            let res = engine.suggest(&pwd, &prefix, 10);
            out_write(&format_suggest_report(&res));
        }
        Some("record") => {
            // gesh record <pwd> <exit_code> <cmd>
            let (pwd, exit_code, cmd) = match parse_record_args(&args[2..]) {
                Ok(RecordAction::Help) => {
                    out_writeln("Uso: gesh record <pwd> <exit_code> <cmd>");
                    return;
                }
                Ok(RecordAction::Run {
                    pwd,
                    exit_code,
                    cmd,
                }) => (pwd, exit_code, cmd),
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
            };
            let mut engine = open_engine_or_exit();
            if let Err(err) = engine.try_record(pwd, cmd, exit_code) {
                eprintln!("gesh record: erro ao gravar comando: {err}");
                std::process::exit(1);
            }
        }
        Some("compact") => {
            match check_no_extra_args(&args[2..], "Uso: gesh compact") {
                Ok(true) => {
                    out_writeln("Uso: gesh compact");
                    return;
                }
                Ok(false) => {}
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(err.exit_code());
                }
            }
            let mut engine = open_engine_or_exit();
            match engine.compact() {
                Ok(()) => out_writeln(&format!(
                    "Snapshot compactado com sucesso ({} comandos únicos na árvore).",
                    engine.global_command_count()
                )),
                Err(err) => {
                    eprintln!("gesh: erro ao compactar snapshot: {err}");
                    std::process::exit(1);
                }
            }
        }
        Some("forget") => {
            if let Err(err) = run_forget_cli(&args[2..]) {
                eprintln!("gesh forget: {err}");
                std::process::exit(err.exit_code());
            }
        }
        Some("gc") => {
            if let Err(err) = run_gc_cli(&args[2..]) {
                eprintln!("gesh gc: {err}");
                std::process::exit(err.exit_code());
            }
        }
        Some("path") => {
            if let Err(err) = shell_env::run_path_cli(&args[2..]) {
                eprintln!("gesh path: {err}");
                std::process::exit(err.exit_code());
            }
        }
        Some("env") => {
            if let Err(err) = shell_env::run_env_cli(&args[2..]) {
                eprintln!("gesh env: {err}");
                std::process::exit(err.exit_code());
            }
        }
        Some("--help" | "-h" | "help") => {
            out_writeln(
                "gesh — Editor de linha + motor de sugestões em árvore para Bash\n\n\
                 USO:\n  \
                   gesh                                       Inicia sessão Bash com sugestões em árvore\n  \
                   gesh config init [--force]                 Cria config.toml padrão comentado\n  \
                   gesh stats                                 Exibe estatísticas de comandos, dirs e WAL/snapshot\n  \
                   gesh import-bash [caminho]                 Importa ~/.bash_history como seed inicial\n  \
                   gesh import-zsh [caminho]                  Importa ~/.zsh_history (estendido ou simples)\n  \
                   gesh import-fish [caminho]                 Importa fish_history para o banco\n  \
                   gesh compact                               Compacta o histórico em snapshot binário\n  \
                   gesh forget [--exact] [--dry-run] <padrão> Remove entradas do histórico e atualiza snapshot\n  \
                   gesh gc [--days N] [--max-entries N] [-n]  Poda eventos antigos/excedentes do histórico\n  \
                   gesh suggest <prefixo> [pwd]               Testa sugestões para um prefixo e diretório\n  \
                   gesh path <subcomando>                     Gerenciador de $PATH (add, rm, list, export)\n  \
                   gesh env <subcomando>                      Gerenciador de .env/segredos (load, save, use, rm, profiles, status)\n  \
                   gesh init [bash]                           Imprime script de integração Bash (OSC 7/133/1337, gesh_add_path, gesh_env)",
            );
        }
        Some(other) => {
            eprintln!("Subcomando desconhecido: {other}. Use `gesh --help`.");
            std::process::exit(2);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InitAction {
    Bash,
    Help,
}

fn parse_init_args(args: &[String]) -> Result<InitAction, CliError> {
    match args {
        [] => Ok(InitAction::Bash),
        [arg] if arg == "bash" => Ok(InitAction::Bash),
        [arg] if arg == "--help" || arg == "-h" => Ok(InitAction::Help),
        [other] => Err(CliError::Usage(format!(
            "gesh: shell '{other}' não suportado (apenas bash)."
        ))),
        _ => Err(CliError::Usage("Uso: gesh init [bash]".to_string())),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ConfigAction {
    Help,
    Init { force: bool },
}

fn parse_config_args(args: &[String]) -> Result<ConfigAction, CliError> {
    match args.first().map(String::as_str) {
        Some("init") => {
            let mut force = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--force" | "-f" => force = true,
                    "--help" | "-h" => return Ok(ConfigAction::Help),
                    other if other.starts_with('-') => {
                        return Err(CliError::Usage(format!(
                            "Flag desconhecida em `config init`: {other}"
                        )));
                    }
                    other => {
                        return Err(CliError::Usage(format!(
                            "Argumento inesperado em `config init`: {other}"
                        )));
                    }
                }
            }
            Ok(ConfigAction::Init { force })
        }
        Some("--help" | "-h" | "help") => Ok(ConfigAction::Help),
        _ => Err(CliError::Usage("Uso: gesh config init [--force]".to_string())),
    }
}

fn init_config_at(path: &Path, force: bool) -> Result<(), CliError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        shell_env::ensure_private_dir_checked(parent).map_err(|err| {
            CliError::Runtime(format!(
                "gesh: erro ao preparar diretório {}: {err}",
                sanitize_terminal_path(parent)
            ))
        })?;
    }

    let content = EngineConfig::default_toml_template().as_bytes();
    if force {
        return shell_env::atomic_write_bytes(path, content, Some(0o600)).map_err(|err| {
            CliError::Runtime(format!(
                "gesh: erro ao gravar {}: {err}",
                sanitize_terminal_path(path)
            ))
        });
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(CliError::Runtime(format!(
                "gesh: configuração já existe em {} (use --force para sobrescrever).",
                sanitize_terminal_path(path)
            )));
        }
        Err(err) => {
            return Err(CliError::Runtime(format!(
                "gesh: erro ao gravar {}: {err}",
                sanitize_terminal_path(path)
            )));
        }
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(CliError::Runtime(format!(
                "gesh: erro ao aplicar permissão 0600 em {}: {err}",
                sanitize_terminal_path(path)
            )));
        }
    }

    if let Err(err) = file.write_all(content).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(CliError::Runtime(format!(
            "gesh: erro ao gravar {}: {err}",
            sanitize_terminal_path(path)
        )));
    }
    Ok(())
}

fn check_no_extra_args(args: &[String], usage: &str) -> Result<bool, CliError> {
    if args.is_empty() {
        return Ok(false);
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
        return Ok(true);
    }
    Err(CliError::Usage(usage.to_string()))
}

#[derive(Debug, PartialEq, Eq)]
enum ImportAction {
    Help,
    Path(Option<PathBuf>),
}

fn parse_import_args(args: &[String], subcmd: &str) -> Result<ImportAction, CliError> {
    let mut path: Option<PathBuf> = None;
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && (arg == "--help" || arg == "-h") {
            return Ok(ImportAction::Help);
        }
        if !end_of_flags && arg.starts_with('-') {
            return Err(CliError::Usage(format!(
                "Flag desconhecida em `{subcmd}`: {arg}"
            )));
        }
        if path.is_none() {
            path = Some(PathBuf::from(arg));
        } else {
            return Err(CliError::Usage(format!(
                "Uso: gesh {subcmd} [caminho]"
            )));
        }
    }
    Ok(ImportAction::Path(path))
}

#[derive(Debug, PartialEq, Eq)]
enum SuggestAction {
    Help,
    Query { prefix: String, pwd: Option<String> },
}

fn parse_suggest_args(args: &[String]) -> Result<SuggestAction, CliError> {
    let mut rest = args;
    if let Some(first) = args.first() {
        if first == "--help" || first == "-h" {
            return Ok(SuggestAction::Help);
        }
        if first == "--" {
            rest = &args[1..];
        }
    }
    if rest.len() > 2 {
        return Err(CliError::Usage(
            "Uso: gesh suggest <prefixo> [pwd]".to_string(),
        ));
    }
    let prefix = rest.first().cloned().unwrap_or_default();
    let pwd = rest.get(1).cloned();
    Ok(SuggestAction::Query { prefix, pwd })
}

#[derive(Debug, PartialEq, Eq)]
enum RecordAction<'a> {
    Help,
    Run {
        pwd: &'a str,
        exit_code: i32,
        cmd: &'a str,
    },
}

fn parse_record_args(args: &[String]) -> Result<RecordAction<'_>, CliError> {
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
        return Ok(RecordAction::Help);
    }
    if args.len() != 3 {
        return Err(CliError::Usage(
            "Uso: gesh record <pwd> <exit_code> <cmd>".to_string(),
        ));
    }
    let exit_code: i32 = args[1].parse().map_err(|_| {
        CliError::Usage(format!(
            "gesh record: código de saída inválido '{}'.",
            args[1]
        ))
    })?;
    Ok(RecordAction::Run {
        pwd: args[0].as_str(),
        exit_code,
        cmd: args[2].as_str(),
    })
}

fn format_stats_report(stats: &EngineStats) -> String {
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
            let _ = writeln!(out, "  Snapshot (bin)  : não gerado (execute `gesh compact`)");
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

fn format_suggest_report(res: &[Suggestion]) -> String {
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

fn format_forget_report(report: &ForgetReport, dry_run: bool) -> String {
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

fn format_bytes(bytes: u64) -> String {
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

#[derive(Debug, PartialEq, Eq)]
enum ForgetAction {
    Help,
    Run {
        pattern: String,
        exact: bool,
        dry_run: bool,
    },
}

fn parse_forget_args(args: &[String]) -> Result<ForgetAction, String> {
    let mut exact = false;
    let mut dry_run = false;
    let mut pattern: Option<String> = None;
    let mut end_of_flags = false;

    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && (arg == "-h" || arg == "--help") {
            return Ok(ForgetAction::Help);
        }
        if !end_of_flags && arg.starts_with('-') {
            match arg.as_str() {
                "--exact" => exact = true,
                "--dry-run" | "-n" => dry_run = true,
                other => return Err(format!("Flag desconhecida: {other}")),
            }
            continue;
        }
        if pattern.is_none() {
            pattern = Some(arg.clone());
        } else {
            return Err(
                "Uso: gesh forget [--exact] [--dry-run|-n] <padrão> (informe apenas um padrão)."
                    .to_string(),
            );
        }
    }

    match pattern {
        Some(p) if !p.is_empty() => Ok(ForgetAction::Run {
            pattern: p,
            exact,
            dry_run,
        }),
        _ => Err("Uso: gesh forget [--exact] [--dry-run|-n] <padrão>".to_string()),
    }
}

fn print_forget_help() {
    out_writeln(
        "Uso: gesh forget [--exact] [--dry-run|-n] [--] <padrão>\n\n\
         Remove do histórico (events.jsonl e snapshot.bin) comandos que casam com <padrão>.\n\n\
         Opções:\n  \
           --exact         Exige correspondência exata (padrão: substring sem distinguir maiúsculas)\n  \
           -n, --dry-run   Simula e mostra quantos eventos seriam removidos sem alterar o disco\n  \
           -h, --help      Exibe esta ajuda",
    );
}

fn run_forget_cli(args: &[String]) -> Result<(), CliError> {
    let (pattern, exact, dry_run) = match parse_forget_args(args).map_err(CliError::Usage)? {
        ForgetAction::Help => {
            print_forget_help();
            return Ok(());
        }
        ForgetAction::Run {
            pattern,
            exact,
            dry_run,
        } => (pattern, exact, dry_run),
    };

    let mut engine = Engine::open_default()
        .map_err(|err| CliError::Runtime(format!("erro ao abrir banco de histórico: {err}")))?;
    let report = engine
        .forget_matching(&pattern, exact, dry_run)
        .map_err(|err| CliError::Runtime(format!("erro ao executar forget: {err}")))?;

    out_write(&format_forget_report(&report, dry_run));
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum GcAction {
    Help,
    Run {
        max_age_days: Option<u64>,
        max_entries: Option<usize>,
        dry_run: bool,
    },
}

fn parse_gc_args(args: &[String]) -> Result<GcAction, String> {
    let mut max_age_days: Option<u64> = None;
    let mut max_entries: Option<usize> = None;
    let mut dry_run = false;
    let mut i = 0usize;

    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => return Ok(GcAction::Help),
            "-n" | "--dry-run" => dry_run = true,
            "--days" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("Faltou número de dias após `--days`.".to_string());
                };
                let parsed: u64 = val
                    .parse()
                    .map_err(|_| format!("Valor inválido para `--days`: '{val}'"))?;
                max_age_days = Some(parsed);
            }
            "--max-entries" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("Faltou limite após `--max-entries`.".to_string());
                };
                let parsed: usize = val
                    .parse()
                    .map_err(|_| format!("Valor inválido para `--max-entries`: '{val}'"))?;
                max_entries = Some(parsed);
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--days=") {
                    let parsed: u64 = val
                        .parse()
                        .map_err(|_| format!("Valor inválido para `--days`: '{val}'"))?;
                    max_age_days = Some(parsed);
                } else if let Some(val) = arg.strip_prefix("--max-entries=") {
                    let parsed: usize = val
                        .parse()
                        .map_err(|_| format!("Valor inválido para `--max-entries`: '{val}'"))?;
                    max_entries = Some(parsed);
                } else {
                    return Err(format!("Argumento desconhecido em `gc`: {arg}"));
                }
            }
        }
        i += 1;
    }

    if max_age_days.is_none() && max_entries.is_none() {
        return Err(
            "Informe pelo menos `--days <N>` ou `--max-entries <N>`. Use `gesh gc --help`."
                .to_string(),
        );
    }

    Ok(GcAction::Run {
        max_age_days,
        max_entries,
        dry_run,
    })
}

fn print_gc_help() {
    out_writeln(
        "Uso: gesh gc [--days <N>] [--max-entries <N>] [--dry-run|-n]\n\n\
         Poda eventos antigos ou excedentes do histórico (events.jsonl) e recompacta snapshot.bin v3.\n\n\
         Opções:\n  \
           --days <N>         Remove eventos mais antigos que N dias\n  \
           --max-entries <N>  Mantém no máximo os N eventos mais recentes\n  \
           -n, --dry-run      Simula a poda sem modificar arquivos em disco\n  \
           -h, --help         Exibe esta ajuda",
    );
}

fn run_gc_cli(args: &[String]) -> Result<(), CliError> {
    let (max_age_days, max_entries, dry_run) = match parse_gc_args(args).map_err(CliError::Usage)? {
        GcAction::Help => {
            print_gc_help();
            return Ok(());
        }
        GcAction::Run {
            max_age_days,
            max_entries,
            dry_run,
        } => (max_age_days, max_entries, dry_run),
    };

    let mut engine = Engine::open_default()
        .map_err(|err| CliError::Runtime(format!("erro ao abrir banco de histórico: {err}")))?;
    let report = engine
        .gc(max_age_days, max_entries, dry_run)
        .map_err(|err| CliError::Runtime(format!("erro ao executar gc: {err}")))?;

    let mut out = String::new();
    if dry_run {
        let _ = writeln!(out, "gesh gc [dry-run] — Simulação de poda do histórico");
    } else {
        let _ = writeln!(out, "gesh gc — Histórico podado e snapshot.bin v3 atualizado");
    }
    let _ = writeln!(out, "  Eventos antes    : {}", report.before_events);
    let _ = writeln!(out, "  Eventos depois   : {}", report.after_events);
    let _ = writeln!(out, "  Eventos removidos: {}", report.removed_events);
    let _ = writeln!(out, "  WAL antes        : {}", format_bytes(report.before_bytes));
    let _ = writeln!(out, "  WAL depois       : {}", format_bytes(report.after_bytes));
    if dry_run {
        let _ = writeln!(
            out,
            "(Nenhuma alteração foi gravada em disco; execute sem --dry-run para aplicar.)"
        );
    }
    out_write(&out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gesh_engine::SuggestionSource;
    use tempfile::TempDir;

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_forget_args_variants() {
        assert_eq!(parse_forget_args(&svec(&["--help"])), Ok(ForgetAction::Help));
        assert_eq!(
            parse_forget_args(&svec(&["--exact", "-n", "secret_cmd"])),
            Ok(ForgetAction::Run {
                pattern: "secret_cmd".to_string(),
                exact: true,
                dry_run: true,
            })
        );
        assert_eq!(
            parse_forget_args(&svec(&["--", "--token=abc"])),
            Ok(ForgetAction::Run {
                pattern: "--token=abc".to_string(),
                exact: false,
                dry_run: false,
            })
        );
        assert!(parse_forget_args(&[]).is_err());
        assert!(parse_forget_args(&svec(&["--bogus", "pat"])).is_err());
    }

    #[test]
    fn parse_gc_args_variants() {
        assert_eq!(parse_gc_args(&svec(&["-h"])), Ok(GcAction::Help));
        assert_eq!(
            parse_gc_args(&svec(&["--days", "30", "--max-entries=5000", "--dry-run"])),
            Ok(GcAction::Run {
                max_age_days: Some(30),
                max_entries: Some(5000),
                dry_run: true,
            })
        );
        assert!(parse_gc_args(&[]).is_err());
        assert!(parse_gc_args(&svec(&["-n"])).is_err());
        assert!(parse_gc_args(&svec(&["--days", "abc"])).is_err());
    }

    #[test]
    fn cli_usage_parsers_return_exit_2_on_syntax_errors() {
        assert_eq!(parse_init_args(&[]), Ok(InitAction::Bash));
        assert_eq!(parse_init_args(&svec(&["bash"])), Ok(InitAction::Bash));
        assert_eq!(parse_init_args(&svec(&["--help"])), Ok(InitAction::Help));
        assert_eq!(
            parse_init_args(&svec(&["zsh"])).unwrap_err().exit_code(),
            2
        );

        assert_eq!(
            parse_config_args(&svec(&["init"])),
            Ok(ConfigAction::Init { force: false })
        );
        assert_eq!(
            parse_config_args(&svec(&["init", "--force"])),
            Ok(ConfigAction::Init { force: true })
        );
        assert_eq!(parse_config_args(&[]).unwrap_err().exit_code(), 2);
        assert_eq!(
            parse_config_args(&svec(&["init", "--bogus"]))
                .unwrap_err()
                .exit_code(),
            2
        );

        assert_eq!(
            parse_record_args(&svec(&["/tmp", "-1", "false"])),
            Ok(RecordAction::Run {
                pwd: "/tmp",
                exit_code: -1,
                cmd: "false",
            })
        );
        assert_eq!(
            parse_record_args(&svec(&["/tmp", "not_int", "echo"]))
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            parse_record_args(&svec(&["/tmp", "0"])).unwrap_err().exit_code(),
            2
        );
    }

    #[test]
    fn init_config_at_is_atomic_0600_and_rejects_symlink_parent() {
        let tmp = TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("gesh_cfg");
        let cfg_path = cfg_dir.join("config.toml");

        init_config_at(&cfg_path, false).unwrap();
        assert!(cfg_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let dir_mode = std::fs::symlink_metadata(&cfg_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::symlink_metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);

            let err = init_config_at(&cfg_path, false).unwrap_err();
            assert_eq!(err.exit_code(), 1);
            assert!(err.to_string().contains("--force"));

            std::fs::write(&cfg_path, "custom = true\n").unwrap();
            init_config_at(&cfg_path, true).unwrap();
            let file_mode_after =
                std::fs::symlink_metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode_after, 0o600);

            let real_dir = tmp.path().join("real");
            std::fs::create_dir_all(&real_dir).unwrap();
            let link_dir = tmp.path().join("link");
            symlink(&real_dir, &link_dir).unwrap();
            assert!(init_config_at(&link_dir.join("config.toml"), false).is_err());
        }
    }

    #[test]
    fn report_formatters_sanitize_ansi_and_control_chars() {
        let stats = EngineStats {
            unique_commands: 1,
            total_directories: 1,
            top_directories: vec![("/tmp/evil\x1b[31m\x07\u{009b}\ndir".to_string(), 5)],
            top_commands: vec![("echo \x1b]52;c;YQ==\x07ok".to_string(), 3)],
            wal_bytes: 100,
            snapshot_bytes: None,
        };
        let stats_txt = format_stats_report(&stats);
        for line in stats_txt.lines() {
            assert!(!line.chars().any(char::is_control), "stats line: {line:?}");
        }

        let suggestions = vec![Suggestion {
            command: "curl \x1b[31mhttp://example.com\x07".to_string(),
            score: 1.0,
            count: 2,
            last_used: 0,
            source: SuggestionSource::ExactDir,
        }];
        let suggest_txt = format_suggest_report(&suggestions);
        for line in suggest_txt.lines() {
            assert!(!line.chars().any(char::is_control), "suggest line: {line:?}");
        }

        let forget = ForgetReport {
            matched_events: 1,
            matched_unique_commands: 1,
            sample_commands: vec!["secret\x1b[2J\x07\u{009b}".to_string()],
        };
        let forget_txt = format_forget_report(&forget, true);
        for line in forget_txt.lines() {
            assert!(!line.chars().any(char::is_control), "forget line: {line:?}");
        }
    }
}

use crate::cli_io::{sanitize_terminal_path, CliError};
use crate::format::{format_bytes, format_forget_report};
use crate::{out_write, out_writeln, shell_env};
use gesh_engine::{config::EngineConfig, Engine};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InitAction {
    Bash,
    Help,
}

pub(crate) fn parse_init_args(args: &[String]) -> Result<InitAction, CliError> {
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
pub(crate) enum ConfigAction {
    Help,
    Init { force: bool },
}

pub(crate) fn parse_config_args(args: &[String]) -> Result<ConfigAction, CliError> {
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
        _ => Err(CliError::Usage(
            "Uso: gesh config init [--force]".to_string(),
        )),
    }
}

pub(crate) fn init_config_at(path: &Path, force: bool) -> Result<(), CliError> {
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

pub(crate) fn check_no_extra_args(args: &[String], usage: &str) -> Result<bool, CliError> {
    if args.is_empty() {
        return Ok(false);
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
        return Ok(true);
    }
    Err(CliError::Usage(usage.to_string()))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ImportAction {
    Help,
    Path(Option<PathBuf>),
}

pub(crate) fn parse_import_args(args: &[String], subcmd: &str) -> Result<ImportAction, CliError> {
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
            return Err(CliError::Usage(format!("Uso: gesh {subcmd} [caminho]")));
        }
    }
    Ok(ImportAction::Path(path))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SuggestAction {
    Help,
    Query { prefix: String, pwd: Option<String> },
}

pub(crate) fn parse_suggest_args(args: &[String]) -> Result<SuggestAction, CliError> {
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
pub(crate) enum RecordAction<'a> {
    Help,
    Run {
        pwd: &'a str,
        exit_code: i32,
        cmd: &'a str,
    },
}

pub(crate) fn parse_record_args(args: &[String]) -> Result<RecordAction<'_>, CliError> {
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ForgetAction {
    Help,
    Run {
        pattern: String,
        exact: bool,
        dry_run: bool,
    },
}

pub(crate) fn parse_forget_args(args: &[String]) -> Result<ForgetAction, String> {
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

pub(crate) fn run_forget_cli(args: &[String]) -> Result<(), CliError> {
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
pub(crate) enum GcAction {
    Help,
    Run {
        max_age_days: Option<u64>,
        max_entries: Option<usize>,
        dry_run: bool,
    },
}

pub(crate) fn parse_gc_args(args: &[String]) -> Result<GcAction, String> {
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
         Poda eventos antigos ou excedentes do histórico (events.jsonl) e recompacta snapshot.bin v4.\n\n\
         Opções:\n  \
           --days <N>         Remove eventos mais antigos que N dias\n  \
           --max-entries <N>  Mantém no máximo os N eventos mais recentes\n  \
           -n, --dry-run      Simula a poda sem modificar arquivos em disco\n  \
           -h, --help         Exibe esta ajuda",
    );
}

pub(crate) fn run_gc_cli(args: &[String]) -> Result<(), CliError> {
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
        let _ = writeln!(
            out,
            "gesh gc — Histórico podado e snapshot.bin v4 atualizado"
        );
    }
    let _ = writeln!(out, "  Eventos antes    : {}", report.before_events);
    let _ = writeln!(out, "  Eventos depois   : {}", report.after_events);
    let _ = writeln!(out, "  Eventos removidos: {}", report.removed_events);
    let _ = writeln!(
        out,
        "  WAL antes        : {}",
        format_bytes(report.before_bytes)
    );
    let _ = writeln!(
        out,
        "  WAL depois       : {}",
        format_bytes(report.after_bytes)
    );
    if dry_run {
        let _ = writeln!(
            out,
            "(Nenhuma alteração foi gravada em disco; execute sem --dry-run para aplicar.)"
        );
    }
    out_write(&out);
    Ok(())
}

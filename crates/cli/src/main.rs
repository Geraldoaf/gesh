#![forbid(unsafe_code)]

mod cli_args;
mod cli_io;
mod completion;
mod correct;
mod editor;
mod flag_completion;
mod format;
mod highlight;
mod pager;
mod pty;
mod search_ui;
mod shell_env;

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;

use cli_args::{
    check_no_extra_args, init_config_at, parse_config_args, parse_import_args, parse_init_args,
    parse_record_args, parse_suggest_args, run_forget_cli, run_gc_cli, ConfigAction, ImportAction,
    InitAction, RecordAction, SuggestAction,
};
use cli_io::{sanitize_terminal_path, sanitize_terminal_text, write_stdout, writeln_stdout};
use format::{format_stats_report, format_suggest_report};
use gesh_engine::Engine;
use std::path::PathBuf;

pub(crate) const INIT_BASH: &str = include_str!("../../../shell/init.bash");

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
                    eprintln!(
                        "Erro ao importar {}: {err}",
                        sanitize_terminal_path(&hist_path)
                    );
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
                    eprintln!(
                        "Erro ao importar {}: {err}",
                        sanitize_terminal_path(&hist_path)
                    );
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
                    eprintln!(
                        "Erro ao importar {}: {err}",
                        sanitize_terminal_path(&hist_path)
                    );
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

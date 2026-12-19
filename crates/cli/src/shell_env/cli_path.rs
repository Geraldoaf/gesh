use super::paths::{
    apply_path_add, apply_path_rm, format_path_list, format_path_shell_commands, load_path_store,
    merge_paths, resolve_dir_path, resolve_rm_candidates, save_path_store, AddPathOptions,
    PathStore, RmPathOptions,
};
use super::{current_path_entries, current_pwd, default_paths_toml_path, home_dir};
use crate::cli_io::{
    check_no_extra_flags_or_args, format_sanitized_list, write_stdout_cli, CliError,
};
use std::path::Path;

/// Ponto de entrada CLI para `gesh path ...`.
pub fn run_path_cli(args: &[String]) -> Result<(), CliError> {
    let store_path = default_paths_toml_path();
    let session_entries = current_path_entries();
    let pwd = current_pwd();
    let home = home_dir();
    let rest = args.get(1..).unwrap_or(&[]);

    match args.first().map(String::as_str) {
        Some("add") => cmd_add(rest, &store_path, &session_entries, &pwd, &home),
        Some("rm" | "remove") => cmd_rm(rest, &store_path, &session_entries, &pwd, &home),
        Some("list") => cmd_list(rest, &store_path, &session_entries),
        Some("export") => cmd_export(rest, &store_path, &session_entries),
        Some("--help" | "-h" | "help") => {
            print_path_help();
            Ok(())
        }
        Some(other) => Err(CliError::Usage(format!(
            "Subcomando desconhecido para `path`: '{other}'. Use `gesh path --help`."
        ))),
        None => {
            print_path_help();
            Err(CliError::Usage(
                "Informe um subcomando para `gesh path` (add, rm, list, export).".to_string(),
            ))
        }
    }
}

fn cmd_add(
    args: &[String],
    store_path: &Path,
    session_entries: &[String],
    pwd: &str,
    home: &str,
) -> Result<(), CliError> {
    let mut opts = AddPathOptions::default();
    let mut dirs = Vec::new();
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
        } else if !end_of_flags && arg.starts_with("--") {
            match arg.as_str() {
                "--append" => opts.append = true,
                "--move" => opts.move_existing = true,
                "--session" => opts.session_only = true,
                "--force" => opts.force = true,
                "--dry-run" => opts.dry_run = true,
                "--shell" => opts.shell = true,
                "--help" => {
                    print_path_help();
                    return Ok(());
                }
                other => {
                    return Err(CliError::Usage(format!(
                        "Flag desconhecida em `path add`: {other}"
                    )));
                }
            }
        } else if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
            for ch in arg[1..].chars() {
                match ch {
                    'a' => opts.append = true,
                    'm' => opts.move_existing = true,
                    's' => opts.session_only = true,
                    'f' => opts.force = true,
                    'n' => opts.dry_run = true,
                    'h' => {
                        print_path_help();
                        return Ok(());
                    }
                    other => {
                        return Err(CliError::Usage(format!(
                            "Flag desconhecida em `path add`: -{other}"
                        )));
                    }
                }
            }
        } else {
            dirs.push(arg.clone());
        }
    }

    if dirs.is_empty() {
        return Err(CliError::Usage(
            "Uso: gesh path add [-a|--append] [-m|--move] [-s|--session] [-f|--force] [-n|--dry-run] [--shell] <dir...>"
                .to_string(),
        ));
    }

    let mut resolved = Vec::with_capacity(dirs.len());
    for raw in &dirs {
        resolved.push(resolve_dir_path(raw, pwd, home, opts.force).map_err(CliError::Runtime)?);
    }

    let mut store = if opts.session_only {
        PathStore::default()
    } else {
        load_path_store(store_path).map_err(CliError::Runtime)?
    };

    let report = apply_path_add(&mut store, session_entries, &resolved, opts);

    if opts.dry_run {
        let target_desc = if opts.session_only {
            "apenas sessão"
        } else {
            "sessão + paths.toml"
        };
        let pos_desc = if opts.append { "append" } else { "prepend" };
        eprintln!(
            "[dry-run] ({target_desc}, {pos_desc}) adicionados=[{}], movidos=[{}], ignorados=[{}]",
            format_sanitized_list(&report.added, ", "),
            format_sanitized_list(&report.moved, ", "),
            format_sanitized_list(&report.skipped_existing, ", ")
        );
        eprintln!(
            "[dry-run] PATH resultante: {}",
            format_sanitized_list(&report.new_path_entries, ":")
        );
        return Ok(());
    }

    if !opts.session_only && report.store_changed {
        save_path_store(store_path, &store).map_err(CliError::Runtime)?;
    }

    if !report.skipped_existing.is_empty() {
        eprintln!(
            "gesh path: já presente no PATH (use -m/--move para reposicionar): {}",
            format_sanitized_list(&report.skipped_existing, ", ")
        );
    }
    if !report.added.is_empty() || !report.moved.is_empty() {
        let mut parts = Vec::new();
        if !report.added.is_empty() {
            parts.push(format!(
                "adicionado: {}",
                format_sanitized_list(&report.added, ", ")
            ));
        }
        if !report.moved.is_empty() {
            parts.push(format!(
                "reposicionado: {}",
                format_sanitized_list(&report.moved, ", ")
            ));
        }
        let scope = if opts.session_only {
            "sessão"
        } else {
            "persistido"
        };
        eprintln!("gesh path ({scope}): {}", parts.join("; "));
    }

    if opts.shell && report.path_changed {
        write_stdout_cli(&format_path_shell_commands(&report.new_path_entries))?;
    } else if !opts.shell && report.path_changed {
        eprintln!(
            "Dica: no Bash interativo use `gesh_add_path` / `add_path` para atualizar o $PATH da sessão atual."
        );
    }
    Ok(())
}

fn cmd_rm(
    args: &[String],
    store_path: &Path,
    session_entries: &[String],
    pwd: &str,
    home: &str,
) -> Result<(), CliError> {
    let mut opts = RmPathOptions::default();
    let mut dirs = Vec::new();
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
        } else if !end_of_flags && arg.starts_with("--") {
            match arg.as_str() {
                "--dry-run" => opts.dry_run = true,
                "--shell" => opts.shell = true,
                "--help" => {
                    print_path_help();
                    return Ok(());
                }
                other => {
                    return Err(CliError::Usage(format!(
                        "Flag desconhecida em `path rm`: {other}"
                    )));
                }
            }
        } else if !end_of_flags && arg.starts_with('-') && arg.len() > 1 {
            for ch in arg[1..].chars() {
                match ch {
                    'n' => opts.dry_run = true,
                    'h' => {
                        print_path_help();
                        return Ok(());
                    }
                    other => {
                        return Err(CliError::Usage(format!(
                            "Flag desconhecida em `path rm`: -{other}"
                        )));
                    }
                }
            }
        } else {
            dirs.push(arg.clone());
        }
    }

    if dirs.is_empty() {
        return Err(CliError::Usage(
            "Uso: gesh path rm|remove [--shell] <dir...>".to_string(),
        ));
    }

    let mut candidate_groups = Vec::with_capacity(dirs.len());
    for raw in &dirs {
        candidate_groups.push(resolve_rm_candidates(raw, pwd, home).map_err(CliError::Runtime)?);
    }

    let mut store = load_path_store(store_path).map_err(CliError::Runtime)?;
    let report = apply_path_rm(&mut store, session_entries, &candidate_groups);

    if opts.dry_run {
        eprintln!(
            "[dry-run] removidos=[{}]",
            format_sanitized_list(&report.removed, ", ")
        );
        eprintln!(
            "[dry-run] PATH resultante: {}",
            format_sanitized_list(&report.new_path_entries, ":")
        );
        return Ok(());
    }

    if report.store_changed {
        save_path_store(store_path, &store).map_err(CliError::Runtime)?;
    }

    if report.removed.is_empty() {
        eprintln!("gesh path: nenhuma entrada correspondente encontrada para remoção.");
    } else {
        eprintln!(
            "gesh path: removido: {}",
            format_sanitized_list(&report.removed, ", ")
        );
    }

    if opts.shell && report.path_changed {
        write_stdout_cli(&format_path_shell_commands(&report.new_path_entries))?;
    }
    Ok(())
}

fn cmd_list(
    args: &[String],
    store_path: &Path,
    session_entries: &[String],
) -> Result<(), CliError> {
    if check_no_extra_flags_or_args(args, "path list", print_path_help)? {
        return Ok(());
    }
    let store = match load_path_store(store_path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Aviso: {err}");
            PathStore::default()
        }
    };
    write_stdout_cli(&format_path_list(&store, session_entries))
}

fn cmd_export(
    args: &[String],
    store_path: &Path,
    session_entries: &[String],
) -> Result<(), CliError> {
    if check_no_extra_flags_or_args(args, "path export", print_path_help)? {
        return Ok(());
    }
    let store = load_path_store(store_path).map_err(CliError::Runtime)?;
    let merged = merge_paths(&store, session_entries);
    write_stdout_cli(&format_path_shell_commands(&merged))
}

fn print_path_help() {
    eprintln!(
        "Uso: gesh path <subcomando> [opções]\n\n\
         SUBCOMANDOS:\n  \
           add [-a|--append] [-m|--move] [-s|--session] [-f|--force] [-n|--dry-run] [--shell] <dir...>\n  \
           rm|remove [-n|--dry-run] [--shell] <dir...>\n  \
           list\n  \
           export"
    );
}

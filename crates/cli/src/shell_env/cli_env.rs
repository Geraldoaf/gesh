use super::default_envs_dir;
use super::dotenv::{parse_dotenv, parse_nul_pairs, upsert_kv, validate_profile_name};
use super::profile_store::{
    list_env_profiles, load_env_profile, remove_env_profile, save_env_profile,
};
use super::secret_mask::{format_env_shell_commands, format_env_status};
use crate::cli_io::{
    check_no_extra_flags_or_args, format_sanitized_list, sanitize_terminal_path, CliError, Out,
};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

/// Ponto de entrada CLI para `gesh env ...`.
pub fn run_env_cli(args: &[String]) -> Result<(), CliError> {
    let envs_dir = default_envs_dir();
    let mut out = Out(None);
    run_env_cli_with(args, &envs_dir, None, &mut out)
}

pub(super) fn run_env_cli_with(
    args: &[String],
    envs_dir: &Path,
    stdin_override: Option<&[u8]>,
    out: &mut Out<'_>,
) -> Result<(), CliError> {
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        Some("load") => cmd_load(rest, out),
        Some("parse-stdin") => cmd_parse_stdin(rest, envs_dir, stdin_override, out),
        Some("save") => cmd_save(rest, envs_dir, stdin_override, out),
        Some("use") => cmd_use(rest, envs_dir, out),
        Some("rm") => cmd_rm(rest, envs_dir, out),
        Some("profiles") => cmd_profiles(rest, envs_dir, out),
        Some("status") => cmd_status(rest, stdin_override, out),
        Some("--help" | "-h" | "help") => {
            print_env_help();
            Ok(())
        }
        Some(other) => Err(CliError::Usage(format!(
            "Subcomando desconhecido para `env`: '{other}'. Use `gesh env --help`."
        ))),
        None => {
            print_env_help();
            Err(CliError::Usage(
                "Informe um subcomando para `gesh env`.".to_string(),
            ))
        }
    }
}

fn read_stdin_bytes(stdin_override: Option<&[u8]>, context: &str) -> Result<Vec<u8>, CliError> {
    if let Some(bytes) = stdin_override {
        return Ok(bytes.to_vec());
    }
    let mut buf = Vec::new();
    io::stdin()
        .read_to_end(&mut buf)
        .map_err(|err| CliError::Runtime(format!("Erro ao ler {context}: {err}")))?;
    Ok(buf)
}

fn read_dotenv_file(path: &str) -> Result<Vec<(String, String)>, CliError> {
    let safe_path = sanitize_terminal_path(Path::new(path));
    let raw = fs::read_to_string(path)
        .map_err(|err| CliError::Runtime(format!("Erro ao ler '{safe_path}': {err}")))?;
    parse_dotenv(&raw).map_err(|err| CliError::Runtime(format!("Erro em '{safe_path}': {err}")))
}

fn parse_single_profile_arg(
    args: &[String],
    cmd_name: &str,
    usage: &str,
    allow_shell: bool,
) -> Result<Option<(String, bool)>, CliError> {
    let mut shell = false;
    let mut profile: Option<String> = None;
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && allow_shell && arg == "--shell" {
            shell = true;
        } else if !end_of_flags && (arg == "--help" || arg == "-h") {
            print_env_help();
            return Ok(None);
        } else if !end_of_flags && arg.starts_with('-') {
            return Err(CliError::Usage(format!(
                "Flag desconhecida em `{cmd_name}`: {arg}"
            )));
        } else if profile.is_none() {
            profile = Some(arg.clone());
        } else {
            return Err(CliError::Usage(format!(
                "Argumento extra inesperado em `{cmd_name}`: {arg}"
            )));
        }
    }
    let Some(profile) = profile else {
        return Err(CliError::Usage(usage.to_string()));
    };
    validate_profile_name(&profile).map_err(CliError::Usage)?;
    Ok(Some((profile, shell)))
}

fn cmd_load(args: &[String], out: &mut Out<'_>) -> Result<(), CliError> {
    let mut shell = false;
    let mut files = Vec::new();
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
        } else if !end_of_flags && arg == "--shell" {
            shell = true;
        } else if !end_of_flags && (arg == "--help" || arg == "-h") {
            print_env_help();
            return Ok(());
        } else if !end_of_flags && arg.starts_with('-') {
            return Err(CliError::Usage(format!(
                "Flag desconhecida em `env load`: {arg}"
            )));
        } else {
            files.push(arg.clone());
        }
    }
    if files.is_empty() {
        files.push(".env".to_string());
    }

    let mut merged: Vec<(String, String)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for file in &files {
        for (k, v) in read_dotenv_file(file)? {
            upsert_kv(&mut merged, &mut index, k, v);
        }
    }

    if shell {
        let cmds = format_env_shell_commands(&merged).map_err(CliError::Runtime)?;
        out.write_str(&cmds)?;
        eprintln!(
            "gesh env: {} variável(is) carregada(s) de {}.",
            merged.len(),
            format_sanitized_list(&files, ", ")
        );
    } else {
        out.writeln_str(&format!(
            "gesh env: {} variável(is) lida(s) de {}:",
            merged.len(),
            format_sanitized_list(&files, ", ")
        ))?;
        out.write_str(&format_env_status(&merged, false))?;
    }
    Ok(())
}

fn cmd_parse_stdin(
    args: &[String],
    envs_dir: &Path,
    stdin_override: Option<&[u8]>,
    out: &mut Out<'_>,
) -> Result<(), CliError> {
    let mut shell = false;
    let mut save_profile: Option<String> = None;
    let mut end_of_flags = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            i += 1;
            continue;
        }
        if !end_of_flags {
            if arg == "--shell" {
                shell = true;
            } else if arg == "--save" {
                i += 1;
                let Some(prof) = args.get(i) else {
                    return Err(CliError::Usage(
                        "Faltou nome do perfil após `--save`.".to_string(),
                    ));
                };
                save_profile = Some(prof.clone());
            } else if let Some(prof) = arg.strip_prefix("--save=") {
                save_profile = Some(prof.to_string());
            } else if arg == "--help" || arg == "-h" {
                print_env_help();
                return Ok(());
            } else if arg.starts_with('-') {
                return Err(CliError::Usage(format!(
                    "Flag desconhecida em `env parse-stdin`: {arg}"
                )));
            } else {
                return Err(CliError::Usage(format!(
                    "Argumento inesperado em `env parse-stdin`: {arg}"
                )));
            }
        } else {
            return Err(CliError::Usage(format!(
                "Argumento inesperado em `env parse-stdin`: {arg}"
            )));
        }
        i += 1;
    }

    if let Some(ref prof) = save_profile {
        validate_profile_name(prof).map_err(CliError::Usage)?;
    }

    let raw_bytes = read_stdin_bytes(stdin_override, "entrada padrão")?;
    let raw = String::from_utf8(raw_bytes)
        .map_err(|err| CliError::Runtime(format!("Entrada padrão UTF-8 inválida: {err}")))?;
    let entries = parse_dotenv(&raw).map_err(CliError::Runtime)?;

    if let Some(ref prof) = save_profile {
        let path = save_env_profile(envs_dir, prof, &entries, true).map_err(CliError::Runtime)?;
        eprintln!(
            "gesh env: perfil '{prof}' atualizado em {} (0600).",
            sanitize_terminal_path(&path)
        );
    }

    if shell {
        let cmds = format_env_shell_commands(&entries).map_err(CliError::Runtime)?;
        out.write_str(&cmds)?;
        eprintln!(
            "gesh env: {} variável(is) aplicada(s) da entrada padrão.",
            entries.len()
        );
    } else {
        out.writeln_str(&format!(
            "gesh env: {} variável(is) analisada(s):",
            entries.len()
        ))?;
        out.write_str(&format_env_status(&entries, false))?;
    }
    Ok(())
}

fn cmd_save(
    args: &[String],
    envs_dir: &Path,
    stdin_override: Option<&[u8]>,
    out: &mut Out<'_>,
) -> Result<(), CliError> {
    let mut profile: Option<String> = None;
    let mut from_file: Option<String> = None;
    let mut from_nul = false;
    let mut merge = false;
    let mut end_of_flags = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
        } else if !end_of_flags && arg == "--from-nul" {
            from_nul = true;
        } else if !end_of_flags && arg == "--merge" {
            merge = true;
        } else if !end_of_flags && arg == "--from" {
            i += 1;
            let Some(path) = args.get(i) else {
                return Err(CliError::Usage("Faltou caminho após `--from`.".to_string()));
            };
            from_file = Some(path.clone());
        } else if !end_of_flags && arg.starts_with("--from=") {
            from_file = Some(arg["--from=".len()..].to_string());
        } else if !end_of_flags && (arg == "--help" || arg == "-h") {
            print_env_help();
            return Ok(());
        } else if !end_of_flags && arg.starts_with('-') {
            return Err(CliError::Usage(format!(
                "Flag desconhecida em `env save`: {arg}"
            )));
        } else if profile.is_none() {
            profile = Some(arg.clone());
        } else {
            return Err(CliError::Usage(format!(
                "Argumento extra inesperado em `env save`: {arg}"
            )));
        }
        i += 1;
    }

    let Some(profile) = profile else {
        return Err(CliError::Usage(
            "Uso: gesh env save <perfil> [--from <arquivo> | --from-nul]".to_string(),
        ));
    };
    validate_profile_name(&profile).map_err(CliError::Usage)?;

    if from_file.is_some() && from_nul {
        return Err(CliError::Usage(
            "Use apenas um entre `--from <arquivo>` e `--from-nul`.".to_string(),
        ));
    }

    let entries = if let Some(path) = from_file {
        read_dotenv_file(&path)?
    } else if from_nul {
        let buf = read_stdin_bytes(stdin_override, "stdin (--from-nul)")?;
        parse_nul_pairs(&buf).map_err(CliError::Runtime)?
    } else {
        return Err(CliError::Usage(
            "Informe `--from <arquivo>` ou `--from-nul` para salvar o perfil.".to_string(),
        ));
    };

    let saved_path =
        save_env_profile(envs_dir, &profile, &entries, merge).map_err(CliError::Runtime)?;
    out.writeln_str(&format!(
        "Perfil '{profile}' salvo com {} variável(is) em {} (permissões 0600).",
        entries.len(),
        sanitize_terminal_path(&saved_path)
    ))?;
    Ok(())
}

fn cmd_use(args: &[String], envs_dir: &Path, out: &mut Out<'_>) -> Result<(), CliError> {
    let Some((profile, shell)) = parse_single_profile_arg(
        args,
        "env use",
        "Uso: gesh env use [--shell] <perfil>",
        true,
    )?
    else {
        return Ok(());
    };
    let entries = load_env_profile(envs_dir, &profile).map_err(CliError::Runtime)?;
    if shell {
        let cmds = format_env_shell_commands(&entries).map_err(CliError::Runtime)?;
        out.write_str(&cmds)?;
        eprintln!(
            "gesh env: perfil '{profile}' aplicado ({} variável(is)).",
            entries.len()
        );
    } else {
        out.writeln_str(&format!(
            "Perfil '{profile}' ({} variável(is)):",
            entries.len()
        ))?;
        out.write_str(&format_env_status(&entries, false))?;
    }
    Ok(())
}

fn cmd_rm(args: &[String], envs_dir: &Path, out: &mut Out<'_>) -> Result<(), CliError> {
    let Some((profile, _)) =
        parse_single_profile_arg(args, "env rm", "Uso: gesh env rm <perfil>", false)?
    else {
        return Ok(());
    };
    let removed_path = remove_env_profile(envs_dir, &profile).map_err(CliError::Runtime)?;
    out.writeln_str(&format!(
        "Perfil '{profile}' removido ({}).",
        sanitize_terminal_path(&removed_path)
    ))?;
    Ok(())
}

fn cmd_profiles(args: &[String], envs_dir: &Path, out: &mut Out<'_>) -> Result<(), CliError> {
    if check_no_extra_flags_or_args(args, "env profiles", print_env_help)? {
        return Ok(());
    }
    let profiles = list_env_profiles(envs_dir).map_err(CliError::Runtime)?;
    if profiles.is_empty() {
        out.writeln_str(&format!(
            "Nenhum perfil salvo em {}.",
            sanitize_terminal_path(envs_dir)
        ))?;
    } else {
        for p in profiles {
            out.writeln_str(&p)?;
        }
    }
    Ok(())
}

fn cmd_status(
    args: &[String],
    stdin_override: Option<&[u8]>,
    out: &mut Out<'_>,
) -> Result<(), CliError> {
    let mut from_nul = false;
    let mut reveal = false;
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags {
            match arg.as_str() {
                "--from-nul" => from_nul = true,
                "--reveal" => reveal = true,
                "--help" | "-h" => {
                    print_env_help();
                    return Ok(());
                }
                other if other.starts_with('-') => {
                    return Err(CliError::Usage(format!(
                        "Flag desconhecida em `env status`: {other}"
                    )));
                }
                other => {
                    return Err(CliError::Usage(format!(
                        "Argumento inesperado em `env status`: {other}"
                    )));
                }
            }
        } else {
            return Err(CliError::Usage(format!(
                "Argumento inesperado em `env status`: {arg}"
            )));
        }
    }
    let entries = if from_nul {
        let buf = read_stdin_bytes(stdin_override, "stdin (--from-nul)")?;
        parse_nul_pairs(&buf).map_err(CliError::Runtime)?
    } else {
        Vec::new()
    };
    out.write_str(&format_env_status(&entries, reveal))?;
    Ok(())
}

fn print_env_help() {
    eprintln!(
        "Uso: gesh env <subcomando> [opções]\n\n\
         SUBCOMANDOS:\n  \
           load [--shell] [arquivo...]              (padrão: .env)\n  \
           parse-stdin [--shell] [--save <perfil>]\n  \
           save <perfil> [--from <arq> | --from-nul]\n  \
           use [--shell] <perfil>\n  \
           rm <perfil>\n  \
           profiles\n  \
           status [--from-nul] [--reveal]"
    );
}

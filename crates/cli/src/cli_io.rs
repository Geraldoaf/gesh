use std::borrow::Cow;
use std::fmt;
use std::io::{self, Write};
use std::path::Path;

/// Erro estruturado da CLI preservando a distinção POSIX entre erro de uso (código 2) e erro de execução/I/O (código 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    Usage(String),
    Runtime(String),
}

impl CliError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Runtime(_) => 1,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) | Self::Runtime(msg) => f.write_str(msg),
        }
    }
}

/// Escreve texto em um `Write` ignorando `BrokenPipe` de forma limpa.
pub fn write_to_safe<W: Write + ?Sized>(writer: &mut W, s: &str) -> io::Result<()> {
    match writer.write_all(s.as_bytes()).and_then(|()| writer.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

/// Escreve em `stdout`, saindo com código `0` sem pânico em caso de `BrokenPipe`.
pub fn write_stdout(s: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(s.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => Err(err),
    }
}

/// Escreve uma linha em `stdout`, saindo com código `0` sem pânico em caso de `BrokenPipe`.
pub fn writeln_stdout(s: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out
        .write_all(s.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush())
    {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => Err(err),
    }
}

/// Sanitiza caracteres de controle (`\x1b`, C0, DEL, C1) para exibição segura no terminal.
pub fn sanitize_terminal_text(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if ch.is_control() {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Sanitiza um `Path` para exibição segura no terminal.
pub fn sanitize_terminal_path(path: &Path) -> String {
    sanitize_terminal_text(&path.to_string_lossy()).into_owned()
}

/// Escapa uma string sempre usando aspas simples POSIX seguras (`'` -> `'\''`).
pub fn posix_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Escapa um argumento para o shell, omitindo aspas quando contém apenas caracteres ASCII seguros.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-' | b'+'))
    {
        return s.to_string();
    }
    posix_single_quote(s)
}

pub(crate) fn write_stdout_cli(s: &str) -> Result<(), CliError> {
    write_stdout(s).map_err(|err| CliError::Runtime(format!("Erro ao escrever em stdout: {err}")))
}

pub(crate) struct Out<'a>(pub(crate) Option<&'a mut dyn Write>);

impl Out<'_> {
    pub(crate) fn write_str(&mut self, s: &str) -> Result<(), CliError> {
        match &mut self.0 {
            None => write_stdout_cli(s),
            Some(w) => write_to_safe(*w, s)
                .map_err(|err| CliError::Runtime(format!("Erro ao escrever saída: {err}"))),
        }
    }

    pub(crate) fn writeln_str(&mut self, s: &str) -> Result<(), CliError> {
        let mut line = String::with_capacity(s.len() + 1);
        line.push_str(s);
        line.push('\n');
        self.write_str(&line)
    }
}

pub(crate) fn check_no_extra_flags_or_args(
    args: &[String],
    cmd_name: &str,
    on_help: fn(),
) -> Result<bool, CliError> {
    let mut end_of_flags = false;
    for arg in args {
        if !end_of_flags && arg == "--" {
            end_of_flags = true;
            continue;
        }
        if !end_of_flags && (arg == "--help" || arg == "-h") {
            on_help();
            return Ok(true);
        }
        if !end_of_flags && arg.starts_with('-') {
            return Err(CliError::Usage(format!(
                "Flag desconhecida em `{cmd_name}`: {arg}"
            )));
        }
        return Err(CliError::Usage(format!(
            "Argumento inesperado em `{cmd_name}`: {arg}"
        )));
    }
    Ok(false)
}

pub(crate) fn format_sanitized_list(items: &[String], sep: &str) -> String {
    items
        .iter()
        .map(|s| sanitize_terminal_text(s))
        .collect::<Vec<_>>()
        .join(sep)
}

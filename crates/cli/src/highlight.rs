use std::collections::HashSet;
use std::path::Path;

/// Syntax highlighter básico para linha de comando Bash:
/// - Comando válido ($PATH / builtin / caminho executável): verde
/// - Comando desconhecido: vermelho
/// - Strings entre aspas: amarelo
/// - Flags (-x / --flag): ciano
/// - Operadores (|, &&, ||, ;, >, <): magenta
pub struct Highlighter {
    commands: HashSet<String>,
}

const BASH_BUILTINS: &[&str] = &[
    ".", ":", "[", "[[", "alias", "bg", "bind", "break", "builtin", "caller", "case", "cd",
    "clear", "command", "compgen", "complete", "compopt", "continue", "coproc", "declare", "dirs",
    "disown", "echo", "enable", "eval", "exec", "exit", "export", "false", "fc", "fg", "for",
    "function", "getopts", "hash", "help", "history", "if", "jobs", "kill", "let", "local",
    "logout", "mapfile", "popd", "printf", "pushd", "pwd", "read", "readarray", "readonly",
    "return", "select", "set", "shift", "shopt", "source", "sudo", "suspend", "test", "time",
    "times", "trap", "true", "type", "typeset", "ulimit", "umask", "unalias", "unset", "until",
    "wait", "while",
];

impl Highlighter {
    pub fn new() -> Self {
        let mut commands: HashSet<String> =
            BASH_BUILTINS.iter().map(|s| (*s).to_string()).collect();

        if let Ok(path_var) = std::env::var("PATH") {
            for dir in path_var.split(':') {
                if let Ok(entries) = std::fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        if let Ok(name) = entry.file_name().into_string() {
                            commands.insert(name);
                        }
                    }
                }
            }
        }

        Self { commands }
    }

    pub fn is_valid_command(&self, word: &str, pwd: &str) -> bool {
        if word.is_empty() {
            return true;
        }
        if self.commands.contains(word) {
            return true;
        }
        // Atribuição de variável de ambiente antes do comando (ex: FOO=bar cmd)
        if word.contains('=') && !word.starts_with('=') {
            return true;
        }
        // Caminho relativo/absoluto (ex: ./script.sh, /usr/bin/ls, ~/bin/foo)
        if word.contains('/') {
            let p = if let Some(rest) = word.strip_prefix("~/") {
                if let Ok(home) = std::env::var("HOME") {
                    Path::new(&home).join(rest)
                } else {
                    return false;
                }
            } else if Path::new(word).is_absolute() {
                Path::new(word).to_path_buf()
            } else {
                Path::new(pwd).join(word)
            };
            return p.exists();
        }
        false
    }

    /// Acrescenta a string com códigos ANSI de cor diretamente ao final de `out`.
    pub fn highlight_into(&self, input: &str, pwd: &str, out: &mut String) {
        let bytes = input.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        let mut expect_cmd = true;

        while i < len {
            // Espaços
            if bytes[i].is_ascii_whitespace() {
                let start = i;
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                out.push_str(&input[start..i]);
                continue;
            }

            // Strings entre aspas simples ou duplas
            if bytes[i] == b'\'' || bytes[i] == b'"' {
                let quote = bytes[i];
                let start = i;
                i += 1;
                while i < len {
                    if quote == b'"' && bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                out.push_str("\x1b[33m");
                out.push_str(&input[start..i]);
                out.push_str("\x1b[0m");
                expect_cmd = false;
                continue;
            }

            // Operadores de shell
            if matches!(bytes[i], b'|' | b'&' | b';' | b'>' | b'<') {
                let start = i;
                let ch = bytes[i];
                i += 1;
                if i < len && bytes[i] == ch && matches!(ch, b'|' | b'&' | b'>' | b'<') {
                    i += 1;
                }
                out.push_str("\x1b[35m");
                out.push_str(&input[start..i]);
                out.push_str("\x1b[0m");
                if matches!(ch, b'|' | b'&' | b';') {
                    expect_cmd = true;
                }
                continue;
            }

            // Token normal
            let start = i;
            while i < len
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'|' | b'&' | b';' | b'>' | b'<' | b'\'' | b'"')
            {
                i += 1;
            }
            let token = &input[start..i];

            if expect_cmd {
                if token.contains('=') && !token.starts_with('=') {
                    // Env var assignment mantém expect_cmd = true para o próximo token
                    out.push_str("\x1b[36m");
                    out.push_str(token);
                    out.push_str("\x1b[0m");
                } else {
                    if self.is_valid_command(token, pwd) {
                        out.push_str("\x1b[32m");
                    } else {
                        out.push_str("\x1b[31m");
                    }
                    out.push_str(token);
                    out.push_str("\x1b[0m");
                    expect_cmd = false;
                }
            } else if token.starts_with('-') {
                out.push_str("\x1b[36m");
                out.push_str(token);
                out.push_str("\x1b[0m");
            } else {
                out.push_str(token);
            }
        }
    }

    /// Retorna a string pronta com códigos ANSI de cor.
    pub fn highlight(&self, input: &str, pwd: &str) -> String {
        let mut out = String::with_capacity(input.len() + 32);
        self.highlight_into(input, pwd, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Highlighter;

    #[test]
    fn highlight_into_appends_and_matches_highlight() {
        let hl = Highlighter::new();
        let input = "echo -n \"hi\" | definitely_not_a_real_cmd_xyz";
        let expected = hl.highlight(input, "/");

        let mut buf = String::from("PREFIX:");
        hl.highlight_into(input, "/", &mut buf);
        assert_eq!(buf, format!("PREFIX:{expected}"));
    }
}

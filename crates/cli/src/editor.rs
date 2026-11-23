use crate::completion::complete_path;
use crate::highlight::Highlighter;
use ble_engine::{Engine, Suggestion};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::fmt::Write as _;
use std::io::Write;

/// Ação retornada pelo editor ao PTY wrapper após processar uma tecla.
pub enum EditorAction {
    /// Continua editando normalmente.
    Continue,
    /// Usuário apertou Enter: envia a linha para o Bash executar.
    Submit(String),
    /// Usuário apertou Ctrl+C: cancela a linha atual.
    Interrupt,
    /// Usuário apertou Ctrl+D com linha vazia: encerra o shell.
    Eof,
    /// Usuário apertou Ctrl+L: limpa tela e pede redraw do prompt.
    ClearScreen,
}

pub struct LineEditor {
    buffer: String,
    /// Posição do cursor em bytes (sempre em fronteira UTF-8).
    cursor: usize,
    suggestions: Vec<Suggestion>,
    suggestion_idx: usize,
    /// Navegação de histórico com ↑/↓.
    history_candidates: Vec<String>,
    history_idx: Option<usize>,
    saved_draft: String,
    highlighter: Highlighter,
    render_buf: String,
}

impl LineEditor {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            cursor: 0,
            suggestions: Vec::new(),
            suggestion_idx: 0,
            history_candidates: Vec::new(),
            history_idx: None,
            saved_draft: String::new(),
            highlighter: Highlighter::new(),
            render_buf: String::with_capacity(256),
        }
    }

    pub fn highlight_line(&self, line: &str, pwd: &str) -> String {
        self.highlighter.highlight(line, pwd)
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
        self.suggestions.clear();
        self.suggestion_idx = 0;
        self.history_candidates.clear();
        self.history_idx = None;
        self.saved_draft.clear();
    }

    pub fn refresh_suggestions(&mut self, engine: &Engine, pwd: &str) {
        if self.buffer.is_empty() {
            self.suggestions.clear();
            self.suggestion_idx = 0;
            return;
        }
        let max = engine.config().max_suggestions;
        self.suggestions = engine.suggest(pwd, &self.buffer, max);
        self.suggestion_idx = 0;
    }

    /// Sufixo da sugestão atualmente selecionada (a parte que aparece em cinza).
    fn current_ghost_suffix(&self) -> Option<&str> {
        let sug = self.suggestions.get(self.suggestion_idx)?;
        sug.command.strip_prefix(&self.buffer)
    }

    /// Processa um evento de teclado no modo `PromptEditing`.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        engine: &Engine,
        pwd: &str,
    ) -> EditorAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Enter => {
                let line = self.buffer.clone();
                self.reset();
                return EditorAction::Submit(line);
            }
            KeyCode::Char('c') if ctrl => {
                self.reset();
                return EditorAction::Interrupt;
            }
            KeyCode::Char('d') if ctrl => {
                if self.buffer.is_empty() {
                    return EditorAction::Eof;
                } else if self.cursor < self.buffer.len() {
                    let next = next_char_boundary(&self.buffer, self.cursor);
                    self.buffer.drain(self.cursor..next);
                    self.exit_history_nav();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            KeyCode::Char('l') if ctrl => {
                return EditorAction::ClearScreen;
            }
            // Início / Fim da linha
            KeyCode::Char('a') if ctrl => {
                self.cursor = 0;
            }
            KeyCode::Home => {
                self.cursor = 0;
            }
            KeyCode::Char('e') if ctrl => {
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = self.buffer.len();
                }
            }
            KeyCode::End => {
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = self.buffer.len();
                }
            }
            // Tab: aceita sugestão da árvore; se não houver, faz completion de arquivos/pastas
            KeyCode::Tab => {
                if self.current_ghost_suffix().is_some() {
                    self.accept_full_suggestion(engine, pwd);
                } else if let Some(suffix) = complete_path(&self.buffer, self.cursor, pwd) {
                    self.buffer.insert_str(self.cursor, &suffix);
                    self.cursor += suffix.len();
                    self.exit_history_nav();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            // Alt+N / Alt+P: ciclar sugestões da árvore
            KeyCode::Char('n') if alt => {
                if !self.suggestions.is_empty() {
                    self.suggestion_idx = (self.suggestion_idx + 1) % self.suggestions.len();
                }
            }
            KeyCode::Char('p') if alt => {
                if !self.suggestions.is_empty() {
                    self.suggestion_idx = if self.suggestion_idx == 0 {
                        self.suggestions.len() - 1
                    } else {
                        self.suggestion_idx - 1
                    };
                }
            }
            // Aceitar próxima palavra da sugestão (Ctrl+→ ou Alt+F)
            KeyCode::Right if ctrl => {
                if self.cursor == self.buffer.len() {
                    self.accept_next_word(engine, pwd);
                } else {
                    self.cursor = next_word_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Char('f') if alt => {
                if self.cursor == self.buffer.len() {
                    self.accept_next_word(engine, pwd);
                } else {
                    self.cursor = next_word_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Left if ctrl => {
                self.cursor = prev_word_boundary(&self.buffer, self.cursor);
            }
            KeyCode::Char('b') if alt => {
                self.cursor = prev_word_boundary(&self.buffer, self.cursor);
            }
            // Seta direita: move cursor ou aceita sugestão se estiver no fim da linha
            KeyCode::Right => {
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = next_char_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Left => {
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.buffer, self.cursor);
                }
            }
            // Histórico com ↑ / ↓ (filtrado pelo prefixo atual)
            KeyCode::Up => {
                self.history_prev(engine, pwd);
            }
            KeyCode::Down => {
                self.history_next(engine, pwd);
            }
            // Apagar palavra anterior (Ctrl+W ou Alt+Backspace)
            KeyCode::Char('w') if ctrl => {
                let prev = prev_word_boundary(&self.buffer, self.cursor);
                self.buffer.drain(prev..self.cursor);
                self.cursor = prev;
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Backspace if alt => {
                let prev = prev_word_boundary(&self.buffer, self.cursor);
                self.buffer.drain(prev..self.cursor);
                self.cursor = prev;
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
            // Ctrl+U / Ctrl+K
            KeyCode::Char('u') if ctrl => {
                self.buffer.drain(..self.cursor);
                self.cursor = 0;
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Char('k') if ctrl => {
                self.buffer.truncate(self.cursor);
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.buffer, self.cursor);
                    self.buffer.drain(prev..self.cursor);
                    self.cursor = prev;
                    self.exit_history_nav();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.buffer.len() {
                    let next = next_char_boundary(&self.buffer, self.cursor);
                    self.buffer.drain(self.cursor..next);
                    self.exit_history_nav();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.buffer.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
            _ => {}
        }

        EditorAction::Continue
    }

    fn accept_full_suggestion(&mut self, engine: &Engine, pwd: &str) {
        if let Some(sug) = self.suggestions.get(self.suggestion_idx) {
            self.buffer = sug.command.clone();
            self.cursor = self.buffer.len();
            self.exit_history_nav();
            self.refresh_suggestions(engine, pwd);
        }
    }

    fn accept_next_word(&mut self, engine: &Engine, pwd: &str) {
        let Some(suffix) = self.current_ghost_suffix() else {
            return;
        };
        if suffix.is_empty() {
            return;
        }
        // Pega espaços iniciais + primeira palavra (ou segmento até '/')
        let mut end = 0;
        let mut saw_non_space = false;
        for (idx, ch) in suffix.char_indices() {
            if ch.is_whitespace() {
                if saw_non_space {
                    end = idx;
                    break;
                }
            } else {
                saw_non_space = true;
                if ch == '/' && idx > 0 {
                    end = idx + ch.len_utf8();
                    break;
                }
            }
            end = idx + ch.len_utf8();
        }
        let chunk = suffix[..end].to_string();
        self.buffer.push_str(&chunk);
        self.cursor = self.buffer.len();
        self.exit_history_nav();
        self.refresh_suggestions(engine, pwd);
    }

    fn history_prev(&mut self, engine: &Engine, pwd: &str) {
        if self.history_idx.is_none() {
            self.saved_draft = self.buffer.clone();
            let prefix = if self.buffer.is_empty() {
                // Sem prefixo: busca comandos mais relevantes no diretório
                ""
            } else {
                self.buffer.as_str()
            };
            self.history_candidates = if prefix.is_empty() {
                // Usa um espaço de busca amplo com prefixo vazio não retorna na suggest(),
                // então só navega quando há sugestões ou prefixo.
                Vec::new()
            } else {
                engine
                    .suggest(pwd, prefix, 30)
                    .into_iter()
                    .map(|s| s.command)
                    .collect()
            };
            if self.history_candidates.is_empty() {
                return;
            }
            self.history_idx = Some(0);
        } else if let Some(idx) = self.history_idx {
            if idx + 1 < self.history_candidates.len() {
                self.history_idx = Some(idx + 1);
            }
        }

        if let Some(idx) = self.history_idx {
            if let Some(cmd) = self.history_candidates.get(idx) {
                self.buffer = cmd.clone();
                self.cursor = self.buffer.len();
                self.suggestions.clear();
            }
        }
    }

    fn history_next(&mut self, engine: &Engine, pwd: &str) {
        let Some(idx) = self.history_idx else { return };
        if idx == 0 {
            self.buffer = self.saved_draft.clone();
            self.cursor = self.buffer.len();
            self.exit_history_nav();
            self.refresh_suggestions(engine, pwd);
        } else {
            let next_idx = idx - 1;
            self.history_idx = Some(next_idx);
            if let Some(cmd) = self.history_candidates.get(next_idx) {
                self.buffer = cmd.clone();
                self.cursor = self.buffer.len();
                self.suggestions.clear();
            }
        }
    }

    fn exit_history_nav(&mut self) {
        self.history_idx = None;
        self.history_candidates.clear();
    }

    /// Renderiza o buffer com syntax highlighting + ghost text a partir da posição salva `\x1b7`.
    pub fn render<W: Write>(
        &mut self,
        out: &mut W,
        pwd: &str,
        show_ghost: bool,
    ) -> std::io::Result<()> {
        self.render_buf.clear();

        // Inicia Synchronized Output, restaura cursor para logo após o prompt e limpa até o fim da tela
        self.render_buf.push_str("\x1b[?2026h\x1b8\x1b[0J");

        // Buffer com syntax highlighting
        self.highlighter
            .highlight_into(&self.buffer, pwd, &mut self.render_buf);

        // Ghost text em cinza escuro
        if show_ghost {
            if let Some(suffix) = self
                .suggestions
                .get(self.suggestion_idx)
                .and_then(|sug| sug.command.strip_prefix(&self.buffer))
            {
                self.render_buf.push_str("\x1b[90m");
                self.render_buf.push_str(suffix);
                self.render_buf.push_str("\x1b[0m");
                if self.suggestions.len() > 1 {
                    let _ = write!(
                        self.render_buf,
                        "\x1b[2;90m [{}/{}]\x1b[0m",
                        self.suggestion_idx + 1,
                        self.suggestions.len()
                    );
                }
            }
        }

        // Reposiciona o cursor exatamente no offset `self.cursor`
        let chars_before = self.buffer[..self.cursor].chars().count();
        self.render_buf.push_str("\x1b8");
        if chars_before > 0 {
            let _ = write!(self.render_buf, "\x1b[{chars_before}C");
        }

        // Fecha Synchronized Output
        self.render_buf.push_str("\x1b[?2026l");

        out.write_all(self.render_buf.as_bytes())?;
        out.flush()
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1);
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let before = &s[..idx];
    let mut chars: Vec<(usize, char)> = before.char_indices().collect();
    // Pula espaços à esquerda
    while let Some(&(_, c)) = chars.last() {
        if c.is_whitespace() {
            chars.pop();
        } else {
            break;
        }
    }
    // Pula caracteres da palavra
    while let Some(&(_, c)) = chars.last() {
        if !c.is_whitespace() && c != '/' {
            chars.pop();
        } else {
            break;
        }
    }
    chars.last().map(|&(i, c)| i + c.len_utf8()).unwrap_or(0)
}

fn next_word_boundary(s: &str, idx: usize) -> usize {
    let after = &s[idx..];
    let mut iter = after.char_indices().peekable();
    while let Some(&(_, c)) = iter.peek() {
        if c.is_whitespace() {
            iter.next();
        } else {
            break;
        }
    }
    while let Some(&(rel, c)) = iter.peek() {
        if !c.is_whitespace() && c != '/' {
            iter.next();
        } else {
            return idx + rel + if c == '/' { c.len_utf8() } else { 0 };
        }
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::LineEditor;
    use ble_engine::{Suggestion, SuggestionSource};
    use std::io::{self, Write};

    #[derive(Default)]
    struct CountingWriter {
        buf: Vec<u8>,
        write_calls: usize,
        flush_calls: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.write_calls += 1;
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.write_calls += 1;
            self.buf.extend_from_slice(data);
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_calls += 1;
            Ok(())
        }
    }

    #[test]
    fn render_uses_synchronized_output_single_write_and_reuses_buffer() {
        let mut editor = LineEditor::new();
        editor.buffer = "echo hi".to_string();
        editor.cursor = 4;
        editor.suggestions = vec![
            Suggestion {
                command: "echo hi world".to_string(),
                score: 10.0,
                count: 2,
                last_used: 100,
                source: SuggestionSource::ExactDir,
            },
            Suggestion {
                command: "echo hi there".to_string(),
                score: 5.0,
                count: 1,
                last_used: 50,
                source: SuggestionSource::Global,
            },
        ];
        editor.suggestion_idx = 0;

        let mut writer = CountingWriter::default();
        editor.render(&mut writer, "/", true).unwrap();

        assert_eq!(writer.write_calls, 1);
        assert_eq!(writer.flush_calls, 1);

        let output = String::from_utf8(writer.buf.clone()).unwrap();
        assert!(output.starts_with("\x1b[?2026h\x1b8\x1b[0J"));
        assert!(output.ends_with("\x1b8\x1b[4C\x1b[?2026l"));
        assert!(output.contains("\x1b[90m world\x1b[0m"));
        assert!(output.contains("\x1b[2;90m [1/2]\x1b[0m"));

        // Second render clears previous contents rather than appending.
        writer.buf.clear();
        writer.write_calls = 0;
        writer.flush_calls = 0;
        editor.buffer = "ls".to_string();
        editor.cursor = 2;
        editor.suggestions.clear();
        editor.render(&mut writer, "/", false).unwrap();

        assert_eq!(writer.write_calls, 1);
        assert_eq!(writer.flush_calls, 1);
        let output2 = String::from_utf8(writer.buf).unwrap();
        assert!(!output2.contains("echo"));
        assert!(output2.starts_with("\x1b[?2026h\x1b8\x1b[0J"));
        assert!(output2.ends_with("\x1b8\x1b[2C\x1b[?2026l"));
    }
}

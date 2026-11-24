use crate::completion::{
    complete_path_detailed_with_home, suggest_inline_paths_with_home, PathCandidate,
};
use crate::highlight::Highlighter;
use crate::pager::{PagerAction, PagerState};
use crate::search_ui::{SearchAction, SearchUi};
use gesh_engine::{Engine, Suggestion};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const DOUBLE_TAB_WINDOW: Duration = Duration::from_millis(500);

struct TabAcceptSnapshot {
    accepted_at: Instant,
    prev_buffer: String,
    prev_cursor: usize,
    accepted_buffer: String,
    was_command: bool,
}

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

#[derive(Debug, Clone)]
enum GhostSuffix {
    FromReplacement(usize),
    Owned(String),
}

#[derive(Debug, Clone)]
struct InlineCandidate {
    token_start: usize,
    replacement: String,
    ghost_suffix: GhostSuffix,
    is_command: bool,
}

impl InlineCandidate {
    fn ghost_suffix(&self) -> &str {
        match &self.ghost_suffix {
            GhostSuffix::FromReplacement(offset) => &self.replacement[*offset..],
            GhostSuffix::Owned(s) => s.as_str(),
        }
    }
}

pub struct LineEditor {
    buffer: String,
    /// Posição do cursor em bytes (sempre em fronteira UTF-8).
    cursor: usize,
    suggestions: Vec<Suggestion>,
    suggestion_idx: usize,
    inline_candidates: Vec<InlineCandidate>,
    inline_idx: usize,
    inline_cycled: bool,
    last_tab_accept: Option<TabAcceptSnapshot>,
    prev_cmd: Option<String>,
    /// Navegação de histórico com ↑/↓.
    history_candidates: Vec<String>,
    history_idx: Option<usize>,
    saved_draft: String,
    /// Navegação de tokens com Alt+↑/↓.
    token_candidates: Vec<String>,
    token_idx: Option<usize>,
    token_range: (usize, usize),
    token_saved: String,
    highlighter: Highlighter,
    pager: PagerState,
    search_ui: SearchUi,
    term_cols: usize,
    term_rows: usize,
    prompt_col: usize,
    ever_scrolled_below: bool,
    last_cursor_row: usize,
    render_buf: String,
    home_dir: Option<PathBuf>,
}

impl Default for LineEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl LineEditor {
    pub fn new() -> Self {
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self {
            buffer: String::new(),
            cursor: 0,
            suggestions: Vec::new(),
            suggestion_idx: 0,
            inline_candidates: Vec::new(),
            inline_idx: 0,
            inline_cycled: false,
            last_tab_accept: None,
            prev_cmd: None,
            history_candidates: Vec::new(),
            history_idx: None,
            saved_draft: String::new(),
            token_candidates: Vec::new(),
            token_idx: None,
            token_range: (0, 0),
            token_saved: String::new(),
            highlighter: Highlighter::new(),
            pager: PagerState::new(),
            search_ui: SearchUi::new(),
            term_cols: 120,
            term_rows: 40,
            prompt_col: 0,
            ever_scrolled_below: false,
            last_cursor_row: 0,
            render_buf: String::with_capacity(256),
            home_dir,
        }
    }

    pub fn set_terminal_size(&mut self, cols: u16, rows: u16) {
        self.term_cols = (cols as usize).max(1);
        self.term_rows = (rows as usize).max(1);
        self.pager.set_max_rows((self.term_rows / 3).clamp(3, 8));
        if self.prompt_col >= self.term_cols {
            self.prompt_col %= self.term_cols;
        }
    }

    pub fn set_prompt_col(&mut self, col: usize) {
        self.prompt_col = if self.term_cols > 0 {
            col % self.term_cols
        } else {
            col
        };
        self.ever_scrolled_below = false;
        self.last_cursor_row = 0;
    }

    pub fn set_prev_cmd(&mut self, prev_cmd: Option<String>) {
        self.prev_cmd = prev_cmd;
    }

    pub fn add_shell_commands<I, S>(&mut self, cmds: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.highlighter.add_commands(cmds);
    }

    pub fn update_shell_path(&mut self, path_var: &str) {
        self.highlighter.update_path(path_var);
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
        self.suggestions.clear();
        self.suggestion_idx = 0;
        self.inline_candidates.clear();
        self.inline_idx = 0;
        self.inline_cycled = false;
        self.last_tab_accept = None;
        self.history_candidates.clear();
        self.history_idx = None;
        self.saved_draft.clear();
        self.exit_token_search();
        self.pager.cancel();
        self.search_ui.cancel();
    }

    /// Limpa o frame anterior (inclusive linhas extras/pager/busca mesmo após scroll)
    /// e opcionalmente imprime a linha final destacada seguida de `\r\n`.
    pub fn render_exit<W: Write>(
        &mut self,
        out: &mut W,
        pwd: &str,
        final_line: Option<&str>,
        highlight: bool,
    ) -> std::io::Result<()> {
        self.render_buf.clear();
        self.render_buf.push_str("\x1b[?2026h");
        if self.ever_scrolled_below {
            if self.last_cursor_row > 0 {
                let _ = write!(self.render_buf, "\x1b[{}A", self.last_cursor_row);
            }
            self.render_buf.push('\r');
            if self.prompt_col > 0 {
                let _ = write!(self.render_buf, "\x1b[{}C", self.prompt_col);
            }
            self.render_buf.push_str("\x1b[0J");
        } else {
            self.render_buf.push_str("\x1b8\x1b[0J");
        }

        if let Some(line) = final_line {
            if highlight {
                self.highlighter
                    .highlight_into(line, pwd, &mut self.render_buf);
            } else {
                self.render_buf.push_str(line);
            }
        }
        self.render_buf.push_str("\r\n\x1b[?2026l");
        out.write_all(self.render_buf.as_bytes())?;
        out.flush()?;

        self.reset();
        self.ever_scrolled_below = false;
        self.last_cursor_row = 0;
        Ok(())
    }

    pub fn refresh_suggestions(&mut self, engine: &Engine, pwd: &str) {
        self.suggestions.clear();
        self.suggestion_idx = 0;
        self.inline_candidates.clear();
        self.inline_idx = 0;
        self.inline_cycled = false;
        self.last_tab_accept = None;

        if self.buffer.is_empty() {
            return;
        }
        let max = engine.config().max_suggestions;
        self.suggestions =
            engine.suggest_with_prev(pwd, self.prev_cmd.as_deref(), &self.buffer, max);
        if self.suggestions.is_empty() && self.cursor == self.buffer.len() {
            if let Some((start, end)) = find_command_word_at_cursor(&self.buffer, self.cursor) {
                let word = &self.buffer[start..end];
                if !word.contains('/') {
                    let prefix_len = word.len();
                    let cmds = self.highlighter.suggest_commands(word, pwd, max);
                    if !cmds.is_empty() {
                        self.inline_candidates
                            .extend(cmds.into_iter().map(|cmd| InlineCandidate {
                                token_start: start,
                                ghost_suffix: GhostSuffix::FromReplacement(prefix_len),
                                replacement: cmd,
                                is_command: true,
                            }));
                        return;
                    }
                }
            }
            self.inline_candidates.extend(
                suggest_inline_paths_with_home(
                    &self.buffer,
                    self.cursor,
                    pwd,
                    max,
                    self.home_dir.as_deref().and_then(|p| p.to_str()),
                )
                .into_iter()
                .map(|c| InlineCandidate {
                    token_start: c.token_start,
                    replacement: c.replacement,
                    ghost_suffix: GhostSuffix::Owned(c.ghost_suffix),
                    is_command: false,
                }),
            );
        }
    }

    fn ghost_suffix_from<'a>(
        suggestions: &'a [Suggestion],
        suggestion_idx: usize,
        inline_candidates: &'a [InlineCandidate],
        inline_idx: usize,
        buffer: &str,
    ) -> Option<&'a str> {
        if let Some(sug) = suggestions.get(suggestion_idx) {
            if let Some(suffix) = sug.command.strip_prefix(buffer) {
                return Some(suffix);
            }
        }
        inline_candidates
            .get(inline_idx)
            .map(InlineCandidate::ghost_suffix)
    }

    /// Sufixo da sugestão atualmente selecionada (a parte que aparece em cinza).
    #[cfg_attr(not(test), allow(dead_code))]
    fn current_ghost_suffix(&self) -> Option<&str> {
        Self::ghost_suffix_from(
            &self.suggestions,
            self.suggestion_idx,
            &self.inline_candidates,
            self.inline_idx,
            &self.buffer,
        )
    }

    /// Insere texto colado via *bracketed paste* sem executar quebras de linha acidentalmente.
    pub fn handle_paste(&mut self, text: &str, engine: &Engine, pwd: &str) {
        self.pager.cancel();
        self.search_ui.cancel();
        self.exit_history_nav();
        self.exit_token_search();
        self.last_tab_accept = None;

        let sanitized = sanitize_pasted_text(text);
        if sanitized.is_empty() {
            return;
        }
        let pos = self.cursor.min(self.buffer.len());
        self.buffer.insert_str(pos, &sanitized);
        self.cursor = pos + sanitized.len();
        self.refresh_suggestions(engine, pwd);
    }

    /// Processa um evento de teclado no modo `PromptEditing`.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        engine: &Engine,
        pwd: &str,
    ) -> EditorAction {
        if self.search_ui.is_active() {
            match self.search_ui.handle_key(key, engine, pwd) {
                SearchAction::Continue => return EditorAction::Continue,
                SearchAction::Accept(cmd) => {
                    self.buffer = cmd;
                    self.cursor = self.buffer.len();
                    self.exit_history_nav();
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                    return EditorAction::Continue;
                }
                SearchAction::Cancel => return EditorAction::Continue,
            }
        }

        if self.pager.is_active() {
            let (start, end) = self.pager.token_range();
            let is_dir = self.pager.selected_candidate().is_some_and(|c| c.is_dir);
            match self.pager.handle_key(key, self.term_cols) {
                PagerAction::Continue => return EditorAction::Continue,
                PagerAction::Accept(mut rep) => {
                    if !is_dir {
                        rep.push(' ');
                    }
                    let end = end.min(self.buffer.len());
                    let start = start.min(end);
                    self.buffer.replace_range(start..end, &rep);
                    self.cursor = start + rep.len();
                    self.exit_history_nav();
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                    return EditorAction::Continue;
                }
                PagerAction::Cancel => return EditorAction::Continue,
                PagerAction::Dismiss => {
                    self.pager.cancel();
                }
            }
        }

        if !matches!(key.code, KeyCode::Tab) {
            self.last_tab_accept = None;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        match key.code {
            KeyCode::Char('r') if ctrl => {
                self.exit_token_search();
                self.search_ui.open(&self.buffer, engine, pwd);
                return EditorAction::Continue;
            }
            KeyCode::Enter => {
                self.try_expand_abbreviation(engine, false);
                let line = self.apply_submit_rewrites(engine, pwd);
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
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            KeyCode::Char('l') if ctrl => {
                self.reset();
                self.ever_scrolled_below = false;
                self.last_cursor_row = 0;
                return EditorAction::ClearScreen;
            }
            // Início / Fim da linha
            KeyCode::Char('a') if ctrl => {
                self.exit_token_search();
                self.cursor = 0;
            }
            KeyCode::Home => {
                self.exit_token_search();
                self.cursor = 0;
            }
            KeyCode::Char('e') if ctrl => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = self.buffer.len();
                }
            }
            KeyCode::End => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = self.buffer.len();
                }
            }
            // Shift+Tab: abre diretamente o menu/pager de arquivos ou comandos, ignorando o ghost do histórico
            KeyCode::BackTab => {
                self.exit_token_search();
                if let Some((candidates, token_start)) =
                    self.gather_pager_candidates(&self.buffer, self.cursor, pwd, false)
                {
                    self.pager.open(candidates, token_start, self.cursor);
                }
            }
            KeyCode::Tab if shift => {
                self.exit_token_search();
                self.last_tab_accept = None;
                if let Some((candidates, token_start)) =
                    self.gather_pager_candidates(&self.buffer, self.cursor, pwd, false)
                {
                    self.pager.open(candidates, token_start, self.cursor);
                }
            }
            // Tab: aceita sugestão (double-Tab rápido reverte e abre o menu de arquivos/comandos)
            KeyCode::Tab => {
                self.exit_token_search();
                if let Some(snap) = self.last_tab_accept.take() {
                    if snap.accepted_at.elapsed() <= DOUBLE_TAB_WINDOW {
                        if let Some((candidates, token_start)) = self.gather_pager_candidates(
                            &snap.prev_buffer,
                            snap.prev_cursor,
                            pwd,
                            snap.was_command,
                        ) {
                            let should_open = if candidates.len() > 1 {
                                true
                            } else {
                                let mut preview = snap.prev_buffer.clone();
                                let end = snap.prev_cursor.min(preview.len());
                                let start = token_start.min(end);
                                preview.replace_range(start..end, &candidates[0].replacement);
                                preview != snap.accepted_buffer
                                    && format!("{preview} ") != snap.accepted_buffer
                            };
                            if should_open {
                                self.buffer = snap.prev_buffer;
                                self.cursor = snap.prev_cursor.min(self.buffer.len());
                                self.refresh_suggestions(engine, pwd);
                                self.pager.open(candidates, token_start, self.cursor);
                                return EditorAction::Continue;
                            }
                        }
                    }
                }

                let has_tree_prefix = self
                    .suggestions
                    .get(self.suggestion_idx)
                    .and_then(|s| s.command.strip_prefix(&self.buffer))
                    .is_some();
                let accept_inline = self.cursor == self.buffer.len()
                    && self
                        .inline_candidates
                        .get(self.inline_idx)
                        .is_some_and(|c| c.is_command || self.inline_cycled);

                if has_tree_prefix || accept_inline {
                    let prev_buffer = self.buffer.clone();
                    let prev_cursor = self.cursor;
                    let was_command = !has_tree_prefix
                        && self
                            .inline_candidates
                            .get(self.inline_idx)
                            .is_some_and(|c| c.is_command);
                    self.accept_full_suggestion(engine, pwd);
                    if self.buffer != prev_buffer {
                        self.last_tab_accept = Some(TabAcceptSnapshot {
                            accepted_at: Instant::now(),
                            prev_buffer,
                            prev_cursor,
                            accepted_buffer: self.buffer.clone(),
                            was_command,
                        });
                    }
                } else if let Some(res) = complete_path_detailed_with_home(
                    &self.buffer,
                    self.cursor,
                    pwd,
                    self.home_dir.as_deref().and_then(|p| p.to_str()),
                ) {
                    if res.candidates.len() == 1 {
                        let cand = &res.candidates[0];
                        let mut rep = cand.replacement.clone();
                        if !cand.is_dir {
                            rep.push(' ');
                        }
                        self.buffer.replace_range(res.token_start..self.cursor, &rep);
                        self.cursor = res.token_start + rep.len();
                        self.exit_history_nav();
                        self.refresh_suggestions(engine, pwd);
                    } else if let Some(common) = res.common_replacement {
                        self.buffer
                            .replace_range(res.token_start..self.cursor, &common);
                        self.cursor = res.token_start + common.len();
                        self.exit_history_nav();
                        self.refresh_suggestions(engine, pwd);
                    } else {
                        self.pager.open(res.candidates, res.token_start, self.cursor);
                    }
                } else if self.suggestions.get(self.suggestion_idx).is_some() {
                    let prev_buffer = self.buffer.clone();
                    let prev_cursor = self.cursor;
                    self.accept_full_suggestion(engine, pwd);
                    if self.buffer != prev_buffer {
                        self.last_tab_accept = Some(TabAcceptSnapshot {
                            accepted_at: Instant::now(),
                            prev_buffer,
                            prev_cursor,
                            accepted_buffer: self.buffer.clone(),
                            was_command: false,
                        });
                    }
                }
            }
            // Alt+N / Alt+P: ciclar sugestões da árvore ou do fallback inline
            KeyCode::Char('n') if alt => {
                if !self.suggestions.is_empty() {
                    self.suggestion_idx = (self.suggestion_idx + 1) % self.suggestions.len();
                } else if self.inline_candidates.len() > 1 {
                    self.inline_idx = (self.inline_idx + 1) % self.inline_candidates.len();
                    self.inline_cycled = true;
                }
            }
            KeyCode::Char('p') if alt => {
                if !self.suggestions.is_empty() {
                    self.suggestion_idx = if self.suggestion_idx == 0 {
                        self.suggestions.len() - 1
                    } else {
                        self.suggestion_idx - 1
                    };
                } else if self.inline_candidates.len() > 1 {
                    self.inline_idx = if self.inline_idx == 0 {
                        self.inline_candidates.len() - 1
                    } else {
                        self.inline_idx - 1
                    };
                    self.inline_cycled = true;
                }
            }
            // Alt+↑ / Alt+↓: busca e cicla tokens do histórico recente
            KeyCode::Up if alt => {
                self.token_search_prev(engine, pwd);
            }
            KeyCode::Down if alt => {
                self.token_search_next(engine, pwd);
            }
            // Aceitar próxima palavra da sugestão (Ctrl+→ ou Alt+F)
            KeyCode::Right if ctrl => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_next_word(engine, pwd);
                } else {
                    self.cursor = next_word_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Char('f') if alt => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_next_word(engine, pwd);
                } else {
                    self.cursor = next_word_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Left if ctrl => {
                self.exit_token_search();
                self.cursor = prev_word_boundary(&self.buffer, self.cursor);
            }
            KeyCode::Char('b') if alt => {
                self.exit_token_search();
                self.cursor = prev_word_boundary(&self.buffer, self.cursor);
            }
            // Seta direita: move cursor ou aceita sugestão se estiver no fim da linha
            KeyCode::Right => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = next_char_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Left => {
                self.exit_token_search();
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.buffer, self.cursor);
                }
            }
            // Histórico com ↑ / ↓ (linha vazia usa `engine.recent`)
            KeyCode::Up => {
                self.exit_token_search();
                self.history_prev(engine, pwd);
            }
            KeyCode::Down => {
                self.exit_token_search();
                self.history_next(engine, pwd);
            }
            // Apagar palavra anterior (Ctrl+W ou Alt+Backspace)
            KeyCode::Char('w') if ctrl => {
                let prev = prev_word_boundary(&self.buffer, self.cursor);
                self.buffer.drain(prev..self.cursor);
                self.cursor = prev;
                self.exit_history_nav();
                self.exit_token_search();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Backspace if alt => {
                let prev = prev_word_boundary(&self.buffer, self.cursor);
                self.buffer.drain(prev..self.cursor);
                self.cursor = prev;
                self.exit_history_nav();
                self.exit_token_search();
                self.refresh_suggestions(engine, pwd);
            }
            // Ctrl+U / Ctrl+K
            KeyCode::Char('u') if ctrl => {
                self.buffer.drain(..self.cursor);
                self.cursor = 0;
                self.exit_history_nav();
                self.exit_token_search();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Char('k') if ctrl => {
                self.buffer.truncate(self.cursor);
                self.exit_history_nav();
                self.exit_token_search();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.buffer, self.cursor);
                    self.buffer.drain(prev..self.cursor);
                    self.cursor = prev;
                    self.exit_history_nav();
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.buffer.len() {
                    let next = next_char_boundary(&self.buffer, self.cursor);
                    self.buffer.drain(self.cursor..next);
                    self.exit_history_nav();
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            KeyCode::Char(' ') if !ctrl && !alt => {
                self.exit_token_search();
                if !self.try_expand_abbreviation(engine, true) {
                    self.buffer.insert(self.cursor, ' ');
                    self.cursor += 1;
                }
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.exit_token_search();
                self.buffer.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
            _ => {}
        }

        EditorAction::Continue
    }

    fn try_expand_abbreviation(&mut self, engine: &Engine, on_space: bool) -> bool {
        let abbrs = &engine.config().abbreviations;
        if abbrs.is_empty() {
            return false;
        }
        let Some((word_start, word_end)) = find_command_word_at_cursor(&self.buffer, self.cursor)
        else {
            return false;
        };
        let word = &self.buffer[word_start..word_end];
        let Some(expansion) = abbrs.get(word) else {
            return false;
        };

        if let Some(ph) = expansion.find("{}") {
            let mut expanded = String::with_capacity(expansion.len());
            expanded.push_str(&expansion[..ph]);
            expanded.push_str(&expansion[ph + 2..]);
            self.buffer.replace_range(word_start..word_end, &expanded);
            self.cursor = word_start + ph;
        } else if on_space {
            let mut expanded = String::with_capacity(expansion.len() + 1);
            expanded.push_str(expansion);
            expanded.push(' ');
            self.buffer.replace_range(word_start..word_end, &expanded);
            self.cursor = word_start + expanded.len();
        } else {
            self.buffer.replace_range(word_start..word_end, expansion);
            self.cursor = word_start + expansion.len();
        }
        true
    }

    fn apply_submit_rewrites(&self, engine: &Engine, pwd: &str) -> String {
        let cfg = engine.config();
        let trimmed = self.buffer.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return self.buffer.clone();
        }
        if self.highlighter.is_known_command(trimmed) {
            return self.buffer.clone();
        }

        if let Some(resolved) =
            resolve_path_for_pwd_with_home(trimmed, pwd, self.home_dir.as_deref())
        {
            if cfg.auto_cd && resolved.is_dir() {
                return format!("cd -- {}", shell_quote_tilde_safe(trimmed));
            }
            if !cfg.suffix_aliases.is_empty() && resolved.is_file() {
                if let Some(ext) = Path::new(trimmed).extension().and_then(|e| e.to_str()) {
                    let cmd = cfg
                        .suffix_aliases
                        .get(ext)
                        .or_else(|| cfg.suffix_aliases.get(&ext.to_ascii_lowercase()));
                    if let Some(cmd) = cmd {
                        let target: Cow<'_, str> = if trimmed.starts_with('-') {
                            Cow::Owned(format!("./{trimmed}"))
                        } else {
                            Cow::Borrowed(trimmed)
                        };
                        return format!("{cmd} {}", shell_quote_tilde_safe(&target));
                    }
                }
            }
        }

        self.buffer.clone()
    }

    fn gather_pager_candidates(
        &self,
        buffer: &str,
        cursor: usize,
        pwd: &str,
        prefer_commands: bool,
    ) -> Option<(Vec<PathCandidate>, usize)> {
        if prefer_commands {
            if let Some((start, end)) = find_command_word_at_cursor(buffer, cursor) {
                let word = &buffer[start..end];
                if !word.contains('/') {
                    let cmds = self.highlighter.suggest_commands(word, pwd, 32);
                    if !cmds.is_empty() {
                        let cands = cmds
                            .into_iter()
                            .map(|cmd| PathCandidate {
                                display: cmd.clone(),
                                replacement: cmd,
                                is_dir: false,
                            })
                            .collect();
                        return Some((cands, start));
                    }
                }
            }
        }

        if let Some(res) = complete_path_detailed_with_home(
            buffer,
            cursor,
            pwd,
            self.home_dir.as_deref().and_then(|p| p.to_str()),
        ) {
            if !res.candidates.is_empty() {
                return Some((res.candidates, res.token_start));
            }
        }

        if !prefer_commands {
            if let Some((start, end)) = find_command_word_at_cursor(buffer, cursor) {
                let word = &buffer[start..end];
                if !word.contains('/') {
                    let cmds = self.highlighter.suggest_commands(word, pwd, 32);
                    if !cmds.is_empty() {
                        let cands = cmds
                            .into_iter()
                            .map(|cmd| PathCandidate {
                                display: cmd.clone(),
                                replacement: cmd,
                                is_dir: false,
                            })
                            .collect();
                        return Some((cands, start));
                    }
                }
            }
        }

        None
    }

    fn accept_full_suggestion(&mut self, engine: &Engine, pwd: &str) {
        if let Some(sug) = self.suggestions.get(self.suggestion_idx) {
            self.buffer = sug.command.clone();
            self.cursor = self.buffer.len();
            self.exit_history_nav();
            self.refresh_suggestions(engine, pwd);
        } else if let Some(cand) = self.inline_candidates.get(self.inline_idx).cloned() {
            let end = self.cursor.min(self.buffer.len());
            let start = cand.token_start.min(end);
            self.buffer.replace_range(start..end, &cand.replacement);
            self.cursor = start + cand.replacement.len();
            self.exit_history_nav();
            self.refresh_suggestions(engine, pwd);
        }
    }

    fn accept_next_word(&mut self, engine: &Engine, pwd: &str) {
        let Some(suffix) = Self::ghost_suffix_from(
            &self.suggestions,
            self.suggestion_idx,
            &self.inline_candidates,
            self.inline_idx,
            &self.buffer,
        ) else {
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
        self.buffer.push_str(&suffix[..end]);
        self.cursor = self.buffer.len();
        self.exit_history_nav();
        self.refresh_suggestions(engine, pwd);
    }

    fn history_prev(&mut self, engine: &Engine, pwd: &str) {
        if self.history_idx.is_none() {
            self.saved_draft = self.buffer.clone();
            self.history_candidates = if self.buffer.is_empty() {
                engine
                    .recent(pwd, 50)
                    .into_iter()
                    .map(|s| s.command)
                    .collect()
            } else {
                engine
                    .suggest_with_prev(pwd, self.prev_cmd.as_deref(), &self.buffer, 30)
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
                self.inline_candidates.clear();
                self.inline_idx = 0;
                self.inline_cycled = false;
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
                self.inline_candidates.clear();
                self.inline_idx = 0;
                self.inline_cycled = false;
            }
        }
    }

    fn exit_history_nav(&mut self) {
        self.history_idx = None;
        self.history_candidates.clear();
    }

    fn token_search_prev(&mut self, engine: &Engine, pwd: &str) {
        if self.token_idx.is_none() {
            let before = &self.buffer[..self.cursor];
            let start = before
                .rfind(|c: char| c.is_whitespace())
                .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
                .unwrap_or(0);
            let filter = &before[start..];

            let recent = engine.recent(pwd, 30);
            let mut seen = HashSet::new();
            let mut prefix_hits = Vec::new();
            let mut substr_hits = Vec::new();
            for item in &recent {
                for tok in item.command.split_whitespace().rev() {
                    if tok.is_empty() || tok == filter || !seen.insert(tok.to_string()) {
                        continue;
                    }
                    if filter.is_empty() || tok.starts_with(filter) {
                        prefix_hits.push(tok.to_string());
                    } else if tok.contains(filter) {
                        substr_hits.push(tok.to_string());
                    }
                }
            }
            prefix_hits.extend(substr_hits);
            if prefix_hits.is_empty() {
                return;
            }

            self.token_saved = filter.to_string();
            self.token_range = (start, self.cursor);
            self.token_candidates = prefix_hits;
            self.token_idx = Some(0);
        } else if let Some(idx) = self.token_idx {
            if idx + 1 < self.token_candidates.len() {
                self.token_idx = Some(idx + 1);
            }
        }

        if let Some(idx) = self.token_idx {
            if let Some(tok) = self.token_candidates.get(idx).cloned() {
                let (start, end) = self.token_range;
                let end = end.min(self.buffer.len());
                let start = start.min(end);
                self.buffer.replace_range(start..end, &tok);
                self.token_range = (start, start + tok.len());
                self.cursor = self.token_range.1;
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            }
        }
    }

    fn token_search_next(&mut self, engine: &Engine, pwd: &str) {
        let Some(idx) = self.token_idx else { return };
        if idx == 0 {
            let (start, end) = self.token_range;
            let end = end.min(self.buffer.len());
            let start = start.min(end);
            self.buffer.replace_range(start..end, &self.token_saved);
            self.cursor = start + self.token_saved.len();
            self.exit_token_search();
            self.refresh_suggestions(engine, pwd);
        } else {
            let next_idx = idx - 1;
            self.token_idx = Some(next_idx);
            if let Some(tok) = self.token_candidates.get(next_idx).cloned() {
                let (start, end) = self.token_range;
                let end = end.min(self.buffer.len());
                let start = start.min(end);
                self.buffer.replace_range(start..end, &tok);
                self.token_range = (start, start + tok.len());
                self.cursor = self.token_range.1;
                self.refresh_suggestions(engine, pwd);
            }
        }
    }

    fn exit_token_search(&mut self) {
        self.token_idx = None;
        self.token_candidates.clear();
        self.token_range = (0, 0);
        self.token_saved.clear();
    }

    /// Renderiza o buffer com syntax highlighting + ghost text + overlays abaixo do prompt.
    pub fn render<W: Write>(
        &mut self,
        out: &mut W,
        pwd: &str,
        show_ghost: bool,
    ) -> std::io::Result<()> {
        self.render_buf.clear();

        // Inicia Synchronized Output e posiciona logo após o prompt
        self.render_buf.push_str("\x1b[?2026h");
        if self.ever_scrolled_below {
            if self.last_cursor_row > 0 {
                let _ = write!(self.render_buf, "\x1b[{}A", self.last_cursor_row);
            }
            self.render_buf.push('\r');
            if self.prompt_col > 0 {
                let _ = write!(self.render_buf, "\x1b[{}C", self.prompt_col);
            }
            self.render_buf.push_str("\x1b[0J");
        } else {
            self.render_buf.push_str("\x1b8\x1b[0J");
        }

        // Buffer com syntax highlighting
        self.highlighter
            .highlight_into(&self.buffer, pwd, &mut self.render_buf);

        // Ghost text em cinza escuro (suprimido enquanto pager ou busca estiver aberta)
        let mut badge_count: Option<(usize, usize)> = None;
        let ghost_suffix: Option<&str> =
            if show_ghost && !self.pager.is_active() && !self.search_ui.is_active() {
                if let Some(sug) = self.suggestions.get(self.suggestion_idx) {
                    if let Some(suffix) = sug.command.strip_prefix(&self.buffer) {
                        if self.suggestions.len() > 1 {
                            badge_count = Some((self.suggestion_idx + 1, self.suggestions.len()));
                        }
                        Some(suffix)
                    } else if let Some(cand) = self.inline_candidates.get(self.inline_idx) {
                        if self.inline_candidates.len() > 1 {
                            badge_count = Some((self.inline_idx + 1, self.inline_candidates.len()));
                        }
                        Some(cand.ghost_suffix())
                    } else {
                        None
                    }
                } else if let Some(cand) = self.inline_candidates.get(self.inline_idx) {
                    if self.inline_candidates.len() > 1 {
                        badge_count = Some((self.inline_idx + 1, self.inline_candidates.len()));
                    }
                    Some(cand.ghost_suffix())
                } else {
                    None
                }
            } else {
                None
            };

        let mut badge_range: Option<(usize, usize)> = None;
        let sanitized_ghost = ghost_suffix.map(sanitize_ghost_suffix);
        if let Some(ref suffix) = sanitized_ghost {
            self.render_buf.push_str("\x1b[90m");
            self.render_buf.push_str(suffix);
            self.render_buf.push_str("\x1b[0m");
            if let Some((cur, total)) = badge_count {
                self.render_buf.push_str("\x1b[2;90m");
                let start = self.render_buf.len();
                let _ = write!(self.render_buf, " [{cur}/{total}]");
                let end = self.render_buf.len();
                badge_range = Some((start, end));
                self.render_buf.push_str("\x1b[0m");
            }
        }

        // Calcula geometria multi-linha / unicode-width
        let (before_row, before_col) = advance_cursor_pos(
            0,
            self.prompt_col,
            &self.buffer[..self.cursor],
            self.term_cols,
        );
        let (mut end_row, mut end_col) = advance_cursor_pos(
            before_row,
            before_col,
            &self.buffer[self.cursor..],
            self.term_cols,
        );
        if let Some(ref suffix) = sanitized_ghost {
            (end_row, end_col) = advance_cursor_pos(end_row, end_col, suffix, self.term_cols);
            if let Some((start, end)) = badge_range {
                (end_row, end_col) = advance_cursor_pos(
                    end_row,
                    end_col,
                    &self.render_buf[start..end],
                    self.term_cols,
                );
            }
        }
        let _ = end_col;

        let has_after_cursor = self.cursor < self.buffer.len()
            || sanitized_ghost
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            || badge_range.is_some();
        let (cur_row, cur_col) =
            normalize_cursor_target(before_row, before_col, has_after_cursor, self.term_cols);

        // Renderiza overlay ativo (SearchUi ou PagerState) abaixo da linha de comando
        let mut overlay_rows = 0usize;
        if self.search_ui.is_active() {
            self.render_buf.push_str("\r\n");
            self.search_ui
                .render_into(&mut self.render_buf, self.term_cols);
            overlay_rows = self.search_ui.rendered_row_count();
        } else if self.pager.is_active() {
            let rows = self.pager.rendered_row_count(self.term_cols);
            if rows > 0 {
                self.render_buf.push_str("\r\n");
                self.pager
                    .render_into(&mut self.render_buf, self.term_cols);
                overlay_rows = rows;
            }
        }

        let phys_end_row = end_row + overlay_rows;
        if phys_end_row > 0 {
            self.ever_scrolled_below = true;
        }

        // Reposiciona o cursor exatamente no offset `self.cursor`
        if !self.ever_scrolled_below && cur_row == 0 && phys_end_row == 0 {
            let width_before = self.buffer[..self.cursor].width();
            self.render_buf.push_str("\x1b8");
            if width_before > 0 {
                let _ = write!(self.render_buf, "\x1b[{width_before}C");
            }
        } else {
            let up = phys_end_row.saturating_sub(cur_row);
            if up > 0 {
                let _ = write!(self.render_buf, "\x1b[{up}A");
            }
            self.render_buf.push('\r');
            if cur_col > 0 {
                let _ = write!(self.render_buf, "\x1b[{cur_col}C");
            }
        }

        self.last_cursor_row = cur_row;

        // Fecha Synchronized Output
        self.render_buf.push_str("\x1b[?2026l");

        out.write_all(self.render_buf.as_bytes())?;
        out.flush()
    }
}

pub(crate) fn advance_cursor_pos(
    mut row: usize,
    mut col: usize,
    text: &str,
    term_cols: usize,
) -> (usize, usize) {
    if term_cols == 0 {
        return (row, col);
    }
    if col > term_cols {
        row += col / term_cols;
        col %= term_cols;
    }
    for ch in text.chars() {
        if ch == '\n' {
            row += 1;
            col = 0;
            continue;
        }
        if ch == '\r' {
            col = 0;
            continue;
        }
        let w = ch.width().unwrap_or(0);
        if w == 0 {
            continue;
        }
        if col + w > term_cols {
            row += 1;
            col = w.min(term_cols);
        } else {
            col += w;
        }
    }
    (row, col)
}

fn normalize_cursor_target(
    row: usize,
    col: usize,
    has_after_cursor: bool,
    term_cols: usize,
) -> (usize, usize) {
    if term_cols == 0 {
        return (row, col);
    }
    if col >= term_cols {
        if has_after_cursor {
            (row + 1, 0)
        } else {
            (row, term_cols - 1)
        }
    } else {
        (row, col)
    }
}

fn find_command_word_at_cursor(buffer: &str, cursor: usize) -> Option<(usize, usize)> {
    let cursor = cursor.min(buffer.len());
    if !buffer.is_char_boundary(cursor) {
        return None;
    }
    if cursor < buffer.len() && !buffer[cursor..].starts_with(char::is_whitespace) {
        return None;
    }
    let before = &buffer[..cursor];
    let word_start = before
        .rfind(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|'))
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    if word_start == cursor {
        return None;
    }

    let prefix = before[..word_start].trim_end();
    if prefix.is_empty()
        || prefix.ends_with(';')
        || prefix.ends_with("&&")
        || prefix.ends_with("||")
        || prefix.ends_with('|')
    {
        Some((word_start, cursor))
    } else {
        None
    }
}

fn sanitize_ghost_suffix(suffix: &str) -> Cow<'_, str> {
    if !suffix.chars().any(char::is_control) {
        return Cow::Borrowed(suffix);
    }
    let mut out = String::with_capacity(suffix.len());
    for ch in suffix.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn resolve_path_for_pwd_with_home(
    word: &str,
    pwd: &str,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if word == "~" {
        return home_dir.map(Path::to_path_buf);
    }
    if let Some(rest) = word.strip_prefix("~/") {
        return home_dir.map(|home| home.join(rest));
    }
    let p = Path::new(word);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(Path::new(pwd).join(p))
    }
}

fn shell_quote_tilde_safe(s: &str) -> String {
    if s == "~" {
        return "~".to_string();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return format!("~/{}", shell_quote(rest));
    }
    shell_quote(s)
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-' | b'+'))
    {
        return s.to_string();
    }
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

fn sanitize_pasted_text(text: &str) -> String {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
        } else if ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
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
    let before = &s[..idx.min(s.len())];
    let mut iter = before.char_indices().rev().peekable();
    // Pula espaços à esquerda
    while let Some(&(_, c)) = iter.peek() {
        if c.is_whitespace() {
            iter.next();
        } else {
            break;
        }
    }
    // Pula caracteres da palavra
    while let Some(&(_, c)) = iter.peek() {
        if !c.is_whitespace() && c != '/' {
            iter.next();
        } else {
            break;
        }
    }
    iter.peek().map(|&(i, c)| i + c.len_utf8()).unwrap_or(0)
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
    use super::{
        advance_cursor_pos, normalize_cursor_target, prev_word_boundary, EditorAction, LineEditor,
    };
    use gesh_engine::{config::EngineConfig, Engine, Suggestion, SuggestionSource};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::fs;
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "gesh-editor-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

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

    #[test]
    fn multiline_cursor_math_and_wide_utf8_render() {
        // 10-col terminal, prompt ends at col 4, emoji width 2
        assert_eq!(advance_cursor_pos(0, 4, "abcdef", 10), (0, 10));
        assert_eq!(normalize_cursor_target(0, 10, true, 10), (1, 0));
        assert_eq!(normalize_cursor_target(0, 10, false, 10), (0, 9));
        // Wide char at col 9 wraps to row 1 col 2
        assert_eq!(advance_cursor_pos(0, 9, "🦀", 10), (1, 2));

        let mut editor = LineEditor::new();
        editor.set_terminal_size(10, 24);
        editor.set_prompt_col(4);
        editor.buffer = "abcdef🦀xy".to_string();
        editor.cursor = "abcdef🦀".len(); // lands on (1, 2)

        let mut writer = CountingWriter::default();
        editor.render(&mut writer, "/", false).unwrap();
        let out = String::from_utf8(writer.buf).unwrap();
        // End is at row 1 col 4 ("xy"), cursor is at row 1 col 2 -> `\r\x1b[2C`
        assert!(out.ends_with("\r\x1b[2C\x1b[?2026l"));
    }

    #[test]
    fn empty_line_up_down_uses_recent() {
        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at("/proj", "cargo check", 100, 0);
        engine.record_at("/proj", "git status", 200, 0);

        let mut editor = LineEditor::new();
        editor.handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "git status");

        editor.handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "cargo check");

        editor.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "git status");

        editor.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "");
    }

    #[test]
    fn cascade_history_then_inline_path_completion() {
        let tmp = TempDir::new("cascade");
        fs::write(tmp.0.join("report_final.txt"), b"ok").unwrap();

        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at(tmp.path(), "cargo test", 100, 0);

        let mut editor = LineEditor::new();
        // History match wins first
        for ch in "cargo".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                tmp.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some(" test"));

        // Clear and type path with no history match -> cascade suggests inline path suffix
        editor.reset();
        for ch in "cat repo".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                tmp.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("rt_final.txt"));

        // Right arrow accepts inline path ghost text
        editor.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
        assert_eq!(editor.buffer, "cat report_final.txt");
    }

    #[test]
    fn abbreviation_expansion_with_placeholder_on_space_and_enter() {
        let mut cfg = EngineConfig::default();
        cfg.abbreviations
            .insert("gst".to_string(), "git status".to_string());
        cfg.abbreviations
            .insert("gc".to_string(), "git commit -m '{}'".to_string());
        let engine = Engine::in_memory(cfg);

        // Space after `gc` places cursor inside `{}`
        let mut editor = LineEditor::new();
        for ch in "gc ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                "/",
            );
        }
        assert_eq!(editor.buffer, "git commit -m ''");
        assert_eq!(editor.cursor, "git commit -m '".len());

        // Enter after `gst` expands before submitting
        editor.reset();
        for ch in "gst".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                "/",
            );
        }
        match editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            "/",
        ) {
            EditorAction::Submit(cmd) => assert_eq!(cmd, "git status"),
            _ => panic!("expected Submit"),
        }
    }

    #[test]
    fn token_search_alt_up_down_cycles_recent_tokens() {
        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at("/proj", "cat alpha.rs beta.rs", 100, 0);
        engine.record_at("/proj", "cargo test --release", 200, 0);

        let mut editor = LineEditor::new();
        for ch in "echo ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                "/proj",
            );
        }

        editor.handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "echo --release");

        editor.handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "echo test");

        editor.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "echo --release");

        editor.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
            &engine,
            "/proj",
        );
        assert_eq!(editor.buffer, "echo ");
    }

    #[test]
    fn auto_cd_and_suffix_aliases_are_opt_in() {
        let tmp = TempDir::new("autocd");
        fs::create_dir_all(tmp.0.join("sub dir")).unwrap();
        fs::write(tmp.0.join("main.rs"), b"fn main() {}").unwrap();

        // Off by default
        let default_engine = Engine::in_memory(EngineConfig::default());
        let mut editor = LineEditor::new();
        for ch in "sub dir".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &default_engine,
                tmp.path(),
            );
        }
        // Note: "sub dir" contains space anyway; test single-token dir `sub_dir`
        fs::create_dir_all(tmp.0.join("sub_dir")).unwrap();
        editor.reset();
        for ch in "sub_dir".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &default_engine,
                tmp.path(),
            );
        }
        match editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &default_engine,
            tmp.path(),
        ) {
            EditorAction::Submit(cmd) => assert_eq!(cmd, "sub_dir"),
            _ => panic!("expected Submit"),
        }

        // Enabled opt-in
        let mut cfg = EngineConfig {
            auto_cd: true,
            ..Default::default()
        };
        cfg.suffix_aliases
            .insert("rs".to_string(), "nvim".to_string());
        let opt_engine = Engine::in_memory(cfg);

        for ch in "sub_dir".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &opt_engine,
                tmp.path(),
            );
        }
        match editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &opt_engine,
            tmp.path(),
        ) {
            EditorAction::Submit(cmd) => assert_eq!(cmd, "cd -- sub_dir"),
            _ => panic!("expected Submit"),
        }

        for ch in "main.rs".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &opt_engine,
                tmp.path(),
            );
        }
        match editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &opt_engine,
            tmp.path(),
        ) {
            EditorAction::Submit(cmd) => assert_eq!(cmd, "nvim main.rs"),
            _ => panic!("expected Submit"),
        }
    }

    #[test]
    fn tab_pager_opens_navigates_and_accepts() {
        let tmp = TempDir::new("pager");
        fs::write(tmp.0.join("file_a.txt"), b"").unwrap();
        fs::write(tmp.0.join("file_b.txt"), b"").unwrap();

        let engine = Engine::in_memory(EngineConfig::default());
        let mut editor = LineEditor::new();
        for ch in "cat file_".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                tmp.path(),
            );
        }

        // Tab opens pager because already at LCP ("file_") with 2 candidates
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
        assert!(editor.pager.is_active());

        // Render shows pager below command line
        let mut writer = CountingWriter::default();
        editor.render(&mut writer, tmp.path(), true).unwrap();
        let out = String::from_utf8(writer.buf).unwrap();
        assert!(out.contains("file_a.txt"));
        assert!(out.contains("file_b.txt"));

        // Tab moves to second item, Enter accepts it into buffer
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
        editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            tmp.path(),
        );
        assert!(!editor.pager.is_active());
        assert_eq!(editor.buffer, "cat file_b.txt ");
    }

    #[test]
    fn ctrl_r_search_overlay_and_markov_prev_cmd_integration() {
        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at_with_prev("/proj", Some("git add -A"), "git commit -m fix", 100, 0);
        engine.record_at_with_prev("/proj", Some("ls"), "git status", 100, 0);

        let mut editor = LineEditor::new();
        editor.set_prev_cmd(Some("git add -A".to_string()));
        for ch in "git ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                "/proj",
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("commit -m fix"));

        // Ctrl+R opens interactive search overlay, renders below prompt, and Enter accepts
        editor.reset();
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &engine,
            "/proj",
        );
        assert!(editor.search_ui.is_active());
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            &engine,
            "/proj",
        );
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
            &engine,
            "/proj",
        );

        let mut writer = CountingWriter::default();
        editor.render(&mut writer, "/proj", true).unwrap();
        let out = String::from_utf8(writer.buf).unwrap();
        assert!(out.contains("busca>"));
        assert!(out.contains("co"));
        assert!(out.contains("git commit -m fix"));

        editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            "/proj",
        );
        assert!(!editor.search_ui.is_active());
        assert_eq!(editor.buffer, "git commit -m fix");
    }

    #[test]
    fn strict_dir_with_stack_command_fallback_suggests_cargo_over_global_cat() {
        let global_dir = TempDir::new("global_other");
        let rust_dir = TempDir::new("fresh_rust");
        fs::write(rust_dir.0.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        fs::create_dir_all(rust_dir.0.join("src")).unwrap();

        let mut engine = Engine::in_memory(EngineConfig::default()); // strict_dir = true
        engine.record_at(global_dir.path(), "cat /etc/fstab", 100, 0);

        let mut editor = LineEditor::new();
        editor.add_shell_commands(["cargo", "cat"]);

        for ch in "ca".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                rust_dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("rgo"));

        // Tab accepts `cargo` rather than path-completing `Cargo.toml`.
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            rust_dir.path(),
        );
        assert_eq!(editor.buffer, "cargo");

        // Right arrow also accepts inline command fallback.
        editor.reset();
        for ch in "ca".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                rust_dir.path(),
            );
        }
        editor.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &engine,
            rust_dir.path(),
        );
        assert_eq!(editor.buffer, "cargo");

        // `cd ` still cascades to local path completion (`src/`).
        editor.reset();
        for ch in "cd s".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                rust_dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("rc/"));
    }

    #[test]
    fn empty_space_after_cat_and_cd_shows_context_filtered_inline_paths_and_badge() {
        let dir = TempDir::new("inline_badge");
        fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
        fs::write(dir.0.join("Cargo.toml"), b"").unwrap();
        fs::write(dir.0.join("README.md"), b"").unwrap();
        fs::create_dir_all(dir.0.join("bindings")).unwrap();
        fs::create_dir_all(dir.0.join("crates")).unwrap();

        let engine = Engine::in_memory(EngineConfig::default());
        let mut editor = LineEditor::new();
        editor.add_shell_commands(["cargo", "cat"]);

        // 1) `cat ` suggests files only (`Cargo.lock`, `Cargo.toml`, `README.md`) with `[1/3]`.
        for ch in "cat ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("Cargo.lock"));
        let mut writer = CountingWriter::default();
        editor.render(&mut writer, dir.path(), true).unwrap();
        let out = String::from_utf8_lossy(&writer.buf);
        assert!(out.contains("Cargo.lock"));
        assert!(out.contains(" [1/3]"));

        // Alt+N cycles to `Cargo.toml` (`[2/3]`), and Tab after cycling accepts `Cargo.toml`.
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.current_ghost_suffix(), Some("Cargo.toml"));
        writer.buf.clear();
        editor.render(&mut writer, dir.path(), true).unwrap();
        let out2 = String::from_utf8_lossy(&writer.buf);
        assert!(out2.contains(" [2/3]"));

        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.buffer, "cat Cargo.toml");

        // 2) `cd ` suggests dirs only (`bindings/`, `crates/`) with `[1/2]` and cycles via Alt+N/Alt+P.
        editor.reset();
        for ch in "cd ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("bindings/"));
        writer.buf.clear();
        editor.render(&mut writer, dir.path(), true).unwrap();
        assert!(String::from_utf8_lossy(&writer.buf).contains(" [1/2]"));

        editor.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.current_ghost_suffix(), Some("crates/"));
        editor.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.current_ghost_suffix(), Some("bindings/"));

        // 3) `ca` in Rust dir shows `rgo` + `[1/N]` badge, and Alt+N cycles to another `ca*` command (`cat`).
        editor.reset();
        for ch in "ca".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("rgo"));
        assert!(editor.inline_candidates.len() >= 2);
        writer.buf.clear();
        editor.render(&mut writer, dir.path(), true).unwrap();
        assert!(String::from_utf8_lossy(&writer.buf).contains(" [1/"));

        editor.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.current_ghost_suffix(), Some("t"));

        // 4) Smart-case `cat r` shows `EADME.md` and Right arrow replaces `r` with `README.md`.
        editor.reset();
        for ch in "cat r".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("EADME.md"));
        editor.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.buffer, "cat README.md");
    }

    #[test]
    fn double_tab_after_tree_accept_reverts_and_opens_file_pager() {
        let dir = TempDir::new("double_tab");
        fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
        fs::write(dir.0.join("Cargo.toml"), b"").unwrap();
        fs::write(dir.0.join("README.md"), b"").unwrap();
        fs::create_dir_all(dir.0.join("crates")).unwrap();

        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at(dir.path(), "cat README.md", 100, 0);

        let mut editor = LineEditor::new();
        for ch in "cat ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("README.md"));

        // 1st Tab accepts the history suggestion.
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.buffer, "cat README.md");
        assert!(!editor.pager.is_active());

        // Quick 2nd Tab reverts to `"cat "` and opens the interactive file pager.
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.buffer, "cat ");
        assert!(editor.pager.is_active());
        let displays: Vec<&str> = editor
            .pager
            .candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays, vec!["Cargo.lock", "Cargo.toml", "README.md", "crates/"]);

        // Tab selects `Cargo.toml`, Enter accepts it into buffer.
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        assert!(!editor.pager.is_active());
        assert_eq!(editor.buffer, "cat Cargo.toml ");
    }

    #[test]
    fn double_tab_expired_window_does_not_revert() {
        let dir = TempDir::new("double_tab_expired");
        fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
        fs::write(dir.0.join("README.md"), b"").unwrap();

        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at(dir.path(), "cat README.md", 100, 0);

        let mut editor = LineEditor::new();
        for ch in "cat ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.buffer, "cat README.md");

        // Age the snapshot past DOUBLE_TAB_WINDOW (500ms).
        editor.last_tab_accept.as_mut().unwrap().accepted_at -=
            std::time::Duration::from_secs(1);

        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        // Normal Tab adds trailing space for the already-accepted unique file, without reverting to `"cat "` or opening pager.
        assert_eq!(editor.buffer, "cat README.md ");
        assert!(!editor.pager.is_active());
    }

    #[test]
    fn shift_tab_opens_file_pager_directly_bypassing_tree_suggestion() {
        let dir = TempDir::new("shift_tab_pager");
        fs::write(dir.0.join("Cargo.lock"), b"").unwrap();
        fs::write(dir.0.join("Cargo.toml"), b"").unwrap();
        fs::write(dir.0.join("README.md"), b"").unwrap();

        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at(dir.path(), "cat README.md", 100, 0);

        let mut editor = LineEditor::new();
        for ch in "cat ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some("README.md"));

        editor.handle_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &engine,
            dir.path(),
        );
        assert_eq!(editor.buffer, "cat ");
        assert!(editor.pager.is_active());
        let displays: Vec<&str> = editor
            .pager
            .candidates()
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(displays, vec!["Cargo.lock", "Cargo.toml", "README.md"]);
    }

    #[test]
    fn update_shell_path_and_load_env_inline_ghost_work_in_editor() {
        let dir = TempDir::new("editor_env_path");
        let bin_dir = dir.0.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("gesh_editor_dyn_tool"), b"#!/bin/sh\n").unwrap();
        fs::write(dir.0.join(".env"), b"FOO=bar\n").unwrap();
        fs::write(dir.0.join("notes.txt"), b"hi\n").unwrap();

        let engine = Engine::in_memory(EngineConfig::default());
        let mut editor = LineEditor::new();
        editor.update_shell_path(bin_dir.to_str().unwrap());

        for ch in "gesh_editor_dyn_tool".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        let mut writer = CountingWriter::default();
        editor.render(&mut writer, dir.path(), true).unwrap();
        let out = String::from_utf8_lossy(&writer.buf);
        assert!(out.contains("\x1b[32mgesh_editor_dyn_tool\x1b[0m"));

        editor.reset();
        for ch in "load_env ".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        assert_eq!(editor.current_ghost_suffix(), Some(".env"));
    }

    #[test]
    fn bracketed_paste_sanitizes_newlines_without_submitting() {
        let dir = TempDir::new("paste");
        fs::write(dir.0.join("file_a.txt"), b"").unwrap();
        fs::write(dir.0.join("file_b.txt"), b"").unwrap();

        let engine = Engine::in_memory(EngineConfig::default());
        let mut editor = LineEditor::new();

        // Open pager first to ensure paste dismisses it cleanly
        for ch in "cat file_".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        editor.handle_key(
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            &engine,
            dir.path(),
        );
        assert!(editor.pager.is_active());

        editor.reset();
        editor.handle_paste("echo oi\nrm -rf /\n", &engine, dir.path());
        assert_eq!(editor.buffer, "echo oi rm -rf /");
        assert_eq!(editor.cursor, "echo oi rm -rf /".len());
        assert!(!editor.pager.is_active());

        // Also test CRLF / CR normalization inside an existing buffer
        editor.reset();
        for ch in "prefix  suffix".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                dir.path(),
            );
        }
        editor.cursor = "prefix ".len();
        editor.handle_paste("a\r\nb\rc\r\n", &engine, dir.path());
        assert_eq!(editor.buffer, "prefix a b c suffix");
        assert_eq!(editor.cursor, "prefix a b c".len());
    }

    #[test]
    fn suffix_alias_prefixes_dash_filenames_to_prevent_flag_injection() {
        let tmp = TempDir::new("suffix_dash");
        fs::write(tmp.0.join("-uNONE.rs"), b"fn main() {}").unwrap();
        fs::write(tmp.0.join("-a$b.rs"), b"fn main() {}").unwrap();

        let mut cfg = EngineConfig::default();
        cfg.suffix_aliases
            .insert("rs".to_string(), "nvim".to_string());
        let engine = Engine::in_memory(cfg);
        let mut editor = LineEditor::new();

        for ch in "-uNONE.rs".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                tmp.path(),
            );
        }
        match editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            tmp.path(),
        ) {
            EditorAction::Submit(cmd) => assert_eq!(cmd, "nvim ./-uNONE.rs"),
            _ => panic!("expected Submit"),
        }

        for ch in "-a$b.rs".chars() {
            editor.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &engine,
                tmp.path(),
            );
        }
        match editor.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &engine,
            tmp.path(),
        ) {
            EditorAction::Submit(cmd) => assert_eq!(cmd, "nvim './-a$b.rs'"),
            _ => panic!("expected Submit"),
        }
    }

    #[test]
    fn prev_word_boundary_handles_ascii_paths_and_unicode() {
        assert_eq!(prev_word_boundary("", 0), 0);
        assert_eq!(prev_word_boundary("   \t ", 5), 0);
        assert_eq!(prev_word_boundary("hello", 5), 0);
        assert_eq!(prev_word_boundary("  hello  ", 9), 2);
        assert_eq!(prev_word_boundary("git commit -m", 13), 11);
        assert_eq!(prev_word_boundary("git commit -m", 11), 4);
        assert_eq!(prev_word_boundary("cat src/main.rs", 15), 8);
        assert_eq!(prev_word_boundary("cat src/", 8), 8);

        let uni = "café ação";
        let space_end = "café ".len();
        assert_eq!(prev_word_boundary(uni, uni.len()), space_end);
        assert_eq!(prev_word_boundary(uni, space_end), 0);

        let emojis = "🦀 🐍";
        let after_first = "🦀 ".len();
        assert_eq!(prev_word_boundary(emojis, emojis.len()), after_first);
        assert_eq!(prev_word_boundary(emojis, after_first), 0);

        let uni_path = "dir/ação";
        assert_eq!(prev_word_boundary(uni_path, uni_path.len()), "dir/".len());
    }

    #[test]
    fn render_sanitizes_ghost_suffix_control_chars_and_keeps_cursor_geometry_exact() {
        let mut editor = LineEditor::new();
        editor.set_terminal_size(12, 24);
        editor.set_prompt_col(0);
        editor.buffer = "echo ".to_string();
        editor.cursor = editor.buffer.len();
        editor.suggestions = vec![Suggestion {
            command: "echo \x1b[31m123456\x07\x7f\u{009b}\n!".to_string(),
            score: 10.0,
            count: 1,
            last_used: 100,
            source: SuggestionSource::ExactDir,
        }];
        editor.suggestion_idx = 0;

        let mut writer = CountingWriter::default();
        editor.render(&mut writer, "/", true).unwrap();
        let out = String::from_utf8(writer.buf).unwrap();

        // Sanitized ghost suffix: "[31m123456 !" (12 cols), zero raw \x1b[31m / \x07 / \x7f / C1 / \n
        assert!(!out.contains("\x1b[31m"));
        assert!(!out.contains('\x07'));
        assert!(!out.contains('\x7f'));
        assert!(!out.contains('\u{009b}'));
        assert!(out.contains("\x1b[90m[31m123456 !\x1b[0m"));

        // "echo " (5 cols) + "[31m123456 !" (12 cols) = 17 cols on 12-col terminal -> ends at row 1, col 5.
        // Cursor is at row 0, col 5 -> must move up 1 row (`\x1b[1A`) and to col 5 (`\r\x1b[5C`).
        assert!(out.ends_with("\x1b[1A\r\x1b[5C\x1b[?2026l"));
    }

    #[test]
    fn refresh_suggestions_reuses_inline_candidates_capacity() {
        let engine = Engine::in_memory(EngineConfig::default());
        let mut editor = LineEditor::new();
        editor.add_shell_commands(["mycustomcmda", "mycustomcmdb", "mycustomcmdc"]);

        editor.buffer = "mycus".to_string();
        editor.cursor = editor.buffer.len();
        editor.refresh_suggestions(&engine, "/");
        assert_eq!(editor.inline_candidates.len(), 3);
        assert_eq!(editor.current_ghost_suffix(), Some("tomcmda"));

        let cap_before = editor.inline_candidates.capacity();
        let ptr_before = editor.inline_candidates.as_ptr();

        editor.buffer.push('t');
        editor.cursor = editor.buffer.len();
        editor.refresh_suggestions(&engine, "/");
        assert_eq!(editor.inline_candidates.len(), 3);
        assert_eq!(editor.current_ghost_suffix(), Some("omcmda"));
        assert_eq!(editor.inline_candidates.capacity(), cap_before);
        assert_eq!(editor.inline_candidates.as_ptr(), ptr_before);
    }
}

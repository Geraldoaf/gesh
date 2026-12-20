use super::text::{
    find_command_word_at_cursor, next_char_boundary, next_word_boundary, prev_char_boundary,
    prev_word_boundary, quote_completed_path, resolve_path_for_pwd_with_home, sanitize_buffer_view,
    sanitize_pasted_text, shell_quote_tilde_safe,
};
use super::{EditorAction, LineEditor, TabAcceptSnapshot, DOUBLE_TAB_WINDOW};
use crate::completion::complete_path_detailed_with_home;
use crate::correct::{suggest_correction, CorrectionAction};
use crate::pager::PagerAction;
use crate::search_ui::SearchAction;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gesh_engine::Engine;
use std::borrow::Cow;
use std::path::Path;
use std::time::Instant;

impl LineEditor {
    /// Insere texto colado via *bracketed paste* sem executar quebras de linha acidentalmente.
    pub fn handle_paste(&mut self, text: &str, engine: &Engine, pwd: &str) {
        self.pager.cancel();
        self.search_ui.cancel();
        self.correction_prompt.cancel();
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
    pub fn handle_key(&mut self, key: KeyEvent, engine: &Engine, pwd: &str) -> EditorAction {
        if let Some(action) = self.handle_overlay_key(key, engine, pwd) {
            return action;
        }

        if !matches!(key.code, KeyCode::Tab) {
            self.last_tab_accept = None;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        if let KeyCode::Char(c) = key.code {
            if crate::pty::keys::is_altgr_char(c, ctrl, alt) {
                self.exit_token_search();
                self.buffer.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
                return EditorAction::Continue;
            }
        }

        if ctrl {
            if let Some(action) = self.handle_ctrl_key(key.code, engine, pwd) {
                return action;
            }
        }
        if alt && self.handle_alt_key(key.code, engine, pwd) {
            return EditorAction::Continue;
        }

        match key.code {
            KeyCode::Enter if shift => {
                self.insert_newline(engine, pwd);
            }
            KeyCode::Enter => {
                self.try_expand_abbreviation(engine, false);
                let rewritten = self.apply_submit_rewrites(engine, pwd);
                let was_rewritten = rewritten != self.buffer;
                let line = sanitize_buffer_view(&rewritten, usize::MAX).0.into_owned();
                if engine.config().correct_commands && !was_rewritten {
                    if let Some(correction) =
                        suggest_correction(&line, pwd, &self.highlighter, engine)
                    {
                        self.correction_prompt.open(correction);
                        return EditorAction::Continue;
                    }
                }
                self.reset();
                return EditorAction::Submit(line);
            }
            KeyCode::Home => {
                self.exit_token_search();
                self.cursor = 0;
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
                self.open_pager_menu(pwd);
            }
            KeyCode::Tab if shift => {
                self.last_tab_accept = None;
                self.open_pager_menu(pwd);
            }
            KeyCode::Tab => {
                self.handle_tab_key(engine, pwd);
            }
            // Seta direita: move cursor ou aceita sugestão se estiver no fim da linha
            KeyCode::Right if !ctrl => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = next_char_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Left if !ctrl => {
                self.exit_token_search();
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.buffer, self.cursor);
                }
            }
            // Histórico com ↑ / ↓ (linha vazia usa `engine.recent`)
            KeyCode::Up if !alt => {
                self.exit_token_search();
                self.history_prev(engine, pwd);
            }
            KeyCode::Down if !alt => {
                self.exit_token_search();
                self.history_next(engine, pwd);
            }
            KeyCode::Backspace if !alt => {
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

    fn handle_overlay_key(
        &mut self,
        key: KeyEvent,
        engine: &Engine,
        pwd: &str,
    ) -> Option<EditorAction> {
        if self.correction_prompt.is_active() {
            match self.correction_prompt.handle_key(key) {
                CorrectionAction::Accept(cmd) | CorrectionAction::RunOriginal(cmd) => {
                    self.reset();
                    return Some(EditorAction::Submit(cmd));
                }
                CorrectionAction::Edit(cmd) => {
                    self.buffer = cmd;
                    self.cursor = self.buffer.len();
                    self.exit_history_nav();
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                    return Some(EditorAction::Continue);
                }
                CorrectionAction::Cancel | CorrectionAction::Continue => {
                    return Some(EditorAction::Continue);
                }
            }
        }

        if self.search_ui.is_active() {
            match self.search_ui.handle_key(key, engine, pwd) {
                SearchAction::Continue | SearchAction::Cancel => {
                    return Some(EditorAction::Continue)
                }
                SearchAction::Accept(cmd) => {
                    self.buffer = cmd;
                    self.cursor = self.buffer.len();
                    self.exit_history_nav();
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                    return Some(EditorAction::Continue);
                }
            }
        }

        if self.pager.is_active() {
            let (start, end) = self.pager.token_range();
            let (is_dir, is_cmd, is_flag) = self
                .pager
                .selected_candidate()
                .map_or((false, false, false), |c| {
                    (c.is_dir, c.is_command, c.is_flag)
                });
            match self.pager.handle_key(key, self.term_cols) {
                PagerAction::Continue | PagerAction::Cancel => return Some(EditorAction::Continue),
                PagerAction::Accept(mut rep) => {
                    if !is_cmd && !is_flag {
                        rep = quote_completed_path(&rep);
                    }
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
                    return Some(EditorAction::Continue);
                }
                PagerAction::Dismiss => {
                    self.pager.cancel();
                }
            }
        }

        None
    }

    fn handle_ctrl_key(
        &mut self,
        code: KeyCode,
        engine: &Engine,
        pwd: &str,
    ) -> Option<EditorAction> {
        match code {
            KeyCode::Char('r') => {
                self.exit_token_search();
                self.search_ui.open(&self.buffer, engine, pwd);
            }
            KeyCode::Char('c') => {
                self.reset();
                return Some(EditorAction::Interrupt);
            }
            KeyCode::Char('d') => {
                if self.buffer.is_empty() {
                    return Some(EditorAction::Eof);
                }
                // readline `delete-char-or-exit`: apaga o caractere à direita quando
                // existe; no fim de linha não vazia é no-op explícito por paridade com o Bash.
                if self.cursor < self.buffer.len() {
                    let next = next_char_boundary(&self.buffer, self.cursor);
                    self.buffer.drain(self.cursor..next);
                    self.exit_history_nav();
                    self.exit_token_search();
                    self.refresh_suggestions(engine, pwd);
                }
            }
            KeyCode::Char('j') => {
                self.insert_newline(engine, pwd);
            }
            KeyCode::Char('l') => {
                // Preserva o buffer e o cursor em edição (comportamento padrão do Readline/Bash)
                self.pager.cancel();
                self.search_ui.cancel();
                self.ever_scrolled_below = false;
                self.last_cursor_row = 0;
                return Some(EditorAction::ClearScreen);
            }
            KeyCode::Char('b') => {
                self.exit_token_search();
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Char('f') => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = next_char_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Char('a') => {
                self.exit_token_search();
                self.cursor = 0;
            }
            KeyCode::Char('e') => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_full_suggestion(engine, pwd);
                } else {
                    self.cursor = self.buffer.len();
                }
            }
            KeyCode::Right => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_next_word(engine, pwd);
                } else {
                    self.cursor = next_word_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Left => {
                self.exit_token_search();
                self.cursor = prev_word_boundary(&self.buffer, self.cursor);
            }
            KeyCode::Char('w') => {
                self.delete_prev_word(engine, pwd);
            }
            KeyCode::Char('u') => {
                self.buffer.drain(..self.cursor);
                self.cursor = 0;
                self.exit_history_nav();
                self.exit_token_search();
                self.refresh_suggestions(engine, pwd);
            }
            KeyCode::Char('k') => {
                self.buffer.truncate(self.cursor);
                self.exit_history_nav();
                self.exit_token_search();
                self.refresh_suggestions(engine, pwd);
            }
            _ => return None,
        }
        Some(EditorAction::Continue)
    }

    fn handle_alt_key(&mut self, code: KeyCode, engine: &Engine, pwd: &str) -> bool {
        match code {
            KeyCode::Char('n') => {
                if !self.suggestions.is_empty() {
                    self.suggestion_idx = (self.suggestion_idx + 1) % self.suggestions.len();
                } else if self.inline_candidates.len() > 1 {
                    self.inline_idx = (self.inline_idx + 1) % self.inline_candidates.len();
                    self.inline_cycled = true;
                }
            }
            KeyCode::Char('p') => {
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
            KeyCode::Up => self.token_search_prev(engine, pwd),
            KeyCode::Down => self.token_search_next(engine, pwd),
            KeyCode::Char('f') => {
                self.exit_token_search();
                if self.cursor == self.buffer.len() {
                    self.accept_next_word(engine, pwd);
                } else {
                    self.cursor = next_word_boundary(&self.buffer, self.cursor);
                }
            }
            KeyCode::Char('b') => {
                self.exit_token_search();
                self.cursor = prev_word_boundary(&self.buffer, self.cursor);
            }
            KeyCode::Backspace => self.delete_prev_word(engine, pwd),
            _ => return false,
        }
        true
    }

    fn delete_prev_word(&mut self, engine: &Engine, pwd: &str) {
        let prev = prev_word_boundary(&self.buffer, self.cursor);
        self.buffer.drain(prev..self.cursor);
        self.cursor = prev;
        self.exit_history_nav();
        self.exit_token_search();
        self.refresh_suggestions(engine, pwd);
    }

    fn open_pager_menu(&mut self, pwd: &str) {
        self.exit_token_search();
        let buffer = self.buffer.clone();
        let cursor = self.cursor;
        if let Some((candidates, token_start)) =
            self.gather_pager_candidates(&buffer, cursor, pwd, false)
        {
            self.pager.open(candidates, token_start, cursor);
        }
    }

    fn handle_tab_key(&mut self, engine: &Engine, pwd: &str) {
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
                        let cand = &candidates[0];
                        let preview_rep = if cand.is_command || cand.is_flag {
                            cand.replacement.clone()
                        } else {
                            quote_completed_path(&cand.replacement)
                        };
                        preview.replace_range(start..end, &preview_rep);
                        preview != snap.accepted_buffer
                            && format!("{preview} ") != snap.accepted_buffer
                    };
                    if should_open {
                        self.buffer = snap.prev_buffer;
                        self.cursor = snap.prev_cursor.min(self.buffer.len());
                        self.refresh_suggestions(engine, pwd);
                        self.pager.open(candidates, token_start, self.cursor);
                        return;
                    }
                }
            }
        }

        let cursor_at_end = self.cursor == self.buffer.len();
        let has_tree_prefix = cursor_at_end
            && self
                .suggestions
                .get(self.suggestion_idx)
                .and_then(|s| s.command.strip_prefix(&self.buffer))
                .is_some();
        let accept_inline = cursor_at_end
            && self
                .inline_candidates
                .get(self.inline_idx)
                .is_some_and(|c| c.is_command || c.is_flag || self.inline_cycled);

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
        } else if let Some((token_start, flags)) =
            self.flag_completions
                .complete_flags(&self.buffer, self.cursor, 64)
        {
            if flags.len() == 1 {
                let mut rep = flags[0].flag.clone();
                rep.push(' ');
                self.buffer.replace_range(token_start..self.cursor, &rep);
                self.cursor = token_start + rep.len();
                self.exit_history_nav();
                self.refresh_suggestions(engine, pwd);
            } else {
                let cands = flags
                    .into_iter()
                    .map(|f| crate::completion::PathCandidate {
                        display: f.flag.clone(),
                        replacement: f.flag,
                        is_dir: false,
                        is_command: false,
                        is_flag: true,
                        description: f.description,
                    })
                    .collect();
                self.pager.open(cands, token_start, self.cursor);
            }
        } else if let Some(res) = complete_path_detailed_with_home(
            &self.buffer,
            self.cursor,
            pwd,
            self.home_dir.as_deref().and_then(|p| p.to_str()),
        ) {
            if res.candidates.len() == 1 {
                let cand = &res.candidates[0];
                let mut rep = quote_completed_path(&cand.replacement);
                if !cand.is_dir {
                    rep.push(' ');
                }
                self.buffer
                    .replace_range(res.token_start..self.cursor, &rep);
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
                self.pager
                    .open(res.candidates, res.token_start, self.cursor);
            }
        } else if cursor_at_end && self.suggestions.get(self.suggestion_idx).is_some() {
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

    fn insert_newline(&mut self, engine: &Engine, pwd: &str) {
        self.exit_token_search();
        self.buffer.insert(self.cursor, '\n');
        self.cursor += 1;
        self.exit_history_nav();
        self.refresh_suggestions(engine, pwd);
    }
}

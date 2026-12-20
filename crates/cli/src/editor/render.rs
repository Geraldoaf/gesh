use super::text::{find_command_word_at_cursor, sanitize_buffer_view, sanitize_ghost_suffix};
use super::{GhostSuffix, InlineCandidate, LineEditor};
use crate::completion::suggest_inline_paths_with_home;
use gesh_engine::{Engine, Suggestion};
use std::fmt::Write as _;
use std::io::Write;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

impl LineEditor {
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
            let safe_line = sanitize_buffer_view(line, line.len()).0;
            let start = self.render_buf.len();
            if highlight {
                self.highlighter
                    .highlight_into(safe_line.as_ref(), pwd, &mut self.render_buf);
            } else {
                self.render_buf.push_str(safe_line.as_ref());
            }
            expand_lf_to_crlf_in_place(&mut self.render_buf, start);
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
                        self.inline_candidates.extend(cmds.into_iter().map(|cmd| {
                            InlineCandidate {
                                token_start: start,
                                ghost_suffix: GhostSuffix::FromReplacement(prefix_len),
                                replacement: cmd,
                                is_command: true,
                                is_flag: false,
                            }
                        }));
                        return;
                    }
                }
            }
            if let Some((token_start, flags)) =
                self.flag_completions
                    .complete_flags(&self.buffer, self.cursor, max)
            {
                let prefix_len = self.cursor.saturating_sub(token_start);
                self.inline_candidates
                    .extend(flags.into_iter().map(|spec| InlineCandidate {
                        token_start,
                        ghost_suffix: GhostSuffix::FromReplacement(prefix_len),
                        replacement: spec.flag,
                        is_command: false,
                        is_flag: true,
                    }));
                return;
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
                    is_flag: false,
                }),
            );
        }
    }

    pub(super) fn ghost_suffix_from<'a>(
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
    pub(super) fn current_ghost_suffix(&self) -> Option<&str> {
        if self.cursor != self.buffer.len() {
            return None;
        }
        Self::ghost_suffix_from(
            &self.suggestions,
            self.suggestion_idx,
            &self.inline_candidates,
            self.inline_idx,
            &self.buffer,
        )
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

        // Buffer com syntax highlighting — visão sanitizada: ESC/OSC/CSI/C1
        // colados nunca são reemitidos ao terminal (mesma regra do ghost text)
        let (view, view_cursor) = sanitize_buffer_view(&self.buffer, self.cursor);
        let hl_start = self.render_buf.len();
        self.highlighter
            .highlight_into(view.as_ref(), pwd, &mut self.render_buf);
        expand_lf_to_crlf_in_place(&mut self.render_buf, hl_start);

        // Ghost text em cinza escuro (suprimido fora do fim da linha ou com overlay aberto)
        let mut badge_count: Option<(usize, usize)> = None;
        let ghost_suffix: Option<&str> = if show_ghost
            && self.cursor == self.buffer.len()
            && !self.correction_prompt.is_active()
            && !self.pager.is_active()
            && !self.search_ui.is_active()
        {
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
        let (before_row, before_col) =
            advance_cursor_pos(0, self.prompt_col, &view[..view_cursor], self.term_cols);
        let (mut end_row, mut end_col) =
            advance_cursor_pos(before_row, before_col, &view[view_cursor..], self.term_cols);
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

        let has_after_cursor = view_cursor < view.len()
            || sanitized_ghost.as_deref().is_some_and(|s| !s.is_empty())
            || badge_range.is_some();
        let (cur_row, cur_col) =
            normalize_cursor_target(before_row, before_col, has_after_cursor, self.term_cols);

        // Renderiza overlay ativo (CorrectionPrompt, SearchUi ou PagerState) abaixo da linha de comando
        let mut overlay_rows = 0usize;
        if self.correction_prompt.is_active() {
            self.render_buf.push_str("\r\n");
            self.correction_prompt
                .render_into(&mut self.render_buf, self.term_cols);
            overlay_rows = self.correction_prompt.rendered_row_count();
        } else if self.search_ui.is_active() {
            self.render_buf.push_str("\r\n");
            self.search_ui
                .render_into(&mut self.render_buf, self.term_cols);
            overlay_rows = self.search_ui.rendered_row_count();
        } else if self.pager.is_active() {
            let rows = self.pager.rendered_row_count(self.term_cols);
            if rows > 0 {
                self.render_buf.push_str("\r\n");
                self.pager.render_into(&mut self.render_buf, self.term_cols);
                overlay_rows = rows;
            }
        }

        let phys_end_row = end_row + overlay_rows;
        if phys_end_row > 0 {
            self.ever_scrolled_below = true;
        }

        // Reposiciona o cursor exatamente no offset `self.cursor`
        if !self.ever_scrolled_below && cur_row == 0 && phys_end_row == 0 {
            let width_before = view[..view_cursor].width();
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

pub(super) fn normalize_cursor_target(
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

/// Em raw mode (`~OPOST`), `\n` puro move o cursor para baixo sem retornar à coluna 0.
/// Converte `\n` para `\r\n` no trecho recém-adicionado a `buf` a partir de `start`.
fn expand_lf_to_crlf_in_place(buf: &mut String, start: usize) {
    if !buf[start..].contains('\n') {
        return;
    }
    let tail = buf.split_off(start);
    buf.reserve(tail.len() + 4);
    for ch in tail.chars() {
        if ch == '\n' {
            buf.push_str("\r\n");
        } else {
            buf.push(ch);
        }
    }
}

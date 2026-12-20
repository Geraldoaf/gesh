mod input;
mod nav;
mod render;
#[cfg(test)]
mod tests;
mod text;

use crate::correct::CorrectionPrompt;
use crate::flag_completion::FlagCompletionStore;
use crate::highlight::Highlighter;
use crate::pager::PagerState;
use crate::search_ui::SearchUi;
use gesh_engine::Suggestion;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(super) const DOUBLE_TAB_WINDOW: Duration = Duration::from_millis(500);

pub(super) struct TabAcceptSnapshot {
    pub(super) accepted_at: Instant,
    pub(super) prev_buffer: String,
    pub(super) prev_cursor: usize,
    pub(super) accepted_buffer: String,
    pub(super) was_command: bool,
}

/// Ação retornada pelo editor ao PTY wrapper após processar uma tecla.
#[derive(Debug, PartialEq, Eq)]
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
pub(super) enum GhostSuffix {
    FromReplacement(usize),
    Owned(String),
}

#[derive(Debug, Clone)]
pub(super) struct InlineCandidate {
    token_start: usize,
    pub(super) replacement: String,
    ghost_suffix: GhostSuffix,
    pub(super) is_command: bool,
    pub(super) is_flag: bool,
}

impl InlineCandidate {
    pub(super) fn ghost_suffix(&self) -> &str {
        match &self.ghost_suffix {
            GhostSuffix::FromReplacement(offset) => &self.replacement[*offset..],
            GhostSuffix::Owned(s) => s.as_str(),
        }
    }
}

pub struct LineEditor {
    pub(super) buffer: String,
    /// Posição do cursor em bytes (sempre em fronteira UTF-8).
    pub(super) cursor: usize,
    pub(super) suggestions: Vec<Suggestion>,
    pub(super) suggestion_idx: usize,
    pub(super) inline_candidates: Vec<InlineCandidate>,
    pub(super) inline_idx: usize,
    pub(super) inline_cycled: bool,
    pub(super) last_tab_accept: Option<TabAcceptSnapshot>,
    pub(super) prev_cmd: Option<String>,
    /// Navegação de histórico com ↑/↓.
    pub(super) history_candidates: Vec<String>,
    pub(super) history_idx: Option<usize>,
    pub(super) saved_draft: String,
    /// Navegação de tokens com Alt+↑/↓.
    pub(super) token_candidates: Vec<String>,
    pub(super) token_idx: Option<usize>,
    pub(super) token_range: (usize, usize),
    pub(super) token_saved: String,
    pub(super) highlighter: Highlighter,
    pub(super) flag_completions: FlagCompletionStore,
    pub(super) pager: PagerState,
    pub(super) search_ui: SearchUi,
    pub(super) correction_prompt: CorrectionPrompt,
    pub(super) term_cols: usize,
    pub(super) term_rows: usize,
    pub(super) prompt_wrap_col: usize,
    pub(super) prompt_col: usize,
    pub(super) prompt_rows: usize,
    pub(super) ever_scrolled_below: bool,
    pub(super) last_cursor_row: usize,
    pub(super) render_buf: String,
    pub(super) home_dir: Option<PathBuf>,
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
            flag_completions: FlagCompletionStore::new(),
            pager: PagerState::new(),
            search_ui: SearchUi::new(),
            correction_prompt: CorrectionPrompt::new(),
            term_cols: 120,
            term_rows: 40,
            prompt_wrap_col: 0,
            prompt_col: 0,
            prompt_rows: 0,
            ever_scrolled_below: false,
            last_cursor_row: 0,
            render_buf: String::with_capacity(256),
            home_dir,
        }
    }

    pub fn set_terminal_size(&mut self, cols: u16, rows: u16) {
        self.term_cols = (cols as usize).max(1);
        self.term_rows = (rows as usize).max(1);
        // Recalcula a geometria completa do prompt contra a largura nova.
        self.prompt_col = self.prompt_wrap_col % self.term_cols;
        self.prompt_rows = self.prompt_wrap_col / self.term_cols;
        let avail = self.term_rows.saturating_sub(self.prompt_rows + 1);
        self.pager
            .set_max_rows((self.term_rows / 3).clamp(1, 8).min(avail));
        self.ever_scrolled_below = false;
        self.last_cursor_row = 0;
    }

    pub fn set_prompt_col(&mut self, col: usize) {
        self.prompt_wrap_col = col;
        self.prompt_col = if self.term_cols > 0 {
            col % self.term_cols
        } else {
            col
        };
        self.prompt_rows = col.checked_div(self.term_cols).unwrap_or(0);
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
        self.correction_prompt.cancel();
    }
}

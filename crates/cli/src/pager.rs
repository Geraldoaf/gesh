use crate::completion::PathCandidate;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::borrow::Cow;
use std::fmt::Write as _;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const DEFAULT_MAX_ROWS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PagerAction {
    Continue,
    Accept(String),
    Cancel,
    Dismiss,
}

#[derive(Debug, Clone)]
pub struct PagerState {
    active: bool,
    candidates: Vec<PathCandidate>,
    selected: usize,
    token_start: usize,
    token_end: usize,
    max_rows: usize,
}

impl Default for PagerState {
    fn default() -> Self {
        Self::new()
    }
}

impl PagerState {
    pub fn new() -> Self {
        Self {
            active: false,
            candidates: Vec::new(),
            selected: 0,
            token_start: 0,
            token_end: 0,
            max_rows: DEFAULT_MAX_ROWS,
        }
    }

    pub fn set_max_rows(&mut self, max_rows: usize) {
        self.max_rows = max_rows.max(1);
    }

    pub fn open(&mut self, candidates: Vec<PathCandidate>, token_start: usize, token_end: usize) {
        if candidates.is_empty() {
            self.cancel();
            return;
        }
        self.candidates = candidates;
        self.selected = 0;
        self.token_start = token_start;
        self.token_end = token_end;
        self.active = true;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    #[cfg(test)]
    pub fn candidates(&self) -> &[PathCandidate] {
        &self.candidates
    }

    #[cfg(test)]
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn selected_candidate(&self) -> Option<&PathCandidate> {
        if self.active {
            self.candidates.get(self.selected)
        } else {
            None
        }
    }

    pub fn token_range(&self) -> (usize, usize) {
        (self.token_start, self.token_end)
    }

    pub fn next(&mut self) {
        if !self.active || self.candidates.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.candidates.len();
    }

    pub fn prev(&mut self) {
        if !self.active || self.candidates.is_empty() {
            return;
        }
        if self.selected == 0 {
            self.selected = self.candidates.len() - 1;
        } else {
            self.selected -= 1;
        }
    }

    pub fn move_right(&mut self) {
        self.next();
    }

    pub fn move_left(&mut self) {
        self.prev();
    }

    pub fn move_down(&mut self, term_cols: usize) {
        if !self.active || self.candidates.is_empty() {
            return;
        }
        let (cols, _) = self.compute_layout(term_cols);
        let len = self.candidates.len();
        if self.selected + cols < len {
            self.selected += cols;
        } else {
            // Wrap para o topo da mesma coluna
            self.selected %= cols;
        }
    }

    pub fn move_up(&mut self, term_cols: usize) {
        if !self.active || self.candidates.is_empty() {
            return;
        }
        let (cols, _) = self.compute_layout(term_cols);
        let len = self.candidates.len();
        if self.selected >= cols {
            self.selected -= cols;
        } else {
            // Wrap para a última linha válida dessa coluna
            let mut target = self.selected;
            while target + cols < len {
                target += cols;
            }
            self.selected = target;
        }
    }

    pub fn accept(&mut self) -> Option<String> {
        if !self.active {
            return None;
        }
        let chosen = self
            .candidates
            .get(self.selected)
            .map(|c| c.replacement.clone());
        self.cancel();
        chosen
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.candidates.clear();
        self.selected = 0;
        self.token_start = 0;
        self.token_end = 0;
    }

    pub fn handle_key(&mut self, key: KeyEvent, term_cols: usize) -> PagerAction {
        if !self.active {
            return PagerAction::Dismiss;
        }
        match key.code {
            KeyCode::BackTab => {
                self.prev();
                PagerAction::Continue
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.prev();
                PagerAction::Continue
            }
            KeyCode::Tab => {
                self.next();
                PagerAction::Continue
            }
            KeyCode::Right => {
                self.move_right();
                PagerAction::Continue
            }
            KeyCode::Left => {
                self.move_left();
                PagerAction::Continue
            }
            KeyCode::Down => {
                self.move_down(term_cols);
                PagerAction::Continue
            }
            KeyCode::Up => {
                self.move_up(term_cols);
                PagerAction::Continue
            }
            KeyCode::Enter => match self.accept() {
                Some(rep) => PagerAction::Accept(rep),
                None => PagerAction::Cancel,
            },
            KeyCode::Esc => {
                self.cancel();
                PagerAction::Cancel
            }
            _ => PagerAction::Dismiss,
        }
    }

    fn has_descriptions(&self) -> bool {
        self.candidates.iter().any(|c| c.description.is_some())
    }

    /// Calcula `(num_cols, col_width)` garantindo que a grade caiba em `term_cols`.
    pub fn compute_layout(&self, term_cols: usize) -> (usize, usize) {
        if self.candidates.is_empty() || term_cols == 0 {
            return (1, 1);
        }
        let max_w = self
            .candidates
            .iter()
            .map(|c| sanitize_display(&c.display).width())
            .max()
            .unwrap_or(0);
        if self.has_descriptions() {
            return (1, (max_w + 2).min(term_cols).max(1));
        }
        let col_width = (max_w + 2).max(4);
        let cols = (term_cols / col_width).max(1).min(self.candidates.len());
        (cols, col_width)
    }

    pub fn rendered_row_count(&self, term_cols: usize) -> usize {
        if !self.active || self.candidates.is_empty() || term_cols == 0 {
            return 0;
        }
        let (cols, _) = self.compute_layout(term_cols);
        let total_rows = self.candidates.len().div_ceil(cols);
        if total_rows > self.max_rows {
            self.max_rows + 1
        } else {
            total_rows
        }
    }

    /// Renderiza a grade multi-coluna abaixo do prompt dentro de `out`.
    pub fn render_into(&self, out: &mut String, term_cols: usize) {
        if !self.active || self.candidates.is_empty() || term_cols == 0 {
            return;
        }
        let (cols, col_width) = self.compute_layout(term_cols);
        let total_rows = self.candidates.len().div_ceil(cols);
        let selected_row = self.selected / cols;

        let start_row = if selected_row >= self.max_rows {
            selected_row + 1 - self.max_rows
        } else {
            0
        };
        let end_row = (start_row + self.max_rows).min(total_rows);

        let has_desc = self.has_descriptions();
        for row in start_row..end_row {
            if row > start_row {
                out.push_str("\r\n");
            }
            let row_start = row * cols;
            let row_end = (row_start + cols).min(self.candidates.len());

            for idx in row_start..row_end {
                let cand = &self.candidates[idx];
                let max_cell_w = if cols == 1 && !has_desc {
                    term_cols
                } else {
                    col_width
                };
                let sanitized = sanitize_display(&cand.display);
                let (text, used_w) = truncate_to_width(&sanitized, max_cell_w);

                if idx == self.selected {
                    out.push_str("\x1b[7m");
                    out.push_str(text);
                    out.push_str("\x1b[0m");
                } else if cand.is_dir {
                    out.push_str("\x1b[34m");
                    out.push_str(text);
                    out.push_str("\x1b[0m");
                } else if cand.is_flag {
                    out.push_str("\x1b[36m");
                    out.push_str(text);
                    out.push_str("\x1b[0m");
                } else {
                    out.push_str(text);
                }

                if has_desc {
                    if let Some(ref desc) = cand.description {
                        let remaining = term_cols.saturating_sub(col_width);
                        if remaining > 0 {
                            let pad = col_width.saturating_sub(used_w);
                            for _ in 0..pad {
                                out.push(' ');
                            }
                            let clean_desc = sanitize_display(desc);
                            let (desc_text, _) = truncate_to_width(&clean_desc, remaining);
                            out.push_str("\x1b[2;90m");
                            out.push_str(desc_text);
                            out.push_str("\x1b[0m");
                        }
                    }
                } else if idx + 1 < row_end {
                    let pad = col_width.saturating_sub(used_w);
                    for _ in 0..pad {
                        out.push(' ');
                    }
                }
            }
        }

        if total_rows > self.max_rows {
            let _ = write!(
                out,
                "\r\n\x1b[2;90m[{}/{}]\x1b[0m",
                self.selected + 1,
                self.candidates.len()
            );
        }
    }
}

fn sanitize_display(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_control() {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn truncate_to_width(s: &str, max_w: usize) -> (&str, usize) {
    let mut w = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > max_w {
            break;
        }
        w += cw;
        end = idx + ch.len_utf8();
    }
    (&s[..end], w)
}

#[cfg(test)]
mod tests {
    use super::{PagerAction, PagerState};
    use crate::completion::PathCandidate;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn make_candidates(names: &[(&str, bool)]) -> Vec<PathCandidate> {
        names
            .iter()
            .map(|&(name, is_dir)| PathCandidate {
                display: name.to_string(),
                replacement: format!("prefix/{name}"),
                is_dir,
                is_command: false,
                is_flag: false,
                description: None,
            })
            .collect()
    }

    #[test]
    fn column_layout_adapts_to_terminal_width_and_unicode() {
        let mut pager = PagerState::new();
        pager.open(
            make_candidates(&[
                ("alpha.txt", false),
                ("beta.txt", false),
                ("dir_one/", true),
                ("日本語/", true), // 3 wide chars (6 cols) + '/' (1 col) = 7 cols
            ]),
            0,
            0,
        );

        // max display width = 9 ("alpha.txt") -> col_width = 11
        let (cols_wide, col_w) = pager.compute_layout(48);
        assert_eq!(col_w, 11);
        assert_eq!(cols_wide, 4); // 48 / 11 = 4

        let (cols_two, _) = pager.compute_layout(24);
        assert_eq!(cols_two, 2); // 24 / 11 = 2 -> 2 rows

        let mut rendered = String::new();
        pager.render_into(&mut rendered, 24);
        let lines: Vec<&str> = rendered.split("\r\n").collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\x1b[7malpha.txt\x1b[0m"));
        assert!(lines[0].contains("beta.txt"));
        assert!(lines[1].contains("\x1b[34mdir_one/\x1b[0m"));
        assert!(lines[1].contains("\x1b[34m日本語/\x1b[0m"));
    }

    #[test]
    fn navigation_wrapping_tab_shift_tab_and_arrows() {
        let mut pager = PagerState::new();
        pager.open(
            make_candidates(&[
                ("a", false),
                ("b", false),
                ("c", false),
                ("d", false),
                ("e", false),
            ]),
            4,
            6,
        );
        // Width 12 with col_width=4 -> 3 cols:
        // [0=a, 1=b, 2=c]
        // [3=d, 4=e]
        let term_cols = 12;
        assert_eq!(pager.compute_layout(term_cols), (3, 4));
        assert_eq!(pager.selected_index(), 0);

        // Shift+Tab / Left from 0 wraps to last (4)
        pager.prev();
        assert_eq!(pager.selected_index(), 4);

        // Tab / Right from last wraps back to 0
        pager.next();
        assert_eq!(pager.selected_index(), 0);

        // Down from 0 -> 3 -> wraps back to 0
        pager.move_down(term_cols);
        assert_eq!(pager.selected_index(), 3);
        pager.move_down(term_cols);
        assert_eq!(pager.selected_index(), 0);

        // Up from 1 -> wraps to 4 -> back to 1
        pager.move_right();
        assert_eq!(pager.selected_index(), 1);
        pager.move_up(term_cols);
        assert_eq!(pager.selected_index(), 4);
        pager.move_up(term_cols);
        assert_eq!(pager.selected_index(), 1);

        // Column 2 only has 1 row: Down and Up stay on 2
        pager.move_right();
        assert_eq!(pager.selected_index(), 2);
        pager.move_down(term_cols);
        assert_eq!(pager.selected_index(), 2);
        pager.move_up(term_cols);
        assert_eq!(pager.selected_index(), 2);

        // BackTab KeyEvent wraps cleanly
        assert_eq!(
            pager.handle_key(
                KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
                term_cols
            ),
            PagerAction::Continue
        );
        assert_eq!(pager.selected_index(), 1);
    }

    #[test]
    fn accept_returns_chosen_replacement_and_closes() {
        let mut pager = PagerState::new();
        pager.open(
            make_candidates(&[("first.rs", false), ("second.rs", false)]),
            2,
            5,
        );
        pager.next();
        assert_eq!(pager.selected_index(), 1);

        let chosen = pager.accept();
        assert_eq!(chosen.as_deref(), Some("prefix/second.rs"));
        assert!(!pager.is_active());
        assert_eq!(pager.accept(), None);
    }

    #[test]
    fn cancel_closes_cleanly_and_clears_output() {
        let mut pager = PagerState::new();
        pager.open(make_candidates(&[("one", false), ("two", false)]), 0, 1);
        assert!(pager.is_active());

        assert_eq!(
            pager.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 80),
            PagerAction::Cancel
        );
        assert!(!pager.is_active());
        assert!(pager.candidates().is_empty());

        let mut out = String::new();
        pager.render_into(&mut out, 80);
        assert!(out.is_empty());
    }

    #[test]
    fn sanitizes_osc_and_control_chars_in_display_without_mutating_replacement() {
        let evil_name = "evil\x1b]52;c;AAAA\x07\x7f\u{009b}file.txt";
        let mut pager = PagerState::new();
        pager.open(
            vec![
                PathCandidate {
                    display: evil_name.to_string(),
                    replacement: evil_name.to_string(),
                    is_dir: false,
                    is_command: false,
                    is_flag: false,
                    description: None,
                },
                PathCandidate {
                    display: "normal.txt".to_string(),
                    replacement: "normal.txt".to_string(),
                    is_dir: false,
                    is_command: false,
                    is_flag: false,
                    description: None,
                },
            ],
            0,
            0,
        );

        let mut rendered = String::new();
        pager.render_into(&mut rendered, 80);

        // Layout width uses the sanitized display ("evil?]52;c;AAAA???file.txt" = 26 chars -> col_width = 28)
        assert_eq!(pager.compute_layout(80), (2, 28));

        // No raw ESC/BEL/DEL/C1 from the filename (pager's own styling uses `\x1b[7m` and `\x1b[0m`).
        assert!(!rendered.contains('\x07'));
        assert!(!rendered.contains('\x7f'));
        assert!(!rendered.contains('\u{009b}'));
        assert!(!rendered.contains("\x1b]52"));
        assert!(rendered.contains("evil?]52;c;AAAA???file.txt"));

        // `cand.replacement` remains intact for acceptance.
        assert_eq!(pager.accept().as_deref(), Some(evil_name));
    }
}

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gesh_engine::{Engine, SearchScope, Suggestion};
use std::fmt::Write as _;
use unicode_width::UnicodeWidthChar;

pub const SEARCH_MAX_RESULTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchAction {
    Continue,
    Accept(String),
    Cancel,
}

pub struct SearchUi {
    active: bool,
    query: String,
    scope: SearchScope,
    results: Vec<Suggestion>,
    selected: usize,
}

impl Default for SearchUi {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchUi {
    pub fn new() -> Self {
        Self {
            active: false,
            query: String::new(),
            scope: SearchScope::Directory,
            results: Vec::new(),
            selected: 0,
        }
    }

    pub fn open(&mut self, initial_query: &str, engine: &Engine, pwd: &str) {
        self.active = true;
        self.query.clear();
        self.query.push_str(initial_query);
        self.scope = SearchScope::Directory;
        self.refresh(engine, pwd);
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    #[cfg(test)]
    pub fn query(&self) -> &str {
        &self.query
    }

    #[cfg(test)]
    pub fn scope(&self) -> SearchScope {
        self.scope
    }

    #[cfg(test)]
    pub fn results(&self) -> &[Suggestion] {
        &self.results
    }

    #[cfg(test)]
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn refresh(&mut self, engine: &Engine, pwd: &str) {
        self.results = engine.search(pwd, &self.query, self.scope, SEARCH_MAX_RESULTS);
        self.selected = 0;
    }

    pub fn toggle_scope(&mut self, engine: &Engine, pwd: &str) {
        self.scope = match self.scope {
            SearchScope::Directory => SearchScope::Global,
            SearchScope::Global => SearchScope::Directory,
        };
        self.refresh(engine, pwd);
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.query.clear();
        self.results.clear();
        self.selected = 0;
    }

    pub fn accept(&mut self) -> Option<String> {
        if !self.active {
            return None;
        }
        let chosen = self.results.get(self.selected).map(|s| s.command.clone());
        self.cancel();
        chosen
    }

    pub fn handle_key(&mut self, key: KeyEvent, engine: &Engine, pwd: &str) -> SearchAction {
        if !self.active {
            return SearchAction::Cancel;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Esc => {
                self.cancel();
                SearchAction::Cancel
            }
            KeyCode::Char('c') if ctrl => {
                self.cancel();
                SearchAction::Cancel
            }
            KeyCode::Char('r') if ctrl => {
                self.toggle_scope(engine, pwd);
                SearchAction::Continue
            }
            KeyCode::Char('d') if alt => {
                self.toggle_scope(engine, pwd);
                SearchAction::Continue
            }
            KeyCode::Enter => match self.accept() {
                Some(cmd) => SearchAction::Accept(cmd),
                None => SearchAction::Cancel,
            },
            KeyCode::Up => {
                self.move_prev();
                SearchAction::Continue
            }
            KeyCode::Char('p') if ctrl => {
                self.move_prev();
                SearchAction::Continue
            }
            KeyCode::Down => {
                self.move_next();
                SearchAction::Continue
            }
            KeyCode::Char('n') if ctrl => {
                self.move_next();
                SearchAction::Continue
            }
            KeyCode::Backspace => {
                if self.query.pop().is_some() {
                    self.refresh(engine, pwd);
                }
                SearchAction::Continue
            }
            KeyCode::Char('u') if ctrl => {
                if !self.query.is_empty() {
                    self.query.clear();
                    self.refresh(engine, pwd);
                }
                SearchAction::Continue
            }
            KeyCode::Char(c)
                if (!ctrl && !alt) || crate::pty::keys::is_altgr_char(c, ctrl, alt) =>
            {
                self.query.push(c);
                self.refresh(engine, pwd);
                SearchAction::Continue
            }
            _ => SearchAction::Continue,
        }
    }

    fn move_prev(&mut self) {
        if self.results.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.results.len() - 1
        } else {
            self.selected - 1
        };
    }

    fn move_next(&mut self) {
        if self.results.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.results.len();
    }

    pub fn rendered_row_count(&self) -> usize {
        if !self.active {
            return 0;
        }
        1 + self.results.len().max(1)
    }

    /// Renderiza o overlay inline de busca abaixo do prompt em `out`.
    pub fn render_into(&self, out: &mut String, term_cols: usize) {
        if !self.active || term_cols == 0 {
            return;
        }

        let scope_label = match self.scope {
            SearchScope::Directory => "[Diretório | Global]",
            SearchScope::Global => "[Diretório | Global]",
        };
        let scope_ansi = match self.scope {
            SearchScope::Directory => "[\x1b[1;36mDiretório\x1b[0m | Global]",
            SearchScope::Global => "[Diretório | \x1b[1;36mGlobal\x1b[0m]",
        };

        // Cabeçalho com largura limitada a `term_cols` para não causar wrap
        let prefix_w = "busca> ".len();
        let badge_w = scope_label.chars().count() + 2;
        let max_q_w = term_cols.saturating_sub(prefix_w + badge_w);
        let query_vis = sanitize_and_truncate(&self.query, max_q_w);
        if term_cols >= prefix_w + badge_w {
            let _ = write!(out, "\x1b[36mbusca>\x1b[0m {query_vis}  {scope_ansi}");
        } else {
            let line = sanitize_and_truncate(&format!("busca> {}", self.query), term_cols);
            let _ = write!(out, "\x1b[36m{line}\x1b[0m");
        }

        if self.results.is_empty() {
            let msg = sanitize_and_truncate("  (sem resultados)", term_cols);
            let _ = write!(out, "\r\n\x1b[2;90m{msg}\x1b[0m");
            return;
        }

        let max_cmd_w = term_cols.saturating_sub(2);
        for (idx, sug) in self.results.iter().enumerate() {
            let cmd_vis = sanitize_and_truncate(&sug.command, max_cmd_w);
            if idx == self.selected {
                let _ = write!(out, "\r\n\x1b[7m> {cmd_vis}\x1b[0m");
            } else {
                let _ = write!(out, "\r\n  {cmd_vis}");
            }
        }
    }
}

fn sanitize_and_truncate(s: &str, max_w: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_w * 4));
    let mut w = 0usize;
    for ch in s.chars() {
        let normalized = if ch == '\n' || ch == '\r' || ch == '\t' {
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            ch
        };
        let cw = normalized.width().unwrap_or(0);
        if w + cw > max_w {
            break;
        }
        w += cw;
        out.push(normalized);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{SearchAction, SearchUi};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use gesh_engine::{config::EngineConfig, Engine, SearchScope};

    fn test_engine() -> Engine {
        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at("/proj/a", "cargo test --workspace", 100, 0);
        engine.record_at("/proj/a", "cargo build --release", 110, 0);
        engine.record_at("/proj/a", "git status", 120, 0);
        engine.record_at("/proj/b", "docker compose up", 130, 0);
        engine.record_at("/proj/b", "cargo bench -p gesh-engine", 140, 0);
        engine
    }

    #[test]
    fn live_filtering_and_scope_toggle() {
        let engine = test_engine();
        let mut ui = SearchUi::new();
        ui.open("", &engine, "/proj/a");
        assert!(ui.is_active());
        assert_eq!(ui.scope(), SearchScope::Directory);
        // Only commands from /proj/a
        assert!(ui
            .results()
            .iter()
            .all(|s| s.command != "docker compose up"));

        // Typing "cargo" filters live
        for c in "cargo".chars() {
            assert_eq!(
                ui.handle_key(
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                    &engine,
                    "/proj/a"
                ),
                SearchAction::Continue
            );
        }
        assert_eq!(ui.query(), "cargo");
        assert_eq!(ui.results().len(), 2);

        // Toggle scope via Alt+D -> Global finds `cargo bench` from /proj/b too
        assert_eq!(
            ui.handle_key(
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT),
                &engine,
                "/proj/a"
            ),
            SearchAction::Continue
        );
        assert_eq!(ui.scope(), SearchScope::Global);
        assert_eq!(ui.results().len(), 3);

        // Toggle scope via Ctrl+R back to Directory
        assert_eq!(
            ui.handle_key(
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                &engine,
                "/proj/a"
            ),
            SearchAction::Continue
        );
        assert_eq!(ui.scope(), SearchScope::Directory);
        assert_eq!(ui.results().len(), 2);
    }

    #[test]
    fn navigation_accept_and_cancel() {
        let engine = test_engine();
        let mut ui = SearchUi::new();
        ui.open("cargo", &engine, "/proj/a");
        assert_eq!(ui.results().len(), 2);
        assert_eq!(ui.selected_index(), 0);

        // Up wraps to last item
        ui.handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &engine,
            "/proj/a",
        );
        assert_eq!(ui.selected_index(), 1);
        let expected = ui.results()[1].command.clone();

        // Down wraps back to 0, then Down to 1
        ui.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &engine,
            "/proj/a",
        );
        assert_eq!(ui.selected_index(), 0);
        ui.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &engine,
            "/proj/a",
        );
        assert_eq!(ui.selected_index(), 1);

        // Render includes selected item and query
        let mut rendered = String::new();
        ui.render_into(&mut rendered, 80);
        assert!(rendered.contains("busca>"));
        assert!(rendered.contains(&expected));

        // Enter accepts selected command and closes
        assert_eq!(
            ui.handle_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &engine,
                "/proj/a"
            ),
            SearchAction::Accept(expected)
        );
        assert!(!ui.is_active());

        // Re-open and cancel with Esc / Ctrl+C
        ui.open("", &engine, "/proj/a");
        assert!(ui.is_active());
        assert_eq!(
            ui.handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &engine,
                "/proj/a"
            ),
            SearchAction::Cancel
        );
        assert!(!ui.is_active());

        ui.open("", &engine, "/proj/a");
        assert_eq!(
            ui.handle_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &engine,
                "/proj/a"
            ),
            SearchAction::Cancel
        );
        assert!(!ui.is_active());
    }

    #[test]
    fn render_strips_ansi_and_control_chars_from_commands_and_query() {
        let mut engine = Engine::in_memory(EngineConfig::default());
        engine.record_at(
            "/proj/a",
            "echo \x1b[31mred\x1b[0m\x07\x7f\u{009b}line1\nline2\t!",
            100,
            0,
        );

        let mut ui = SearchUi::new();
        ui.open("echo", &engine, "/proj/a");
        let mut rendered = String::new();
        ui.render_into(&mut rendered, 80);

        // Only the SearchUi's own header/selection ANSI codes should exist; the command's raw controls must be stripped.
        assert!(!rendered.contains("\x1b[31m"));
        assert!(!rendered.contains('\x07'));
        assert!(!rendered.contains('\x7f'));
        assert!(!rendered.contains('\u{009b}'));
        assert!(rendered.contains("echo [31mred[0mline1 line2 !"));
    }

    #[test]
    fn handle_key_accepts_altgr_chars_in_query() {
        let engine = Engine::in_memory(EngineConfig::default());
        let mut ui = SearchUi::new();
        ui.open("", &engine, "/proj/a");

        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for ch in ['/', '?', '@', '°'] {
            assert_eq!(
                ui.handle_key(KeyEvent::new(KeyCode::Char(ch), altgr), &engine, "/proj/a"),
                SearchAction::Continue
            );
        }
        assert_eq!(
            ui.handle_key(
                KeyEvent::new(KeyCode::Char('°'), KeyModifiers::ALT),
                &engine,
                "/proj/a"
            ),
            SearchAction::Continue
        );
        assert_eq!(ui.query(), "/?@°°");
    }
}

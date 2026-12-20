use super::text::{find_command_word_at_cursor, quote_completed_path};
use super::LineEditor;
use crate::completion::{complete_path_detailed_with_home, PathCandidate};
use gesh_engine::Engine;
use std::collections::HashSet;

impl LineEditor {
    pub(super) fn gather_pager_candidates(
        &mut self,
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
                                is_command: true,
                                is_flag: false,
                                description: None,
                            })
                            .collect();
                        return Some((cands, start));
                    }
                }
            }
        }

        if !prefer_commands {
            if let Some((token_start, flags)) =
                self.flag_completions.complete_flags(buffer, cursor, 64)
            {
                let cands = flags
                    .into_iter()
                    .map(|f| PathCandidate {
                        display: f.flag.clone(),
                        replacement: f.flag,
                        is_dir: false,
                        is_command: false,
                        is_flag: true,
                        description: f.description,
                    })
                    .collect();
                return Some((cands, token_start));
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
                                is_command: true,
                                is_flag: false,
                                description: None,
                            })
                            .collect();
                        return Some((cands, start));
                    }
                }
            }
        }

        None
    }

    pub(super) fn accept_full_suggestion(&mut self, engine: &Engine, pwd: &str) {
        if let Some(sug) = self.suggestions.get(self.suggestion_idx) {
            self.buffer = sug.command.clone();
            self.cursor = self.buffer.len();
            self.exit_history_nav();
            self.refresh_suggestions(engine, pwd);
        } else if let Some(cand) = self.inline_candidates.get(self.inline_idx).cloned() {
            let end = self.cursor.min(self.buffer.len());
            let start = cand.token_start.min(end);
            let repl = if cand.is_command || cand.is_flag {
                cand.replacement.clone()
            } else {
                quote_completed_path(&cand.replacement)
            };
            self.buffer.replace_range(start..end, &repl);
            self.cursor = start + repl.len();
            self.exit_history_nav();
            self.refresh_suggestions(engine, pwd);
        }
    }

    pub(super) fn accept_next_word(&mut self, engine: &Engine, pwd: &str) {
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

    pub(super) fn history_prev(&mut self, engine: &Engine, pwd: &str) {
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

    pub(super) fn history_next(&mut self, engine: &Engine, pwd: &str) {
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

    pub(super) fn exit_history_nav(&mut self) {
        self.history_idx = None;
        self.history_candidates.clear();
    }

    pub(super) fn token_search_prev(&mut self, engine: &Engine, pwd: &str) {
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

    pub(super) fn token_search_next(&mut self, engine: &Engine, pwd: &str) {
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

    pub(super) fn exit_token_search(&mut self) {
        self.token_idx = None;
        self.token_candidates.clear();
        self.token_range = (0, 0);
        self.token_saved.clear();
    }
}

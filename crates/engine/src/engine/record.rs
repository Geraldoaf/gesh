use super::{unix_now, Engine, ForgetReport, GcReport};
use crate::dir_tree::{canonical_pwd, DirTree};
use crate::fuzzy::FuzzyIndex;
use crate::fxhash::FxHashSet;
use crate::markov::MarkovTable;
use crate::scrub::contains_secret;
use crate::stack::StackIndex;
use crate::storage::{HistoryEvent, PreparedSnapshot};
use std::path::Path;

impl Engine {
    /// Registra um comando executado em `pwd` (atualiza a árvore em memória e persiste em disco).
    pub fn record(&mut self, pwd: &str, cmd: &str, exit_code: i32) {
        let now = unix_now();
        self.record_at(pwd, cmd, now, exit_code);
    }

    /// Registra um comando executado em `pwd`, retornando erro de I/O caso a persistência falhe.
    pub fn try_record(&mut self, pwd: &str, cmd: &str, exit_code: i32) -> std::io::Result<()> {
        let now = unix_now();
        let _ = self.record_at_with_prev_inner(pwd, None, cmd, now, exit_code, false)?;
        Ok(())
    }

    /// Registra um comando junto com o comando imediatamente anterior (para transições de Markov).
    pub fn record_with_prev(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        exit_code: i32,
    ) {
        let now = unix_now();
        self.record_at_with_prev(pwd, prev_cmd, cmd, now, exit_code);
    }

    /// Registra um comando e, se o WAL cruzar o limiar de 256 KB, prepara o snapshot v3 em memória
    /// retornando `Some(PreparedSnapshot)` em vez de fazer I/O bloqueante na thread principal.
    pub fn record_with_prev_deferred_compact(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        exit_code: i32,
    ) -> Option<PreparedSnapshot> {
        let now = unix_now();
        self.record_at_with_prev_inner(pwd, prev_cmd, cmd, now, exit_code, true)
            .ok()
            .flatten()
    }

    /// Registra com timestamp explícito (útil para testes determinísticos).
    pub fn record_at(&mut self, pwd: &str, cmd: &str, ts: u64, exit_code: i32) {
        self.record_at_with_prev(pwd, None, cmd, ts, exit_code);
    }

    /// Versão determinística de `record_with_prev` com timestamp explícito.
    pub fn record_at_with_prev(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        ts: u64,
        exit_code: i32,
    ) {
        let _ = self.record_at_with_prev_inner(pwd, prev_cmd, cmd, ts, exit_code, false);
    }

    fn record_at_with_prev_inner(
        &mut self,
        pwd: &str,
        prev_cmd: Option<&str>,
        cmd: &str,
        ts: u64,
        exit_code: i32,
        defer_compact: bool,
    ) -> std::io::Result<Option<PreparedSnapshot>> {
        let trimmed = cmd.trim();
        if !passes_record_filters(
            cmd,
            trimmed,
            self.config.min_command_len,
            self.config.scrub_secrets,
        ) {
            return Ok(None);
        }

        let clean_prev = prev_cmd.and_then(|p| {
            let p_trimmed = p.trim();
            passes_record_filters(
                p,
                p_trimmed,
                self.config.min_command_len,
                self.config.scrub_secrets,
            )
            .then_some(p_trimmed)
        });

        if let Some(storage) = &mut self.storage {
            if storage.check_wal_replaced()? {
                self.reload_from_storage()?;
            } else {
                // Evita pular eventos concorrentes anexados por outro processo antes do nosso fstat pós-append.
                let _ = self.reload_tail();
            }
        }

        if let Some(storage) = &mut self.storage {
            let ev = HistoryEvent {
                ts,
                pwd: pwd.to_string(),
                cmd: trimmed.to_string(),
                exit: exit_code,
                prev: clean_prev.map(str::to_string),
            };
            storage.append(&ev)?;
        }

        apply_event_in_memory(
            &mut self.tree,
            &mut self.markov,
            self.fuzzy
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut(),
            self.stack
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut(),
            self.home_dir.as_deref(),
            pwd,
            clean_prev,
            trimmed,
            ts,
            exit_code,
        );

        let Some(storage) = &mut self.storage else {
            return Ok(None);
        };

        if defer_compact {
            Ok(storage
                .prepare_auto_compact_v4(&self.tree, Some(&self.markov))
                .ok()
                .flatten())
        } else {
            let _ = storage.maybe_auto_compact_full(&self.tree, Some(&self.markov));
            Ok(None)
        }
    }

    /// Lê incrementalmente novos eventos gravados por outros processos no WAL (`events.jsonl`).
    pub fn reload_tail(&mut self) -> std::io::Result<usize> {
        if let Some(storage) = self.storage.as_mut() {
            if storage.check_wal_replaced()? {
                self.reload_from_storage()?;
                return Ok(self.tree.global_len());
            }
        } else {
            return Ok(0);
        }

        let Self {
            tree,
            markov,
            fuzzy,
            stack,
            config,
            storage,
            home_dir,
        } = self;

        let Some(storage) = storage.as_mut() else {
            return Ok(0);
        };

        let scrub = config.scrub_secrets;
        let min_len = config.min_command_len;
        let home_ref = home_dir.as_deref();
        let fuzzy_opt = fuzzy.get_mut().unwrap_or_else(|e| e.into_inner()).as_mut();
        let stack_opt = stack.get_mut().unwrap_or_else(|e| e.into_inner()).as_mut();

        // We need FnMut closure reborrowing `fuzzy_opt` and `stack_opt` across events.
        let mut fuzzy_reborrow = fuzzy_opt;
        let mut stack_reborrow = stack_opt;

        storage.reload_tail(|pwd, prev, cmd, ts, exit| {
            let trimmed = cmd.trim();
            if !passes_record_filters(cmd, trimmed, min_len, scrub) {
                return;
            }
            let clean_prev = prev.and_then(|p| {
                let p_trimmed = p.trim();
                passes_record_filters(p, p_trimmed, min_len, scrub).then_some(p_trimmed)
            });

            apply_event_in_memory(
                tree,
                markov,
                fuzzy_reborrow.as_deref_mut(),
                stack_reborrow.as_deref_mut(),
                home_ref,
                pwd,
                clean_prev,
                trimmed,
                ts,
                exit,
            );
        })
    }

    /// Compacta o estado atual em disco gravando um snapshot binário v4 (`snapshot.bin`).
    pub fn compact(&mut self) -> std::io::Result<()> {
        if let Some(storage) = &mut self.storage {
            if storage.check_wal_replaced()? {
                self.reload_from_storage()?;
            }
        }
        if let Some(storage) = &mut self.storage {
            storage.compact_full(&self.tree, Some(&self.markov))
        } else {
            Ok(())
        }
    }

    /// Confirma que um snapshot preparado em background foi gravado com sucesso.
    pub fn confirm_snapshot_written(&mut self, snap: &PreparedSnapshot) {
        if let Some(storage) = &mut self.storage {
            storage.confirm_prepared_snapshot(snap);
        }
    }

    /// Limpa o marcador de snapshot pendente caso a gravação em background falhe ou seja descartada.
    pub fn abort_pending_snapshot(&mut self) {
        if let Some(storage) = &mut self.storage {
            storage.abort_pending_snapshot();
        }
    }

    /// Total acumulado de linhas JSON corrompidas ignoradas no WAL nesta sessão.
    pub fn discarded_wal_lines(&self) -> u64 {
        self.storage
            .as_ref()
            .map_or(0, crate::storage::Storage::discarded_wal_lines)
    }

    /// Remove seletivamente comandos do histórico (e do WAL/snapshot em disco quando `!dry_run`).
    pub fn forget_matching(
        &mut self,
        pattern: &str,
        exact: bool,
        dry_run: bool,
    ) -> std::io::Result<ForgetReport> {
        if pattern.is_empty() {
            return Ok(ForgetReport {
                matched_events: 0,
                matched_unique_commands: 0,
                sample_commands: Vec::new(),
            });
        }

        let pat_lower = (!exact).then(|| pattern.to_lowercase());
        let matches = |cmd: &str| -> bool {
            if exact {
                cmd == pattern
            } else {
                cmd.to_lowercase().contains(pat_lower.as_deref().unwrap())
            }
        };

        if let Some(storage) = &mut self.storage {
            let (events, _) = storage.read_all_events()?;
            let mut kept = Vec::with_capacity(events.len());
            let mut matched_events = 0usize;
            let mut unique_cmds: FxHashSet<String> = FxHashSet::default();
            let mut sample_commands = Vec::new();

            for mut ev in events {
                if matches(&ev.cmd) {
                    matched_events += 1;
                    if unique_cmds.insert(ev.cmd.clone()) && sample_commands.len() < 20 {
                        sample_commands.push(ev.cmd);
                    }
                } else {
                    if ev.prev.as_deref().is_some_and(matches) {
                        ev.prev = None;
                    }
                    kept.push(ev);
                }
            }

            let matched_unique_commands = unique_cmds.len();
            if !dry_run && matched_events > 0 {
                storage.rewrite_events(&kept)?;
                self.reload_from_storage()?;
                self.compact()?;
            }

            return Ok(ForgetReport {
                matched_events,
                matched_unique_commands,
                sample_commands,
            });
        }

        // In-memory engine fallback (no WAL file on disk)
        let mut matched_events = 0usize;
        let mut unique_cmds: FxHashSet<String> = FxHashSet::default();
        let mut sample_commands = Vec::new();
        self.tree.for_each_global(|cmd, stats| {
            if matches(cmd) {
                matched_events += stats.count as usize;
                if unique_cmds.insert(cmd.to_string()) && sample_commands.len() < 20 {
                    sample_commands.push(cmd.to_string());
                }
            }
        });
        let matched_unique_commands = unique_cmds.len();

        if !dry_run && matched_events > 0 {
            let mut new_tree = DirTree::new();
            let mut new_markov = MarkovTable::new();

            self.tree.for_each_global(|cmd, stats| {
                if !matches(cmd) {
                    new_tree.insert_global_stats(cmd, stats);
                }
            });
            self.tree.for_each_dir_entry(|pwd, cmd, stats| {
                if !matches(cmd) {
                    new_tree.insert_dir_only_stats(pwd, cmd, stats);
                }
            });

            let old_interner = self.tree.interner();
            self.markov.for_each_global(|prev_id, next_id, stats| {
                let prev = old_interner.get(prev_id);
                let next = old_interner.get(next_id);
                if !matches(prev) && !matches(next) {
                    let p_id = new_tree.interner_mut().intern(prev);
                    let n_id = new_tree.interner_mut().intern(next);
                    new_markov.insert_global_stats(p_id, n_id, stats);
                }
            });
            self.markov.for_each_dir(|pwd, prev_id, next_id, stats| {
                let prev = old_interner.get(prev_id);
                let next = old_interner.get(next_id);
                if !matches(prev) && !matches(next) {
                    let p_id = new_tree.interner_mut().intern(prev);
                    let n_id = new_tree.interner_mut().intern(next);
                    new_markov.insert_dir_stats(pwd, p_id, n_id, stats);
                }
            });

            self.tree = new_tree;
            self.markov = new_markov;
            self.invalidate_auxiliary_indexes();
        }

        Ok(ForgetReport {
            matched_events,
            matched_unique_commands,
            sample_commands,
        })
    }

    /// Poda eventos antigos e/ou excedentes em `events.jsonl` e recompacta o snapshot v3.
    pub fn gc(
        &mut self,
        max_age_days: Option<u64>,
        max_entries: Option<usize>,
        dry_run: bool,
    ) -> std::io::Result<GcReport> {
        let Some(storage) = &mut self.storage else {
            return Ok(GcReport {
                before_events: 0,
                after_events: 0,
                removed_events: 0,
                before_bytes: 0,
                after_bytes: 0,
            });
        };

        let (events, before_bytes) = storage.read_all_events()?;
        let before_events = events.len();

        let cutoff_ts = max_age_days.map(|d| unix_now().saturating_sub(d.saturating_mul(86_400)));
        let mut indexed_kept: Vec<(usize, HistoryEvent)> = events
            .into_iter()
            .enumerate()
            .filter(|(_, ev)| cutoff_ts.is_none_or(|cutoff| ev.ts >= cutoff))
            .collect();

        if let Some(max_n) = max_entries {
            if indexed_kept.len() > max_n {
                // Select newest `max_n` by `(ts, original_index)` while keeping chronological order.
                indexed_kept.sort_by(|a, b| b.1.ts.cmp(&a.1.ts).then_with(|| b.0.cmp(&a.0)));
                indexed_kept.truncate(max_n);
                indexed_kept.sort_by_key(|(orig_idx, _)| *orig_idx);
            }
        }

        let kept: Vec<HistoryEvent> = indexed_kept.into_iter().map(|(_, ev)| ev).collect();
        let after_events = kept.len();
        let removed_events = before_events.saturating_sub(after_events);

        if removed_events == 0 {
            return Ok(GcReport {
                before_events,
                after_events,
                removed_events: 0,
                before_bytes,
                after_bytes: before_bytes,
            });
        }

        if dry_run {
            let mut after_bytes = 0u64;
            for ev in &kept {
                if let Ok(json) = serde_json::to_string(ev) {
                    after_bytes = after_bytes.saturating_add(json.len() as u64 + 1);
                }
            }
            return Ok(GcReport {
                before_events,
                after_events,
                removed_events,
                before_bytes,
                after_bytes,
            });
        }

        let after_bytes = storage.rewrite_events(&kept)?;
        self.reload_from_storage()?;
        self.compact()?;

        Ok(GcReport {
            before_events,
            after_events,
            removed_events,
            before_bytes,
            after_bytes,
        })
    }

    /// Retorna apenas o comando mais bem ranqueado para `(pwd, prefix)`.
    /// Importa um `~/.bash_history` para o armazenamento e recarrega na árvore.
    pub fn import_bash_history(&mut self, bash_history: &Path) -> std::io::Result<usize> {
        let now = unix_now();
        let scrub = self.config.scrub_secrets;
        let Some(storage) = &mut self.storage else {
            return Ok(0);
        };
        let n = storage.import_bash_history(bash_history, now, scrub)?;
        self.reload_from_storage()?;
        Ok(n)
    }

    /// Importa um `~/.zsh_history` para o armazenamento e recarrega na árvore.
    pub fn import_zsh_history(&mut self, path: &Path) -> std::io::Result<usize> {
        let now = unix_now();
        let scrub = self.config.scrub_secrets;
        let Some(storage) = &mut self.storage else {
            return Ok(0);
        };
        let n = storage.import_zsh_history(path, now, scrub)?;
        self.reload_from_storage()?;
        Ok(n)
    }

    /// Importa um `fish_history` para o armazenamento e recarrega na árvore.
    pub fn import_fish_history(&mut self, path: &Path) -> std::io::Result<usize> {
        let now = unix_now();
        let scrub = self.config.scrub_secrets;
        let Some(storage) = &mut self.storage else {
            return Ok(0);
        };
        let n = storage.import_fish_history(path, now, scrub)?;
        self.reload_from_storage()?;
        Ok(n)
    }

    fn reload_from_storage(&mut self) -> std::io::Result<()> {
        let Some(storage) = &mut self.storage else {
            return Ok(());
        };
        let mut tree = DirTree::new();
        let mut markov = MarkovTable::new();
        storage.load_into_full(&mut tree, &mut markov)?;

        self.tree = tree;
        self.markov = markov;
        self.invalidate_auxiliary_indexes();
        Ok(())
    }

    fn invalidate_auxiliary_indexes(&mut self) {
        *self.fuzzy.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
        *self.stack.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_event_in_memory(
    tree: &mut DirTree,
    markov: &mut MarkovTable,
    fuzzy: Option<&mut FuzzyIndex>,
    stack: Option<&mut StackIndex>,
    home_dir: Option<&Path>,
    pwd: &str,
    prev_cmd: Option<&str>,
    cmd: &str,
    ts: u64,
    exit_code: i32,
) {
    let mut pwd_buf = String::new();
    let pwd = canonical_pwd(pwd, &mut pwd_buf);
    let next_id = if pwd.is_empty() {
        tree.record_global_only_with_id(cmd, ts, exit_code)
    } else {
        tree.record_with_id(pwd, cmd, ts, exit_code)
    };
    if let Some(f) = fuzzy {
        f.index_command(next_id, cmd);
    }
    if let Some(s) = stack {
        s.record(pwd, cmd, next_id, ts, exit_code, home_dir);
    }

    if let Some(prev) = prev_cmd {
        let prev_id = tree.interner_mut().intern(prev);
        markov.record(pwd, prev_id, next_id, ts, exit_code);
    }
}

/// Filtros aplicados na gravação local (`record`) e reaplicados na releitura de cauda
/// (`reload_tail`): convenção `ignorespace` do Bash, comprimento mínimo em caracteres
/// e scrubbing de segredos.
#[inline]
pub(super) fn passes_record_filters(
    raw_cmd: &str,
    trimmed: &str,
    min_command_len: usize,
    scrub_secrets: bool,
) -> bool {
    if raw_cmd.starts_with(' ') {
        return false;
    }
    if trimmed.chars().count() < min_command_len {
        return false;
    }
    if scrub_secrets && contains_secret(trimmed) {
        return false;
    }
    true
}

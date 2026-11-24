use crate::dir_tree::DirTree;
use crate::fxhash::FxHashMap;
use crate::interner::{CmdId, CommandInterner};
use crate::markov::MarkovTable;
use crate::radix::CommandStats;
use crate::scrub::contains_secret;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SNAPSHOT_MAGIC: &[u8; 4] = b"GESH";
const SNAPSHOT_VERSION: u16 = 3;
const AUTO_COMPACT_THRESHOLD_BYTES: u64 = 256 * 1024;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Serialized binary snapshot ready to be persisted asynchronously or in the background.
#[derive(Debug, Clone)]
pub struct PreparedSnapshot {
    pub snapshot_path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Evento persistido em disco (formato JSONL append-only).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEvent {
    pub ts: u64,
    pub pwd: String,
    pub cmd: String,
    pub exit: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
}

#[derive(Deserialize)]
struct HistoryEventBorrow<'a> {
    ts: u64,
    #[serde(borrow)]
    pwd: Cow<'a, str>,
    #[serde(borrow)]
    cmd: Cow<'a, str>,
    exit: i32,
    #[serde(default, borrow)]
    prev: Option<Cow<'a, str>>,
}

struct SnapReader<'a> {
    buf: &'a [u8],
}

impl<'a> SnapReader<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    #[inline]
    fn read_exact(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.buf.len() < n {
            return None;
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Some(head)
    }

    #[inline]
    fn read_u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.read_exact(2)?.try_into().ok()?))
    }

    #[inline]
    fn read_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.read_exact(4)?.try_into().ok()?))
    }

    #[inline]
    fn read_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.read_exact(8)?.try_into().ok()?))
    }

    #[inline]
    fn read_i32(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.read_exact(4)?.try_into().ok()?))
    }

    #[inline]
    fn read_str(&mut self) -> Option<&'a str> {
        let len = self.read_u32()? as usize;
        let raw = self.read_exact(len)?;
        std::str::from_utf8(raw).ok()
    }

    #[inline]
    fn read_stats(&mut self) -> Option<CommandStats> {
        let count = self.read_u32()?;
        let last_used = self.read_u64()?;
        let last_exit_code = self.read_i32()?;
        Some(CommandStats {
            count,
            last_used,
            last_exit_code,
        })
    }

    #[inline]
    fn is_eof(&self) -> bool {
        self.buf.is_empty()
    }
}

/// Persists a [`PreparedSnapshot`] atomically using a unique `0o600` temp file + `sync_all` + `rename`.
pub fn write_prepared_snapshot(snap: &PreparedSnapshot) -> std::io::Result<()> {
    if let Some(parent) = snap.snapshot_path.parent() {
        ensure_private_dir(parent)?;
    }
    write_bytes_atomically(&snap.snapshot_path, &snap.bytes)
}

/// Gerencia persistência append-only em `~/.local/share/gesh/events.jsonl`
/// e compactação em snapshot binário v3 (`snapshot.bin`).
#[derive(Debug)]
pub struct Storage {
    path: PathBuf,
    snapshot_path: PathBuf,
    append_file: Option<File>,
    dir_created: bool,
    snapshot_wal_offset: u64,
    wal_size_bytes: u64,
    wal_file_id: Option<(u64, u64)>,
}

impl Clone for Storage {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            snapshot_path: self.snapshot_path.clone(),
            append_file: None,
            dir_created: self.dir_created,
            snapshot_wal_offset: self.snapshot_wal_offset,
            wal_size_bytes: self.wal_size_bytes,
            wal_file_id: None,
        }
    }
}

impl Storage {
    pub fn new(path: PathBuf) -> Self {
        let snapshot_path = path.with_file_name("snapshot.bin");
        Self {
            path,
            snapshot_path,
            append_file: None,
            dir_created: false,
            snapshot_wal_offset: 0,
            wal_size_bytes: 0,
            wal_file_id: None,
        }
    }

    pub fn default_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("gesh").join("events.jsonl");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("gesh")
            .join("events.jsonl")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn snapshot_path(&self) -> &Path {
        &self.snapshot_path
    }

    pub fn wal_size_bytes(&self) -> u64 {
        self.wal_size_bytes
    }

    pub fn wal_bytes_since_snapshot(&self) -> u64 {
        self.wal_size_bytes.saturating_sub(self.snapshot_wal_offset)
    }

    /// Carrega apenas a `DirTree` (mantido para compatibilidade com chamadores existentes).
    pub fn load_into(&mut self, tree: &mut DirTree) -> std::io::Result<usize> {
        self.load_into_inner(tree, None)
    }

    /// Carrega `DirTree` e `MarkovTable` de `snapshot.bin` v3 + cauda do WAL,
    /// ou faz fallback silencioso para replay completo do WAL.
    pub fn load_into_full(
        &mut self,
        tree: &mut DirTree,
        markov: &mut MarkovTable,
    ) -> std::io::Result<usize> {
        self.load_into_inner(tree, Some(markov))
    }

    /// Detects whether the WAL file on disk was replaced (inode change on Unix),
    /// truncated below `wal_size_bytes`, or removed since last observed.
    pub fn check_wal_replaced(&mut self) -> std::io::Result<bool> {
        match fs::metadata(&self.path) {
            Ok(meta) => {
                let current_id = metadata_file_id(&meta);
                let inode_changed = matches!(
                    (self.wal_file_id, current_id),
                    (Some(prev), Some(curr)) if prev != curr
                );
                let shrunk = meta.len() < self.wal_size_bytes;
                if inode_changed || shrunk {
                    self.append_file = None;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if self.wal_size_bytes > 0 || self.append_file.is_some() {
                    self.append_file = None;
                    Ok(true)
                } else {
                    self.wal_file_id = None;
                    Ok(false)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn load_into_inner(
        &mut self,
        tree: &mut DirTree,
        mut markov: Option<&mut MarkovTable>,
    ) -> std::io::Result<usize> {
        let (wal_file_len, wal_file_id) = match fs::metadata(&self.path) {
            Ok(meta) => (meta.len(), metadata_file_id(&meta)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (0, None),
            Err(err) => return Err(err),
        };
        self.wal_size_bytes = wal_file_len;
        self.wal_file_id = wal_file_id;

        let mut loaded_count = 0usize;
        let mut replay_from = 0u64;

        if let Ok(snap_bytes) = fs::read(&self.snapshot_path) {
            if let Some(wal_offset) = validate_snapshot_v3(&snap_bytes, wal_file_len) {
                loaded_count += apply_validated_snapshot_v3(&snap_bytes, tree, markov.as_deref_mut());
                replay_from = wal_offset;
                self.snapshot_wal_offset = wal_offset;
            } else {
                self.snapshot_wal_offset = 0;
            }
        } else {
            self.snapshot_wal_offset = 0;
        }

        if wal_file_len == 0 || replay_from >= wal_file_len {
            return Ok(loaded_count);
        }

        let mut file = fs::File::open(&self.path)?;
        self.wal_file_id = metadata_file_id(&file.metadata()?);
        if replay_from > 0 {
            file.seek(SeekFrom::Start(replay_from))?;
        }
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut line_buf = String::with_capacity(512);

        loop {
            line_buf.clear();
            let n = reader.read_line(&mut line_buf)?;
            if n == 0 {
                break;
            }
            let trimmed = line_buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<HistoryEventBorrow<'_>>(trimmed) {
                let next_id = if ev.pwd.is_empty() {
                    tree.record_global_only_with_id(&ev.cmd, ev.ts, ev.exit)
                } else {
                    tree.record_with_id(&ev.pwd, &ev.cmd, ev.ts, ev.exit)
                };
                if let (Some(m), Some(prev)) = (markov.as_deref_mut(), ev.prev.as_deref()) {
                    if !prev.is_empty() {
                        let prev_id = tree.interner_mut().intern(prev);
                        m.record(&ev.pwd, prev_id, next_id, ev.ts, ev.exit);
                    }
                }
                loaded_count += 1;
            }
        }

        Ok(loaded_count)
    }

    /// Lê apenas novas linhas completas (`\n`-terminadas) gravadas no WAL por outro processo
    /// desde `wal_size_bytes`, atualizando o offset consumido exatamente.
    pub fn reload_tail(
        &mut self,
        mut on_event: impl FnMut(&str, Option<&str>, &str, u64, i32),
    ) -> std::io::Result<usize> {
        let (file_len, stat_id) = match fs::metadata(&self.path) {
            Ok(meta) => (meta.len(), metadata_file_id(&meta)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.wal_file_id = None;
                return Ok(0);
            }
            Err(err) => return Err(err),
        };
        self.wal_file_id = stat_id;
        if file_len <= self.wal_size_bytes {
            return Ok(0);
        }

        let mut file = fs::File::open(&self.path)?;
        self.wal_file_id = metadata_file_id(&file.metadata()?);
        if self.wal_size_bytes > 0 {
            file.seek(SeekFrom::Start(self.wal_size_bytes))?;
        }
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut line_buf = String::with_capacity(512);
        let mut consumed_offset = self.wal_size_bytes;
        let mut count = 0usize;

        loop {
            line_buf.clear();
            let n = reader.read_line(&mut line_buf)?;
            if n == 0 {
                break;
            }
            if !line_buf.ends_with('\n') {
                // Linha incompleta sendo gravada concorrentemente: não avança além da última linha inteira.
                break;
            }
            consumed_offset = consumed_offset.saturating_add(n as u64);

            let trimmed = line_buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<HistoryEventBorrow<'_>>(trimmed) {
                on_event(&ev.pwd, ev.prev.as_deref(), &ev.cmd, ev.ts, ev.exit);
                count += 1;
            }
        }

        self.wal_size_bytes = consumed_offset;
        Ok(count)
    }

    /// Anexa um novo evento ao arquivo em disco, reutilizando o descritor aberto (`0o600`).
    pub fn append(&mut self, event: &HistoryEvent) -> std::io::Result<()> {
        let mut buf = serde_json::to_vec(event).map_err(std::io::Error::other)?;
        buf.push(b'\n');

        let file = self.ensure_append_file()?;
        file.write_all(&buf)?;
        self.wal_size_bytes = self.wal_size_bytes.saturating_add(buf.len() as u64);
        Ok(())
    }

    /// Grava atomicamente um snapshot binário v3 (`snapshot.bin`) contendo `DirTree` e `MarkovTable`.
    pub fn compact(&mut self, tree: &DirTree) -> std::io::Result<()> {
        self.compact_full(tree, None)
    }

    /// Versão completa de `compact` incluindo transições de Markov na versão 3 do snapshot.
    pub fn compact_full(
        &mut self,
        tree: &DirTree,
        markov: Option<&MarkovTable>,
    ) -> std::io::Result<()> {
        self.ensure_parent_dir()?;
        let wal_offset = self.current_wal_offset()?;
        let bytes = serialize_snapshot_v3(wal_offset, tree, markov)?;
        let snap = PreparedSnapshot {
            snapshot_path: self.snapshot_path.clone(),
            bytes,
        };
        write_prepared_snapshot(&snap)?;
        self.snapshot_wal_offset = wal_offset;
        Ok(())
    }

    /// Prepara um snapshot v3 em memória quando o delta do WAL exceder 256 KB, sem gravar em disco.
    pub fn prepare_auto_compact_v3(
        &mut self,
        tree: &DirTree,
        markov: Option<&MarkovTable>,
    ) -> std::io::Result<Option<PreparedSnapshot>> {
        if self.wal_bytes_since_snapshot() <= AUTO_COMPACT_THRESHOLD_BYTES {
            return Ok(None);
        }
        self.ensure_parent_dir()?;
        let wal_offset = self.current_wal_offset()?;
        let bytes = serialize_snapshot_v3(wal_offset, tree, markov)?;
        self.snapshot_wal_offset = wal_offset;
        Ok(Some(PreparedSnapshot {
            snapshot_path: self.snapshot_path.clone(),
            bytes,
        }))
    }

    /// Dispara compactação automática quando o WAL cresceu mais de 256 KB além do último snapshot.
    pub fn maybe_auto_compact(&mut self, tree: &DirTree) -> std::io::Result<bool> {
        self.maybe_auto_compact_full(tree, None)
    }

    /// Dispara compactação automática gravando também o `MarkovTable`.
    pub fn maybe_auto_compact_full(
        &mut self,
        tree: &DirTree,
        markov: Option<&MarkovTable>,
    ) -> std::io::Result<bool> {
        if self.wal_bytes_since_snapshot() > AUTO_COMPACT_THRESHOLD_BYTES {
            self.compact_full(tree, markov)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Lê todos os eventos válidos de `events.jsonl` junto com o tamanho atual em bytes.
    pub(crate) fn read_all_events(&mut self) -> std::io::Result<(Vec<HistoryEvent>, u64)> {
        let wal_bytes = self.current_wal_offset()?;
        if wal_bytes == 0 {
            return Ok((Vec::new(), 0));
        }

        let file = File::open(&self.path)?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut line_buf = String::with_capacity(512);
        let mut events = Vec::new();

        loop {
            line_buf.clear();
            let n = reader.read_line(&mut line_buf)?;
            if n == 0 {
                break;
            }
            let trimmed = line_buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<HistoryEvent>(trimmed) {
                events.push(ev);
            }
        }

        Ok((events, wal_bytes))
    }

    /// Reescreve `events.jsonl` atomicamente com permissão `0o600` e reabre estado consistente.
    pub(crate) fn rewrite_events(&mut self, events: &[HistoryEvent]) -> std::io::Result<u64> {
        self.ensure_parent_dir()?;
        self.append_file = None;

        let (tmp_path, file) = open_unique_temp_file(&self.path)?;
        let write_result = (|| -> std::io::Result<()> {
            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            for ev in events {
                let json = serde_json::to_string(ev).map_err(std::io::Error::other)?;
                writer.write_all(json.as_bytes())?;
                writer.write_all(b"\n")?;
            }
            let inner = writer.into_inner().map_err(|e| e.into_error())?;
            inner.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        fs::rename(&tmp_path, &self.path)?;
        let meta = fs::metadata(&self.path)?;
        let new_len = meta.len();
        self.wal_size_bytes = new_len;
        self.wal_file_id = metadata_file_id(&meta);
        self.snapshot_wal_offset = 0;
        if self.snapshot_path.exists() {
            let _ = fs::remove_file(&self.snapshot_path);
        }
        Ok(new_len)
    }

    /// Importa comandos de um arquivo `~/.bash_history` como seed no histórico global.
    pub fn import_bash_history(
        &mut self,
        bash_history: &Path,
        now_secs: u64,
        scrub_secrets: bool,
    ) -> std::io::Result<usize> {
        let bytes = fs::read(bash_history)?;
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let mut pending_ts: Option<u64> = None;
        let mut events = Vec::new();

        for (i, raw) in lines.iter().enumerate() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(ts_str) = line.strip_prefix('#') {
                if let Ok(ts) = ts_str.parse::<u64>() {
                    pending_ts = Some(ts);
                    continue;
                }
            }
            if scrub_secrets && contains_secret(line) {
                pending_ts = None;
                continue;
            }

            let ts = pending_ts.take().unwrap_or_else(|| {
                let offset = (total.saturating_sub(i)) as u64 * 60;
                now_secs.saturating_sub(offset)
            });

            events.push(HistoryEvent {
                ts,
                pwd: String::new(),
                cmd: line.to_string(),
                exit: 0,
                prev: None,
            });
        }

        self.append_imported_events(events)
    }

    /// Importa histórico do Zsh (`: <ts>:<dur>;<cmd>` e linhas simples).
    pub fn import_zsh_history(
        &mut self,
        zsh_history: &Path,
        now_secs: u64,
        scrub_secrets: bool,
    ) -> std::io::Result<usize> {
        let bytes = fs::read(zsh_history)?;
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let mut events = Vec::new();

        for (i, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (ts_opt, cmd) = parse_zsh_line(trimmed);
            if cmd.is_empty() || (scrub_secrets && contains_secret(cmd)) {
                continue;
            }
            let ts = ts_opt.unwrap_or_else(|| {
                let offset = (total.saturating_sub(i)) as u64 * 60;
                now_secs.saturating_sub(offset)
            });
            events.push(HistoryEvent {
                ts,
                pwd: String::new(),
                cmd: cmd.to_string(),
                exit: 0,
                prev: None,
            });
        }

        self.append_imported_events(events)
    }

    /// Importa histórico do Fish (`- cmd: ...` + `when: <ts>` estilo YAML, desescapando `\n`/`\\`).
    pub fn import_fish_history(
        &mut self,
        fish_history: &Path,
        now_secs: u64,
        scrub_secrets: bool,
    ) -> std::io::Result<usize> {
        let bytes = fs::read(fish_history)?;
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();

        let mut events = Vec::new();
        let mut pending_cmd: Option<(String, usize)> = None;
        let mut pending_ts: Option<u64> = None;

        let flush_entry = |pending_cmd: &mut Option<(String, usize)>,
                           pending_ts: &mut Option<u64>,
                           events: &mut Vec<HistoryEvent>| {
            if let Some((cmd, line_idx)) = pending_cmd.take() {
                let ts = pending_ts.take().unwrap_or_else(|| {
                    let offset = (total.saturating_sub(line_idx)) as u64 * 60;
                    now_secs.saturating_sub(offset)
                });
                let trimmed = cmd.trim();
                if !trimmed.is_empty() && !(scrub_secrets && contains_secret(trimmed)) {
                    events.push(HistoryEvent {
                        ts,
                        pwd: String::new(),
                        cmd: trimmed.to_string(),
                        exit: 0,
                        prev: None,
                    });
                }
            } else {
                *pending_ts = None;
            }
        };

        for (i, raw) in lines.iter().enumerate() {
            let line = raw.trim_end_matches('\r');
            if let Some(raw_cmd) = line.strip_prefix("- cmd: ") {
                flush_entry(&mut pending_cmd, &mut pending_ts, &mut events);
                pending_cmd = Some((unescape_fish_cmd(raw_cmd), i));
            } else if let Some(when_raw) = line.trim_start().strip_prefix("when:") {
                if pending_cmd.is_some() {
                    if let Ok(ts) = when_raw.trim().parse::<u64>() {
                        pending_ts = Some(ts);
                    }
                }
            }
        }
        flush_entry(&mut pending_cmd, &mut pending_ts, &mut events);

        self.append_imported_events(events)
    }

    fn current_wal_offset(&mut self) -> std::io::Result<u64> {
        let wal_offset = if let Some(file) = &mut self.append_file {
            file.flush()?;
            let meta = file.metadata()?;
            self.wal_file_id = metadata_file_id(&meta);
            meta.len()
        } else {
            match fs::metadata(&self.path) {
                Ok(meta) => {
                    self.wal_file_id = metadata_file_id(&meta);
                    meta.len()
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.wal_file_id = None;
                    0
                }
                Err(err) => return Err(err),
            }
        };
        self.wal_size_bytes = wal_offset;
        Ok(wal_offset)
    }

    fn append_imported_events(&mut self, events: Vec<HistoryEvent>) -> std::io::Result<usize> {
        self.ensure_parent_dir()?;
        self.append_file = None;

        let out = open_private_append(&self.path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, out);
        let mut imported = 0usize;

        for ev in &events {
            if let Ok(json) = serde_json::to_string(ev) {
                writeln!(writer, "{json}")?;
                imported += 1;
            }
        }

        let file = writer.into_inner().map_err(|e| e.into_error())?;
        let meta = file.metadata()?;
        self.wal_size_bytes = meta.len();
        self.wal_file_id = metadata_file_id(&meta);
        self.append_file = Some(file);

        Ok(imported)
    }

    fn ensure_parent_dir(&mut self) -> std::io::Result<()> {
        if !self.dir_created {
            if let Some(parent) = self.path.parent() {
                ensure_private_dir(parent)?;
            }
            self.dir_created = true;
        }
        Ok(())
    }

    fn ensure_append_file(&mut self) -> std::io::Result<&mut File> {
        if self.append_file.is_none() {
            self.ensure_parent_dir()?;
            let file = open_private_append(&self.path)?;
            let meta = file.metadata()?;
            self.wal_size_bytes = meta.len();
            self.wal_file_id = metadata_file_id(&meta);
            self.append_file = Some(file);
        }
        Ok(self.append_file.as_mut().unwrap())
    }
}

#[cfg(unix)]
fn metadata_file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn metadata_file_id(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn current_euid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let check_dir_meta = |meta: &fs::Metadata| -> std::io::Result<()> {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing symlink or non-directory path: {}",
                        dir.display()
                    ),
                ));
            }
            if let Some(euid) = current_euid() {
                if meta.uid() != euid {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "refusing directory not owned by current user: {}",
                            dir.display()
                        ),
                    ));
                }
            }
            Ok(())
        };

        match fs::symlink_metadata(dir) {
            Ok(meta) => check_dir_meta(&meta)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        fs::create_dir_all(dir)?;
        let meta = fs::symlink_metadata(dir)?;
        check_dir_meta(&meta)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn open_private_append(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refusing symlink target: {}", path.display()),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }

    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        {
            // O_NOFOLLOW on Linux x86/x86_64 (no libc dependency under #![forbid(unsafe_code)])
            opts.custom_flags(0o400000);
        }
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let lmeta = fs::symlink_metadata(path)?;
        let fmeta = file.metadata()?;
        if lmeta.file_type().is_symlink()
            || !fmeta.is_file()
            || lmeta.dev() != fmeta.dev()
            || lmeta.ino() != fmeta.ino()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing non-regular or replaced file: {}", path.display()),
            ));
        }
        if let Some(euid) = current_euid() {
            if fmeta.uid() != euid || lmeta.uid() != euid {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refusing file not owned by current user: {}", path.display()),
                ));
            }
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn open_unique_temp_file(target_path: &Path) -> std::io::Result<(PathBuf, File)> {
    let base_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let pid = std::process::id();

    for _ in 0..32 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = target_path.with_file_name(format!("{base_name}.tmp.{pid}.{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp_path) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(0o600))?;
                }
                return Ok((tmp_path, file));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary snapshot file",
    ))
}

fn write_bytes_atomically(target_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let (tmp_path, mut file) = open_unique_temp_file(target_path)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn serialize_snapshot_v3(
    wal_offset: u64,
    tree: &DirTree,
    markov: Option<&MarkovTable>,
) -> std::io::Result<Vec<u8>> {
    let interner = tree.interner();
    let cmd_count = u32::try_from(interner.len())
        .map_err(|_| std::io::Error::other("interner len exceeded u32::MAX"))?;

    // Collect unique directory table across DirTree groups and Markov directory groups.
    let mut dir_to_id: FxHashMap<&str, u32> = FxHashMap::default();
    let mut dir_list: Vec<&str> = Vec::new();
    let mut dir_group_count = 0u32;

    tree.for_each_dir_grouped(|pwd, _| {
        dir_group_count = dir_group_count
            .checked_add(1)
            .expect("dir_group_count overflow");
        if !dir_to_id.contains_key(pwd) {
            let id = dir_list.len() as u32;
            dir_to_id.insert(pwd, id);
            dir_list.push(pwd);
        }
    });

    let mut markov_dir_group_count = 0u32;
    if let Some(m) = markov {
        m.for_each_dir_group(|pwd, _| {
            markov_dir_group_count = markov_dir_group_count
                .checked_add(1)
                .expect("markov_dir_group_count overflow");
            if !dir_to_id.contains_key(pwd) {
                let id = dir_list.len() as u32;
                dir_to_id.insert(pwd, id);
                dir_list.push(pwd);
            }
        });
    }

    let dir_count = u32::try_from(dir_list.len())
        .map_err(|_| std::io::Error::other("dir_count exceeded u32::MAX"))?;
    let global_count = u32::try_from(tree.global_len())
        .map_err(|_| std::io::Error::other("global_len exceeded u32::MAX"))?;
    let markov_global_count = u32::try_from(
        markov.map_or(0, MarkovTable::global_transition_count),
    )
    .map_err(|_| std::io::Error::other("markov_global_count exceeded u32::MAX"))?;

    let approx_cap = 64
        + interner.len() * 32
        + dir_list.len() * 40
        + tree.global_len() * 20
        + dir_group_count as usize * 64;
    let mut buf = Vec::with_capacity(approx_cap);

    // 1. Header
    buf.extend_from_slice(SNAPSHOT_MAGIC);
    buf.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    buf.extend_from_slice(&wal_offset.to_le_bytes());

    // 2. Command String Table
    buf.extend_from_slice(&cmd_count.to_le_bytes());
    for cmd in interner.as_slice() {
        push_str(&mut buf, cmd, "command")?;
    }

    // 3. Dir String Table
    buf.extend_from_slice(&dir_count.to_le_bytes());
    for pwd in &dir_list {
        push_str(&mut buf, pwd, "pwd")?;
    }

    // 4. Global stats
    buf.extend_from_slice(&global_count.to_le_bytes());
    tree.for_each_global_ids(|id, stats| {
        buf.extend_from_slice(&id.as_u32().to_le_bytes());
        push_stats(&mut buf, stats);
    });

    // 5. Grouped dir entries
    buf.extend_from_slice(&dir_group_count.to_le_bytes());
    tree.for_each_dir_grouped(|pwd, trie| {
        let dir_id = dir_to_id[pwd];
        let entry_count = trie.len() as u32;
        buf.extend_from_slice(&dir_id.to_le_bytes());
        buf.extend_from_slice(&entry_count.to_le_bytes());
        trie.for_each_entry(|id, stats| {
            buf.extend_from_slice(&id.as_u32().to_le_bytes());
            push_stats(&mut buf, stats);
        });
    });

    // 6. Markov global
    buf.extend_from_slice(&markov_global_count.to_le_bytes());
    if let Some(m) = markov {
        m.for_each_global(|prev_id, next_id, stats| {
            buf.extend_from_slice(&prev_id.as_u32().to_le_bytes());
            buf.extend_from_slice(&next_id.as_u32().to_le_bytes());
            buf.extend_from_slice(&stats.count.to_le_bytes());
            buf.extend_from_slice(&stats.last_used.to_le_bytes());
        });
    }

    // 7. Markov dir
    buf.extend_from_slice(&markov_dir_group_count.to_le_bytes());
    if let Some(m) = markov {
        m.for_each_dir_group(|pwd, dir_map| {
            let dir_id = dir_to_id[pwd];
            let trans_count: u32 = dir_map.values().map(|v| v.len() as u32).sum();
            buf.extend_from_slice(&dir_id.to_le_bytes());
            buf.extend_from_slice(&trans_count.to_le_bytes());
            for (&prev_id, list) in dir_map {
                for &(next_id, stats) in list {
                    buf.extend_from_slice(&prev_id.as_u32().to_le_bytes());
                    buf.extend_from_slice(&next_id.as_u32().to_le_bytes());
                    buf.extend_from_slice(&stats.count.to_le_bytes());
                    buf.extend_from_slice(&stats.last_used.to_le_bytes());
                }
            }
        });
    }

    Ok(buf)
}

#[inline]
fn push_str(buf: &mut Vec<u8>, s: &str, label: &str) -> std::io::Result<()> {
    let len = u32::try_from(s.len())
        .map_err(|_| std::io::Error::other(format!("{label} length exceeded u32::MAX")))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

#[inline]
fn push_stats(buf: &mut Vec<u8>, stats: CommandStats) {
    buf.extend_from_slice(&stats.count.to_le_bytes());
    buf.extend_from_slice(&stats.last_used.to_le_bytes());
    buf.extend_from_slice(&stats.last_exit_code.to_le_bytes());
}

fn validate_snapshot_v3(bytes: &[u8], wal_file_len: u64) -> Option<u64> {
    let mut r = SnapReader::new(bytes);
    let magic = r.read_exact(4)?;
    if magic != SNAPSHOT_MAGIC {
        return None;
    }
    let version = r.read_u16()?;
    if version != SNAPSHOT_VERSION {
        return None;
    }
    let wal_offset = r.read_u64()?;
    if wal_offset > wal_file_len {
        return None;
    }

    let cmd_count = r.read_u32()?;
    for _ in 0..cmd_count {
        let _cmd = r.read_str()?;
    }

    let dir_count = r.read_u32()?;
    for _ in 0..dir_count {
        let _pwd = r.read_str()?;
    }

    let global_count = r.read_u32()?;
    for _ in 0..global_count {
        let cmd_id = r.read_u32()?;
        if cmd_id >= cmd_count {
            return None;
        }
        let _stats = r.read_stats()?;
    }

    let dir_group_count = r.read_u32()?;
    for _ in 0..dir_group_count {
        let dir_id = r.read_u32()?;
        if dir_id >= dir_count {
            return None;
        }
        let entry_count = r.read_u32()?;
        for _ in 0..entry_count {
            let cmd_id = r.read_u32()?;
            if cmd_id >= cmd_count {
                return None;
            }
            let _stats = r.read_stats()?;
        }
    }

    let markov_global_count = r.read_u32()?;
    for _ in 0..markov_global_count {
        let prev_id = r.read_u32()?;
        let next_id = r.read_u32()?;
        if prev_id >= cmd_count || next_id >= cmd_count {
            return None;
        }
        let _count = r.read_u32()?;
        let _last_used = r.read_u64()?;
    }

    let markov_dir_group_count = r.read_u32()?;
    for _ in 0..markov_dir_group_count {
        let dir_id = r.read_u32()?;
        if dir_id >= dir_count {
            return None;
        }
        let trans_count = r.read_u32()?;
        for _ in 0..trans_count {
            let prev_id = r.read_u32()?;
            let next_id = r.read_u32()?;
            if prev_id >= cmd_count || next_id >= cmd_count {
                return None;
            }
            let _count = r.read_u32()?;
            let _last_used = r.read_u64()?;
        }
    }

    if !r.is_eof() {
        return None;
    }
    Some(wal_offset)
}

fn apply_validated_snapshot_v3(
    bytes: &[u8],
    tree: &mut DirTree,
    mut markov: Option<&mut MarkovTable>,
) -> usize {
    let mut r = SnapReader::new(bytes);
    let _magic = r.read_exact(4).unwrap();
    let _version = r.read_u16().unwrap();
    let _wal_offset = r.read_u64().unwrap();

    let cmd_count = r.read_u32().unwrap();
    let mut cmd_strings: Vec<Box<str>> = Vec::with_capacity(cmd_count as usize);
    for _ in 0..cmd_count {
        cmd_strings.push(r.read_str().unwrap().into());
    }
    let interner = CommandInterner::from_unique_strings(cmd_strings);
    *tree = DirTree::from_interner(interner);

    let dir_count = r.read_u32().unwrap();
    let mut dir_pwds: Vec<&str> = Vec::with_capacity(dir_count as usize);
    let mut dir_nodes: Vec<usize> = Vec::with_capacity(dir_count as usize);
    for _ in 0..dir_count {
        let pwd = r.read_str().unwrap();
        dir_pwds.push(pwd);
        dir_nodes.push(tree.ensure_dir(pwd));
    }

    let global_count = r.read_u32().unwrap();
    for _ in 0..global_count {
        let cmd_id = CmdId::from_raw(r.read_u32().unwrap());
        let stats = r.read_stats().unwrap();
        tree.insert_global_with_id(cmd_id, stats);
    }

    let mut total_dir_entries = 0usize;
    let dir_group_count = r.read_u32().unwrap();
    for _ in 0..dir_group_count {
        let dir_id = r.read_u32().unwrap() as usize;
        let node_idx = dir_nodes[dir_id];
        let entry_count = r.read_u32().unwrap();
        total_dir_entries += entry_count as usize;
        for _ in 0..entry_count {
            let cmd_id = CmdId::from_raw(r.read_u32().unwrap());
            let stats = r.read_stats().unwrap();
            tree.insert_dir_node_with_id(node_idx, cmd_id, stats);
        }
    }

    let markov_global_count = r.read_u32().unwrap();
    for _ in 0..markov_global_count {
        let prev_id = CmdId::from_raw(r.read_u32().unwrap());
        let next_id = CmdId::from_raw(r.read_u32().unwrap());
        let count = r.read_u32().unwrap();
        let last_used = r.read_u64().unwrap();
        if let Some(m) = markov.as_deref_mut() {
            m.insert_global_stats(
                prev_id,
                next_id,
                CommandStats {
                    count,
                    last_used,
                    last_exit_code: 0,
                },
            );
        }
    }

    let markov_dir_group_count = r.read_u32().unwrap();
    for _ in 0..markov_dir_group_count {
        let dir_id = r.read_u32().unwrap() as usize;
        let pwd = dir_pwds[dir_id];
        let trans_count = r.read_u32().unwrap();
        for _ in 0..trans_count {
            let prev_id = CmdId::from_raw(r.read_u32().unwrap());
            let next_id = CmdId::from_raw(r.read_u32().unwrap());
            let count = r.read_u32().unwrap();
            let last_used = r.read_u64().unwrap();
            if let Some(m) = markov.as_deref_mut() {
                m.insert_dir_stats(
                    pwd,
                    prev_id,
                    next_id,
                    CommandStats {
                        count,
                        last_used,
                        last_exit_code: 0,
                    },
                );
            }
        }
    }

    (global_count as usize) + total_dir_entries
}

fn parse_zsh_line(line: &str) -> (Option<u64>, &str) {
    if let Some(rest) = line.strip_prefix(": ") {
        if let Some((meta, cmd)) = rest.split_once(';') {
            if let Some(ts_part) = meta.split(':').next() {
                if let Ok(ts) = ts_part.trim().parse::<u64>() {
                    return (Some(ts), cmd.trim());
                }
            }
        }
    }
    (None, line.trim())
}

fn unescape_fish_cmd(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    type TreeState = (Vec<(String, CommandStats)>, Vec<(String, String, CommandStats)>);

    fn collect_tree_state(tree: &DirTree) -> TreeState {
        let mut globals = Vec::new();
        tree.for_each_global(|cmd, stats| globals.push((cmd.to_string(), stats)));
        globals.sort_by(|a, b| a.0.cmp(&b.0));

        let mut dirs = Vec::new();
        tree.for_each_dir_entry(|pwd, cmd, stats| {
            dirs.push((pwd.to_string(), cmd.to_string(), stats))
        });
        dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        (globals, dirs)
    }

    #[cfg(unix)]
    #[test]
    fn storage_creates_private_0700_dir_and_0600_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("private_gesh");
        let db_path = data_dir.join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();
        let ev = HistoryEvent {
            ts: 100,
            pwd: "/proj".to_string(),
            cmd: "cargo test".to_string(),
            exit: 0,
            prev: None,
        };
        tree.record(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
        storage.append(&ev).unwrap();
        storage.compact(&tree).unwrap();

        let dir_mode = fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777;
        let wal_mode = fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        let snap_mode = fs::metadata(storage.snapshot_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(wal_mode, 0o600);
        assert_eq!(snap_mode, 0o600);
    }

    #[test]
    fn snapshot_v3_plus_wal_tail_matches_full_wal_replay() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();
        let mut markov = MarkovTable::new();

        let initial_events = [
            HistoryEvent {
                ts: 100,
                pwd: "/home/u/proj".to_string(),
                cmd: "cargo test".to_string(),
                exit: 0,
                prev: None,
            },
            HistoryEvent {
                ts: 200,
                pwd: "/home/u/proj".to_string(),
                cmd: "cargo build".to_string(),
                exit: 1,
                prev: Some("cargo test".to_string()),
            },
            HistoryEvent {
                ts: 250,
                pwd: String::new(),
                cmd: "git status".to_string(),
                exit: 0,
                prev: None,
            },
        ];

        for ev in &initial_events {
            let next_id = if ev.pwd.is_empty() {
                tree.record_global_only_with_id(&ev.cmd, ev.ts, ev.exit)
            } else {
                tree.record_with_id(&ev.pwd, &ev.cmd, ev.ts, ev.exit)
            };
            if let Some(prev) = &ev.prev {
                let prev_id = tree.interner_mut().intern(prev);
                markov.record(&ev.pwd, prev_id, next_id, ev.ts, ev.exit);
            }
            storage.append(ev).unwrap();
        }

        storage.compact_full(&tree, Some(&markov)).unwrap();
        assert!(storage.snapshot_path().exists());

        // Append trailing WAL events after snapshot (including escaped JSON strings & Markov prev).
        let tail_events = [
            HistoryEvent {
                ts: 300,
                pwd: "/home/u/proj".to_string(),
                cmd: "cargo test".to_string(),
                exit: 0,
                prev: Some("cargo build".to_string()),
            },
            HistoryEvent {
                ts: 350,
                pwd: "/home/u/other".to_string(),
                cmd: "echo \"hello\\nworld\"".to_string(),
                exit: 0,
                prev: None,
            },
        ];
        for ev in &tail_events {
            let next_id = tree.record_with_id(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
            if let Some(prev) = &ev.prev {
                let prev_id = tree.interner_mut().intern(prev);
                markov.record(&ev.pwd, prev_id, next_id, ev.ts, ev.exit);
            }
            storage.append(ev).unwrap();
        }

        // Load with snapshot v3 + WAL tail
        let mut snap_storage = Storage::new(db_path.clone());
        let mut snap_tree = DirTree::new();
        let mut snap_markov = MarkovTable::new();
        snap_storage
            .load_into_full(&mut snap_tree, &mut snap_markov)
            .unwrap();

        // Compare against full WAL replay without snapshot
        fs::remove_file(snap_storage.snapshot_path()).unwrap();
        let mut wal_storage = Storage::new(db_path);
        let mut wal_tree = DirTree::new();
        let mut wal_markov = MarkovTable::new();
        wal_storage
            .load_into_full(&mut wal_tree, &mut wal_markov)
            .unwrap();

        assert_eq!(collect_tree_state(&snap_tree), collect_tree_state(&wal_tree));
        assert_eq!(
            snap_markov.global_transition_count(),
            wal_markov.global_transition_count()
        );
        assert_eq!(
            snap_markov.dir_transition_count(),
            wal_markov.dir_transition_count()
        );
    }

    #[test]
    fn v2_and_corrupt_snapshots_fall_back_to_full_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();
        let mut markov = MarkovTable::new();
        for i in 0..5 {
            let ev = HistoryEvent {
                ts: 1000 + i,
                pwd: "/proj/app".to_string(),
                cmd: format!("cargo check -p p{i}"),
                exit: 0,
                prev: (i > 0).then(|| format!("cargo check -p p{}", i - 1)),
            };
            let next_id = tree.record_with_id(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
            if let Some(prev) = &ev.prev {
                let prev_id = tree.interner_mut().intern(prev);
                markov.record(&ev.pwd, prev_id, next_id, ev.ts, ev.exit);
            }
            storage.append(&ev).unwrap();
        }
        storage.compact_full(&tree, Some(&markov)).unwrap();
        let valid_snap = fs::read(storage.snapshot_path()).unwrap();

        // 0) Version 2 snapshot safely falls back to full WAL replay
        let mut v2_snap = Vec::new();
        v2_snap.extend_from_slice(SNAPSHOT_MAGIC);
        v2_snap.extend_from_slice(&2u16.to_le_bytes());
        v2_snap.extend_from_slice(&0u64.to_le_bytes());
        v2_snap.extend_from_slice(&0u32.to_le_bytes());
        v2_snap.extend_from_slice(&0u32.to_le_bytes());
        v2_snap.extend_from_slice(&0u32.to_le_bytes());
        v2_snap.extend_from_slice(&0u32.to_le_bytes());
        fs::write(storage.snapshot_path(), &v2_snap).unwrap();
        let mut loaded_v2 = DirTree::new();
        let mut loaded_m_v2 = MarkovTable::new();
        let mut s0 = Storage::new(db_path.clone());
        assert_eq!(s0.load_into_full(&mut loaded_v2, &mut loaded_m_v2).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded_v2), collect_tree_state(&tree));
        assert_eq!(loaded_m_v2.global_transition_count(), 4);

        // 1) Bad magic
        let mut bad_magic = valid_snap.clone();
        bad_magic[0] = b'X';
        fs::write(storage.snapshot_path(), &bad_magic).unwrap();
        let mut loaded = DirTree::new();
        let mut s1 = Storage::new(db_path.clone());
        assert_eq!(s1.load_into(&mut loaded).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded), collect_tree_state(&tree));

        // 2) Truncated snapshot
        fs::write(storage.snapshot_path(), &valid_snap[..valid_snap.len() / 2]).unwrap();
        let mut loaded2 = DirTree::new();
        let mut s2 = Storage::new(db_path.clone());
        assert_eq!(s2.load_into(&mut loaded2).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded2), collect_tree_state(&tree));

        // 3) Trailing garbage
        let mut with_garbage = valid_snap.clone();
        with_garbage.extend_from_slice(&[1, 2, 3]);
        fs::write(storage.snapshot_path(), &with_garbage).unwrap();
        let mut loaded3 = DirTree::new();
        let mut s3 = Storage::new(db_path.clone());
        assert_eq!(s3.load_into(&mut loaded3).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded3), collect_tree_state(&tree));

        // 4) Out-of-bounds cmd_id in snapshot v3 falls back to WAL
        let mut oob_cmd = Vec::new();
        oob_cmd.extend_from_slice(SNAPSHOT_MAGIC);
        oob_cmd.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        oob_cmd.extend_from_slice(&0u64.to_le_bytes());
        oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // cmd_count = 0
        oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // dir_count = 0
        oob_cmd.extend_from_slice(&1u32.to_le_bytes()); // global_count = 1
        oob_cmd.extend_from_slice(&99u32.to_le_bytes()); // OOB cmd_id = 99!
        oob_cmd.extend_from_slice(&1u32.to_le_bytes());
        oob_cmd.extend_from_slice(&1u64.to_le_bytes());
        oob_cmd.extend_from_slice(&0i32.to_le_bytes());
        oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // dir_group_count = 0
        oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // markov_global_count = 0
        oob_cmd.extend_from_slice(&0u32.to_le_bytes()); // markov_dir_group_count = 0
        fs::write(storage.snapshot_path(), &oob_cmd).unwrap();
        let mut loaded4 = DirTree::new();
        let mut s4 = Storage::new(db_path.clone());
        assert_eq!(s4.load_into(&mut loaded4).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded4), collect_tree_state(&tree));

        // 5) wal_offset > wal_file_len
        let mut bad_offset = valid_snap;
        bad_offset[6..14].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(storage.snapshot_path(), &bad_offset).unwrap();
        let mut loaded5 = DirTree::new();
        let mut s5 = Storage::new(db_path);
        assert_eq!(s5.load_into(&mut loaded5).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded5), collect_tree_state(&tree));
    }

    #[test]
    fn prepared_snapshot_writes_atomically_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();
        let mut markov = MarkovTable::new();
        let payload = "echo ".to_string() + &"a".repeat(200);

        let mut prepared = None;
        for i in 0..1500u64 {
            let cmd = format!("{payload}_{i:04}");
            let ev = HistoryEvent {
                ts: 1_700_000_000 + i,
                pwd: "/work/repo".to_string(),
                cmd: cmd.clone(),
                exit: 0,
                prev: None,
            };
            tree.record(&ev.pwd, &cmd, ev.ts, ev.exit);
            storage.append(&ev).unwrap();
            if let Some(p) = storage.prepare_auto_compact_v3(&tree, Some(&markov)).unwrap() {
                prepared = Some(p);
                break;
            }
        }

        let snap = prepared.expect("expected PreparedSnapshot once WAL exceeded 256 KB");
        write_prepared_snapshot(&snap).unwrap();
        assert!(storage.snapshot_path().exists());

        let mut reloaded_storage = Storage::new(db_path);
        let mut reloaded_tree = DirTree::new();
        reloaded_storage
            .load_into_full(&mut reloaded_tree, &mut markov)
            .unwrap();
        assert_eq!(
            collect_tree_state(&reloaded_tree),
            collect_tree_state(&tree)
        );
    }

    #[test]
    fn auto_compact_triggers_above_256kb_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();
        let payload = "echo ".to_string() + &"a".repeat(200);

        let mut compacted_count = 0usize;
        for i in 0..1500u64 {
            let cmd = format!("{payload}_{i:04}");
            let ev = HistoryEvent {
                ts: 1_700_000_000 + i,
                pwd: "/work/repo".to_string(),
                cmd: cmd.clone(),
                exit: 0,
                prev: None,
            };
            tree.record(&ev.pwd, &cmd, ev.ts, ev.exit);
            storage.append(&ev).unwrap();
            if storage.maybe_auto_compact(&tree).unwrap() {
                compacted_count += 1;
            }
        }

        assert!(
            compacted_count >= 1,
            "expected maybe_auto_compact to trigger once WAL exceeded 256 KB"
        );
        assert!(storage.snapshot_path().exists());
        assert!(storage.wal_bytes_since_snapshot() <= AUTO_COMPACT_THRESHOLD_BYTES);

        let mut reloaded_storage = Storage::new(db_path);
        let mut reloaded_tree = DirTree::new();
        reloaded_storage.load_into(&mut reloaded_tree).unwrap();
        assert_eq!(
            collect_tree_state(&reloaded_tree),
            collect_tree_state(&tree)
        );
    }

    #[test]
    fn zsh_and_fish_importers_parse_and_scrub_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");
        let zsh_path = dir.path().join(".zsh_history");
        let fish_path = dir.path().join("fish_history");

        fs::write(
            &zsh_path,
            ": 1700000100:0;cargo test\n\
             : 1700000200:5;GITHUB_TOKEN=ghp_secret123 git push\n\
             plain_command --flag\n",
        )
        .unwrap();

        fs::write(
            &fish_path,
            "- cmd: echo hello\\nworld\\\\test\n  when: 1700000300\n  paths:\n    - README.md\n\
             - cmd: curl -H 'Bearer tok_abc123' https://x\n  when: 1700000400\n\
             - cmd: git status\n",
        )
        .unwrap();

        let mut storage = Storage::new(db_path.clone());
        let zsh_n = storage.import_zsh_history(&zsh_path, 1_750_000_000, true).unwrap();
        assert_eq!(zsh_n, 2);

        let fish_n = storage
            .import_fish_history(&fish_path, 1_750_000_000, true)
            .unwrap();
        assert_eq!(fish_n, 2);

        let mut tree = DirTree::new();
        let mut reload_storage = Storage::new(db_path);
        reload_storage.load_into(&mut tree).unwrap();

        let mut cmds = Vec::new();
        tree.for_each_global(|cmd, stats| cmds.push((cmd.to_string(), stats)));
        assert_eq!(cmds.len(), 4);
        assert!(cmds.iter().any(|(c, s)| c == "cargo test" && s.last_used == 1_700_000_100));
        assert!(cmds.iter().any(|(c, _)| c == "plain_command --flag"));
        assert!(cmds
            .iter()
            .any(|(c, s)| c == "echo hello\nworld\\test" && s.last_used == 1_700_000_300));
        assert!(cmds.iter().any(|(c, _)| c == "git status"));
    }

    #[test]
    fn reload_tail_consumes_only_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let ev1 = HistoryEvent {
            ts: 100,
            pwd: "/a".to_string(),
            cmd: "ls -la".to_string(),
            exit: 0,
            prev: None,
        };
        storage.append(&ev1).unwrap();

        let mut reader_storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();
        assert_eq!(reader_storage.load_into(&mut tree).unwrap(), 1);

        let ev2 = HistoryEvent {
            ts: 200,
            pwd: "/a".to_string(),
            cmd: "cargo check".to_string(),
            exit: 0,
            prev: Some("ls -la".to_string()),
        };
        let mut file = OpenOptions::new().append(true).open(&db_path).unwrap();
        writeln!(file, "{}", serde_json::to_string(&ev2).unwrap()).unwrap();
        write!(file, "{{\"ts\":300,\"pwd\":\"/a\",\"cmd\":\"partial").unwrap();
        file.flush().unwrap();

        let mut replayed = Vec::new();
        let count1 = reader_storage
            .reload_tail(|pwd, prev, cmd, ts, exit| {
                replayed.push((pwd.to_string(), prev.map(str::to_string), cmd.to_string(), ts, exit));
            })
            .unwrap();
        assert_eq!(count1, 1);
        assert_eq!(replayed[0].2, "cargo check");
        assert_eq!(replayed[0].1.as_deref(), Some("ls -la"));

        writeln!(file, "_done\",\"exit\":0}}").unwrap();
        file.flush().unwrap();
        replayed.clear();

        let count2 = reader_storage
            .reload_tail(|pwd, prev, cmd, ts, exit| {
                replayed.push((pwd.to_string(), prev.map(str::to_string), cmd.to_string(), ts, exit));
            })
            .unwrap();
        assert_eq!(count2, 1);
        assert_eq!(replayed[0].2, "partial_done");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_rejects_symlink_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real_dir");
        fs::create_dir(&real_dir).unwrap();
        let link_dir = dir.path().join("link_dir");
        symlink(&real_dir, &link_dir).unwrap();

        let err = ensure_private_dir(&link_dir).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        let db_path = link_dir.join("events.jsonl");
        let mut storage = Storage::new(db_path);
        let ev = HistoryEvent {
            ts: 100,
            pwd: "/proj".to_string(),
            cmd: "cargo test".to_string(),
            exit: 0,
            prev: None,
        };
        let append_err = storage.append(&ev).unwrap_err();
        assert_eq!(append_err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn open_private_append_rejects_symlink_target_without_chmod() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let external = dir.path().join("external_file");
        fs::write(&external, b"original\n").unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o644)).unwrap();

        let db_path = dir.path().join("events.jsonl");
        symlink(&external, &db_path).unwrap();

        let mut storage = Storage::new(db_path);
        let ev = HistoryEvent {
            ts: 100,
            pwd: "/proj".to_string(),
            cmd: "cargo test".to_string(),
            exit: 0,
            prev: None,
        };
        let err = storage.append(&ev).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        assert_eq!(fs::read(&external).unwrap(), b"original\n");
        let mode = fs::metadata(&external).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn check_wal_replaced_detects_rewrite_shrink_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");
        let mut writer = Storage::new(db_path.clone());
        let mut reader = Storage::new(db_path.clone());

        assert!(!reader.check_wal_replaced().unwrap());

        let ev1 = HistoryEvent {
            ts: 100,
            pwd: "/a".to_string(),
            cmd: "cargo test".to_string(),
            exit: 0,
            prev: None,
        };
        writer.append(&ev1).unwrap();
        let mut tree = DirTree::new();
        assert_eq!(reader.load_into(&mut tree).unwrap(), 1);
        assert!(!reader.check_wal_replaced().unwrap());

        // Atomic rewrite with an equal/larger event still changes inode on Unix
        let ev2 = HistoryEvent {
            ts: 200,
            pwd: "/a".to_string(),
            cmd: "cargo clippy --all-targets -- -D warnings".to_string(),
            exit: 0,
            prev: None,
        };
        writer.rewrite_events(&[ev1.clone(), ev2]).unwrap();
        #[cfg(unix)]
        assert!(reader.check_wal_replaced().unwrap());

        // Reload and verify deletion is detected
        assert_eq!(reader.load_into(&mut tree).unwrap(), 2);
        assert!(!reader.check_wal_replaced().unwrap());
        fs::remove_file(&db_path).unwrap();
        assert!(reader.check_wal_replaced().unwrap());

        // Truncate/shrink detection even without inode change
        writer.append(&ev1).unwrap();
        writer.append(&ev1).unwrap();
        assert_eq!(reader.load_into(&mut tree).unwrap(), 2);
        let f = OpenOptions::new().write(true).open(&db_path).unwrap();
        f.set_len(1).unwrap();
        drop(f);
        assert!(reader.check_wal_replaced().unwrap());
    }
}

mod import;
mod snapshot;
#[cfg(test)]
mod tests;

use crate::dir_tree::DirTree;
use crate::fs_util::{
    ensure_private_dir, metadata_file_id, open_private_append, open_unique_temp_file,
};
use crate::markov::MarkovTable;
use serde::{Deserialize, Serialize};
use snapshot::{decode_snapshot_v4, serialize_snapshot_v4};
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub use snapshot::write_prepared_snapshot;

const AUTO_COMPACT_THRESHOLD_BYTES: u64 = 256 * 1024;

/// Serialized binary snapshot ready to be persisted asynchronously or in the background.
#[derive(Debug, Clone)]
pub struct PreparedSnapshot {
    pub snapshot_path: PathBuf,
    pub bytes: Vec<u8>,
    pub wal_offset: u64,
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

/// Gerencia persistência append-only em `~/.local/share/gesh/events.jsonl`
/// e compactação em snapshot binário v4 (`snapshot.bin`).
#[derive(Debug)]
pub struct Storage {
    path: PathBuf,
    snapshot_path: PathBuf,
    append_file: Option<File>,
    dir_created: bool,
    snapshot_wal_offset: u64,
    pending_wal_offset: Option<u64>,
    wal_size_bytes: u64,
    wal_file_id: Option<(u64, u64)>,
    discarded_wal_lines: u64,
}

impl Clone for Storage {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            snapshot_path: self.snapshot_path.clone(),
            append_file: None,
            dir_created: self.dir_created,
            snapshot_wal_offset: self.snapshot_wal_offset,
            pending_wal_offset: None,
            wal_size_bytes: self.wal_size_bytes,
            wal_file_id: None,
            discarded_wal_lines: self.discarded_wal_lines,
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
            pending_wal_offset: None,
            wal_size_bytes: 0,
            wal_file_id: None,
            discarded_wal_lines: 0,
        }
    }

    pub fn discarded_wal_lines(&self) -> u64 {
        self.discarded_wal_lines
    }

    pub fn confirm_prepared_snapshot(&mut self, snap: &PreparedSnapshot) {
        if self.pending_wal_offset == Some(snap.wal_offset) {
            self.snapshot_wal_offset = snap.wal_offset;
            self.pending_wal_offset = None;
        }
    }

    pub fn abort_pending_snapshot(&mut self) {
        self.pending_wal_offset = None;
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

        self.pending_wal_offset = None;
        if let Ok(snap_bytes) = fs::read(&self.snapshot_path) {
            if let Some(decoded) = decode_snapshot_v4(&snap_bytes, wal_file_len, markov.is_some()) {
                *tree = decoded.tree;
                if let (Some(dst), Some(src)) = (markov.as_deref_mut(), decoded.markov) {
                    *dst = src;
                }
                loaded_count += decoded.loaded_count;
                replay_from = decoded.wal_offset;
                self.snapshot_wal_offset = decoded.wal_offset;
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
            match serde_json::from_str::<HistoryEventBorrow<'_>>(trimmed) {
                Ok(ev) => {
                    let trimmed_cmd = ev.cmd.trim();
                    if ev.cmd.starts_with(' ')
                        || trimmed_cmd.is_empty()
                        || crate::scrub::contains_secret(trimmed_cmd)
                    {
                        continue;
                    }
                    let mut pwd_buf = String::new();
                    let pwd = crate::dir_tree::canonical_pwd(&ev.pwd, &mut pwd_buf);
                    let next_id = if pwd.is_empty() {
                        tree.record_global_only_with_id(trimmed_cmd, ev.ts, ev.exit)
                    } else {
                        tree.record_with_id(pwd, trimmed_cmd, ev.ts, ev.exit)
                    };
                    if let (Some(m), Some(prev)) = (markov.as_deref_mut(), ev.prev.as_deref()) {
                        let prev_trimmed = prev.trim();
                        if !prev.starts_with(' ')
                            && !prev_trimmed.is_empty()
                            && !crate::scrub::contains_secret(prev_trimmed)
                        {
                            let prev_id = tree.interner_mut().intern(prev_trimmed);
                            m.record(pwd, prev_id, next_id, ev.ts, ev.exit);
                        }
                    }
                    loaded_count += 1;
                }
                Err(_) => {
                    self.discarded_wal_lines = self.discarded_wal_lines.saturating_add(1);
                }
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
        if self.wal_file_id.is_some() && stat_id != self.wal_file_id {
            // WAL substituído por outro processo: retorna 0 sem atualizar wal_file_id
            // para que `check_wal_replaced()` continue detectando a troca.
            return Ok(0);
        }
        self.wal_file_id = stat_id;
        if file_len <= self.wal_size_bytes {
            return Ok(0);
        }

        let mut file = fs::File::open(&self.path)?;
        let opened_id = metadata_file_id(&file.metadata()?);
        if self.wal_file_id.is_some() && opened_id != self.wal_file_id {
            return Ok(0);
        }
        self.wal_file_id = opened_id;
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
            match serde_json::from_str::<HistoryEventBorrow<'_>>(trimmed) {
                Ok(ev) => {
                    on_event(&ev.pwd, ev.prev.as_deref(), &ev.cmd, ev.ts, ev.exit);
                    count += 1;
                }
                Err(_) => {
                    self.discarded_wal_lines = self.discarded_wal_lines.saturating_add(1);
                }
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
        // fstat após cada anexo para manter wal_size_bytes sincronizado mesmo com escritores concorrentes.
        let meta = file.metadata()?;
        self.wal_file_id = metadata_file_id(&meta);
        self.wal_size_bytes = meta.len();
        Ok(())
    }

    /// Grava atomicamente um snapshot binário v3 (`snapshot.bin`) contendo `DirTree` e `MarkovTable`.
    pub fn compact(&mut self, tree: &DirTree) -> std::io::Result<()> {
        self.compact_full(tree, None)
    }

    /// Versão completa de `compact` incluindo transições de Markov na versão 4 do snapshot.
    pub fn compact_full(
        &mut self,
        tree: &DirTree,
        markov: Option<&MarkovTable>,
    ) -> std::io::Result<()> {
        self.ensure_parent_dir()?;
        let wal_offset = self.current_wal_offset()?;
        let bytes = serialize_snapshot_v4(wal_offset, tree, markov)?;
        let snap = PreparedSnapshot {
            snapshot_path: self.snapshot_path.clone(),
            bytes,
            wal_offset,
        };
        write_prepared_snapshot(&snap)?;
        self.snapshot_wal_offset = wal_offset;
        self.pending_wal_offset = None;
        Ok(())
    }

    /// Prepara um snapshot v4 em memória quando o delta do WAL exceder 256 KB, sem gravar em disco.
    /// `snapshot_wal_offset` só avança quando `confirm_prepared_snapshot` for chamado.
    pub fn prepare_auto_compact_v4(
        &mut self,
        tree: &DirTree,
        markov: Option<&MarkovTable>,
    ) -> std::io::Result<Option<PreparedSnapshot>> {
        if self.pending_wal_offset.is_some()
            || self.wal_bytes_since_snapshot() <= AUTO_COMPACT_THRESHOLD_BYTES
        {
            return Ok(None);
        }
        self.ensure_parent_dir()?;
        let wal_offset = self.current_wal_offset()?;
        let bytes = serialize_snapshot_v4(wal_offset, tree, markov)?;
        self.pending_wal_offset = Some(wal_offset);
        Ok(Some(PreparedSnapshot {
            snapshot_path: self.snapshot_path.clone(),
            bytes,
            wal_offset,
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
            match serde_json::from_str::<HistoryEvent>(trimmed) {
                Ok(ev) => events.push(ev),
                Err(_) => {
                    self.discarded_wal_lines = self.discarded_wal_lines.saturating_add(1);
                }
            }
        }

        Ok((events, wal_bytes))
    }

    /// Reescreve `events.jsonl` atomicamente com permissão `0o600` e reabre estado consistente.
    pub(crate) fn rewrite_events(&mut self, events: &[HistoryEvent]) -> std::io::Result<u64> {
        self.ensure_parent_dir()?;
        self.append_file = None;

        let (tmp_path, file) = open_unique_temp_file(&self.path, Some(0o600))?;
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
        self.pending_wal_offset = None;
        if self.snapshot_path.exists() {
            let _ = fs::remove_file(&self.snapshot_path);
        }
        Ok(new_len)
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
            let new_id = metadata_file_id(&meta);
            if let (Some(prev), Some(curr)) = (self.wal_file_id, new_id) {
                if prev != curr {
                    self.snapshot_wal_offset = 0;
                    self.pending_wal_offset = None;
                }
            }
            self.wal_size_bytes = meta.len();
            self.wal_file_id = new_id;
            self.append_file = Some(file);
        }
        Ok(self.append_file.as_mut().unwrap())
    }
}

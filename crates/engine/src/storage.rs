use crate::dir_tree::DirTree;
use crate::radix::CommandStats;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const SNAPSHOT_MAGIC: &[u8; 4] = b"BLES";
const SNAPSHOT_VERSION: u16 = 1;
const AUTO_COMPACT_THRESHOLD_BYTES: u64 = 256 * 1024;

/// Evento persistido em disco (formato JSONL append-only).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEvent {
    pub ts: u64,
    pub pwd: String,
    pub cmd: String,
    pub exit: i32,
}

#[derive(Deserialize)]
struct HistoryEventBorrow<'a> {
    ts: u64,
    #[serde(borrow)]
    pwd: Cow<'a, str>,
    #[serde(borrow)]
    cmd: Cow<'a, str>,
    exit: i32,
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

/// Gerencia persistência append-only em `~/.local/share/ble-rs/events.jsonl`
/// e compactação em snapshot binário (`snapshot.bin`).
#[derive(Debug)]
pub struct Storage {
    path: PathBuf,
    snapshot_path: PathBuf,
    append_file: Option<File>,
    dir_created: bool,
    snapshot_wal_offset: u64,
    wal_size_bytes: u64,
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
        }
    }

    pub fn default_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("ble-rs").join("events.jsonl");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("ble-rs")
            .join("events.jsonl")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn snapshot_path(&self) -> &Path {
        &self.snapshot_path
    }

    pub fn wal_bytes_since_snapshot(&self) -> u64 {
        self.wal_size_bytes.saturating_sub(self.snapshot_wal_offset)
    }

    /// Carrega o estado para a `DirTree`, usando `snapshot.bin` + cauda do WAL quando válido,
    /// ou fazendo fallback silencioso para replay completo do WAL.
    pub fn load_into(&mut self, tree: &mut DirTree) -> std::io::Result<usize> {
        let wal_file_len = match fs::metadata(&self.path) {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => return Err(err),
        };
        self.wal_size_bytes = wal_file_len;

        let mut loaded_count = 0usize;
        let mut replay_from = 0u64;

        if let Ok(snap_bytes) = fs::read(&self.snapshot_path) {
            if let Some(wal_offset) = validate_snapshot(&snap_bytes, wal_file_len) {
                loaded_count += apply_validated_snapshot(&snap_bytes, tree);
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
                if ev.pwd.is_empty() {
                    tree.record_global_only(&ev.cmd, ev.ts, ev.exit);
                } else {
                    tree.record(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
                }
                loaded_count += 1;
            }
        }

        Ok(loaded_count)
    }

    /// Anexa um novo evento ao arquivo em disco, reutilizando o descritor aberto.
    pub fn append(&mut self, event: &HistoryEvent) -> std::io::Result<()> {
        let mut buf = serde_json::to_vec(event).map_err(std::io::Error::other)?;
        buf.push(b'\n');

        let file = self.ensure_append_file()?;
        file.write_all(&buf)?;
        self.wal_size_bytes = self.wal_size_bytes.saturating_add(buf.len() as u64);
        Ok(())
    }

    /// Grava atomicamente um snapshot binário (`snapshot.bin`) contendo toda a `DirTree`
    /// e o `wal_offset` atual do arquivo `events.jsonl`.
    pub fn compact(&mut self, tree: &DirTree) -> std::io::Result<()> {
        self.ensure_parent_dir()?;

        let wal_offset = if let Some(file) = &mut self.append_file {
            file.flush()?;
            file.metadata()?.len()
        } else {
            match fs::metadata(&self.path) {
                Ok(meta) => meta.len(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
                Err(err) => return Err(err),
            }
        };
        self.wal_size_bytes = wal_offset;

        let global_count = u32::try_from(tree.global_len())
            .map_err(|_| std::io::Error::other("global_len exceeded u32::MAX"))?;

        let mut dir_count_usize: usize = 0;
        tree.for_each_dir_entry(|_, _, _| {
            dir_count_usize += 1;
        });
        let dir_count = u32::try_from(dir_count_usize)
            .map_err(|_| std::io::Error::other("dir entry count exceeded u32::MAX"))?;

        let tmp_path = self.snapshot_path.with_file_name("snapshot.bin.tmp");
        let tmp_file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, tmp_file);

        let write_result = (|| -> std::io::Result<()> {
            writer.write_all(SNAPSHOT_MAGIC)?;
            writer.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
            writer.write_all(&wal_offset.to_le_bytes())?;
            writer.write_all(&global_count.to_le_bytes())?;

            let mut io_err: Option<std::io::Error> = None;
            tree.for_each_global(|cmd, stats| {
                if io_err.is_some() {
                    return;
                }
                if let Err(err) = write_global_entry(&mut writer, cmd, stats) {
                    io_err = Some(err);
                }
            });
            if let Some(err) = io_err {
                return Err(err);
            }

            writer.write_all(&dir_count.to_le_bytes())?;
            tree.for_each_dir_entry(|pwd, cmd, stats| {
                if io_err.is_some() {
                    return;
                }
                if let Err(err) = write_dir_entry(&mut writer, pwd, cmd, stats) {
                    io_err = Some(err);
                }
            });
            if let Some(err) = io_err {
                return Err(err);
            }

            let file = writer.into_inner().map_err(|e| e.into_error())?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        fs::rename(&tmp_path, &self.snapshot_path)?;
        self.snapshot_wal_offset = wal_offset;
        Ok(())
    }

    /// Dispara compactação automática quando o WAL cresceu mais de 256 KB além do último snapshot.
    pub fn maybe_auto_compact(&mut self, tree: &DirTree) -> std::io::Result<bool> {
        if self.wal_bytes_since_snapshot() > AUTO_COMPACT_THRESHOLD_BYTES {
            self.compact(tree)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Importa comandos de um arquivo `~/.bash_history` como seed no histórico global.
    pub fn import_bash_history(
        &mut self,
        bash_history: &Path,
        now_secs: u64,
    ) -> std::io::Result<usize> {
        let bytes = fs::read(bash_history)?;
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let mut imported = 0;

        self.ensure_parent_dir()?;
        // Drop any cached unbuffered append handle so BufWriter writes cleanly and updates metadata.
        self.append_file = None;

        let out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, out);

        let mut pending_ts: Option<u64> = None;

        for (i, raw) in lines.iter().enumerate() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            // Suporta formato com timestamps do bash (#1700000000)
            if let Some(ts_str) = line.strip_prefix('#') {
                if let Ok(ts) = ts_str.parse::<u64>() {
                    pending_ts = Some(ts);
                    continue;
                }
            }

            // Se não havia timestamp, estima ordem cronológica decrescente (1 min entre comandos)
            let ts = pending_ts.take().unwrap_or_else(|| {
                let offset = (total.saturating_sub(i)) as u64 * 60;
                now_secs.saturating_sub(offset)
            });

            let ev = HistoryEvent {
                ts,
                pwd: String::new(), // histórico padrão do bash não guarda $PWD
                cmd: line.to_string(),
                exit: 0,
            };
            if let Ok(json) = serde_json::to_string(&ev) {
                writeln!(writer, "{json}")?;
                imported += 1;
            }
        }

        let file = writer.into_inner().map_err(|e| e.into_error())?;
        self.wal_size_bytes = file.metadata()?.len();
        self.append_file = Some(file);

        Ok(imported)
    }

    fn ensure_parent_dir(&mut self) -> std::io::Result<()> {
        if !self.dir_created {
            if let Some(parent) = self.path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            self.dir_created = true;
        }
        Ok(())
    }

    fn ensure_append_file(&mut self) -> std::io::Result<&mut File> {
        if self.append_file.is_none() {
            self.ensure_parent_dir()?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.wal_size_bytes = file.metadata()?.len();
            self.append_file = Some(file);
        }
        Ok(self.append_file.as_mut().unwrap())
    }
}

fn write_global_entry(
    writer: &mut impl Write,
    cmd: &str,
    stats: CommandStats,
) -> std::io::Result<()> {
    let cmd_len = u32::try_from(cmd.len())
        .map_err(|_| std::io::Error::other("command length exceeded u32::MAX"))?;
    writer.write_all(&cmd_len.to_le_bytes())?;
    writer.write_all(cmd.as_bytes())?;
    write_stats(writer, stats)
}

fn write_dir_entry(
    writer: &mut impl Write,
    pwd: &str,
    cmd: &str,
    stats: CommandStats,
) -> std::io::Result<()> {
    let pwd_len = u32::try_from(pwd.len())
        .map_err(|_| std::io::Error::other("pwd length exceeded u32::MAX"))?;
    let cmd_len = u32::try_from(cmd.len())
        .map_err(|_| std::io::Error::other("command length exceeded u32::MAX"))?;
    writer.write_all(&pwd_len.to_le_bytes())?;
    writer.write_all(pwd.as_bytes())?;
    writer.write_all(&cmd_len.to_le_bytes())?;
    writer.write_all(cmd.as_bytes())?;
    write_stats(writer, stats)
}

#[inline]
fn write_stats(writer: &mut impl Write, stats: CommandStats) -> std::io::Result<()> {
    writer.write_all(&stats.count.to_le_bytes())?;
    writer.write_all(&stats.last_used.to_le_bytes())?;
    writer.write_all(&stats.last_exit_code.to_le_bytes())
}

fn validate_snapshot(bytes: &[u8], wal_file_len: u64) -> Option<u64> {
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

    let global_count = r.read_u32()?;
    for _ in 0..global_count {
        let _cmd = r.read_str()?;
        let _stats = r.read_stats()?;
    }

    let dir_count = r.read_u32()?;
    for _ in 0..dir_count {
        let _pwd = r.read_str()?;
        let _cmd = r.read_str()?;
        let _stats = r.read_stats()?;
    }

    if !r.is_eof() {
        return None;
    }
    Some(wal_offset)
}

fn apply_validated_snapshot(bytes: &[u8], tree: &mut DirTree) -> usize {
    let mut r = SnapReader::new(bytes);
    let _magic = r.read_exact(4).unwrap();
    let _version = r.read_u16().unwrap();
    let _wal_offset = r.read_u64().unwrap();

    let global_count = r.read_u32().unwrap();
    for _ in 0..global_count {
        let cmd = r.read_str().unwrap();
        let stats = r.read_stats().unwrap();
        tree.insert_global_stats(cmd, stats);
    }

    let dir_count = r.read_u32().unwrap();
    for _ in 0..dir_count {
        let pwd = r.read_str().unwrap();
        let cmd = r.read_str().unwrap();
        let stats = r.read_stats().unwrap();
        tree.insert_dir_only_stats(pwd, cmd, stats);
    }

    (global_count as usize) + (dir_count as usize)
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

    #[test]
    fn snapshot_plus_wal_tail_matches_full_wal_replay() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();

        let initial_events = [
            HistoryEvent {
                ts: 100,
                pwd: "/home/u/proj".to_string(),
                cmd: "cargo test".to_string(),
                exit: 0,
            },
            HistoryEvent {
                ts: 200,
                pwd: "/home/u/proj".to_string(),
                cmd: "cargo build".to_string(),
                exit: 1,
            },
            HistoryEvent {
                ts: 250,
                pwd: String::new(),
                cmd: "git status".to_string(),
                exit: 0,
            },
        ];

        for ev in &initial_events {
            if ev.pwd.is_empty() {
                tree.record_global_only(&ev.cmd, ev.ts, ev.exit);
            } else {
                tree.record(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
            }
            storage.append(ev).unwrap();
        }

        storage.compact(&tree).unwrap();
        assert!(storage.snapshot_path().exists());
        assert!(!storage.snapshot_path().with_file_name("snapshot.bin.tmp").exists());

        // Append trailing WAL events after snapshot (including escaped JSON strings).
        let tail_events = [
            HistoryEvent {
                ts: 300,
                pwd: "/home/u/proj".to_string(),
                cmd: "cargo test".to_string(),
                exit: 0,
            },
            HistoryEvent {
                ts: 350,
                pwd: "/home/u/other".to_string(),
                cmd: "echo \"hello\\nworld\"".to_string(),
                exit: 0,
            },
        ];
        for ev in &tail_events {
            tree.record(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
            storage.append(ev).unwrap();
        }

        // Load with snapshot + WAL tail
        let mut snap_storage = Storage::new(db_path.clone());
        let mut snap_tree = DirTree::new();
        snap_storage.load_into(&mut snap_tree).unwrap();

        // Compare against full WAL replay without snapshot
        fs::remove_file(snap_storage.snapshot_path()).unwrap();
        let mut wal_storage = Storage::new(db_path);
        let mut wal_tree = DirTree::new();
        wal_storage.load_into(&mut wal_tree).unwrap();

        assert_eq!(collect_tree_state(&snap_tree), collect_tree_state(&wal_tree));
    }

    #[test]
    fn corrupt_or_truncated_snapshot_falls_back_to_full_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("events.jsonl");

        let mut storage = Storage::new(db_path.clone());
        let mut tree = DirTree::new();
        for i in 0..5 {
            let ev = HistoryEvent {
                ts: 1000 + i,
                pwd: "/proj/app".to_string(),
                cmd: format!("cargo check -p p{i}"),
                exit: 0,
            };
            tree.record(&ev.pwd, &ev.cmd, ev.ts, ev.exit);
            storage.append(&ev).unwrap();
        }
        storage.compact(&tree).unwrap();
        let valid_snap = fs::read(storage.snapshot_path()).unwrap();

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

        // 4) wal_offset > wal_file_len
        let mut bad_offset = valid_snap.clone();
        bad_offset[6..14].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(storage.snapshot_path(), &bad_offset).unwrap();
        let mut loaded4 = DirTree::new();
        let mut s4 = Storage::new(db_path.clone());
        assert_eq!(s4.load_into(&mut loaded4).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded4), collect_tree_state(&tree));

        // 5) Invalid UTF-8 in snapshot string
        let mut bad_utf8 = Vec::new();
        bad_utf8.extend_from_slice(SNAPSHOT_MAGIC);
        bad_utf8.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        bad_utf8.extend_from_slice(&0u64.to_le_bytes());
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.extend_from_slice(&2u32.to_le_bytes());
        bad_utf8.extend_from_slice(&[0xFF, 0xFE]); // invalid UTF-8
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.extend_from_slice(&1u64.to_le_bytes());
        bad_utf8.extend_from_slice(&0i32.to_le_bytes());
        bad_utf8.extend_from_slice(&0u32.to_le_bytes());
        fs::write(storage.snapshot_path(), &bad_utf8).unwrap();
        let mut loaded5 = DirTree::new();
        let mut s5 = Storage::new(db_path);
        assert_eq!(s5.load_into(&mut loaded5).unwrap(), 5);
        assert_eq!(collect_tree_state(&loaded5), collect_tree_state(&tree));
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

        // Reloading from compacted snapshot + trailing WAL matches tree state
        let mut reloaded_storage = Storage::new(db_path);
        let mut reloaded_tree = DirTree::new();
        reloaded_storage.load_into(&mut reloaded_tree).unwrap();
        assert_eq!(
            collect_tree_state(&reloaded_tree),
            collect_tree_state(&tree)
        );
    }
}

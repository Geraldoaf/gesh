use super::PreparedSnapshot;
use crate::dir_tree::DirTree;
use crate::fs_util::{atomic_write_bytes, ensure_private_dir};
use crate::fxhash::FxHashMap;
use crate::interner::{CmdId, CommandInterner};
use crate::markov::MarkovTable;
use crate::radix::CommandStats;

pub(super) const SNAPSHOT_MAGIC: &[u8; 4] = b"GESH";
pub(super) const SNAPSHOT_VERSION: u16 = 3;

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
    atomic_write_bytes(&snap.snapshot_path, &snap.bytes, Some(0o600), false)
}

pub(super) fn serialize_snapshot_v3(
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

pub(super) struct DecodedSnapshot {
    pub(super) wal_offset: u64,
    pub(super) tree: DirTree,
    pub(super) markov: Option<MarkovTable>,
    pub(super) loaded_count: usize,
}

/// Validates and decodes a v3 binary snapshot in a single pass with zero unwraps.
///
/// Pre-allocations are bounded by remaining buffer bytes so corrupt counts cannot OOM.
pub(super) fn decode_snapshot_v3(
    bytes: &[u8],
    wal_file_len: u64,
    with_markov: bool,
) -> Option<DecodedSnapshot> {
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
    // Each serialized string has at least a 4-byte length prefix.
    let mut cmd_strings: Vec<Box<str>> = Vec::with_capacity((cmd_count as usize).min(r.buf.len() / 4));
    for _ in 0..cmd_count {
        cmd_strings.push(r.read_str()?.into());
    }
    let interner = CommandInterner::from_unique_strings(cmd_strings);
    let mut tree = DirTree::from_interner(interner);

    let dir_count = r.read_u32()?;
    let dir_cap = (dir_count as usize).min(r.buf.len() / 4);
    let mut dir_pwds: Vec<&str> = Vec::with_capacity(dir_cap);
    let mut dir_nodes: Vec<usize> = Vec::with_capacity(dir_cap);
    for _ in 0..dir_count {
        let pwd = r.read_str()?;
        dir_pwds.push(pwd);
        dir_nodes.push(tree.ensure_dir(pwd));
    }

    let global_count = r.read_u32()?;
    for _ in 0..global_count {
        let cmd_id = r.read_u32()?;
        if cmd_id >= cmd_count {
            return None;
        }
        let stats = r.read_stats()?;
        tree.insert_global_with_id(CmdId::from_raw(cmd_id), stats);
    }

    let mut total_dir_entries = 0usize;
    let dir_group_count = r.read_u32()?;
    for _ in 0..dir_group_count {
        let dir_id = r.read_u32()?;
        let &node_idx = dir_nodes.get(dir_id as usize)?;
        let entry_count = r.read_u32()?;
        total_dir_entries += entry_count as usize;
        for _ in 0..entry_count {
            let cmd_id = r.read_u32()?;
            if cmd_id >= cmd_count {
                return None;
            }
            let stats = r.read_stats()?;
            tree.insert_dir_node_with_id(node_idx, CmdId::from_raw(cmd_id), stats);
        }
    }

    let mut markov = with_markov.then(MarkovTable::new);

    let markov_global_count = r.read_u32()?;
    for _ in 0..markov_global_count {
        let prev_id = r.read_u32()?;
        let next_id = r.read_u32()?;
        if prev_id >= cmd_count || next_id >= cmd_count {
            return None;
        }
        let count = r.read_u32()?;
        let last_used = r.read_u64()?;
        if let Some(m) = markov.as_mut() {
            m.insert_global_stats(
                CmdId::from_raw(prev_id),
                CmdId::from_raw(next_id),
                CommandStats {
                    count,
                    last_used,
                    last_exit_code: 0,
                },
            );
        }
    }

    let markov_dir_group_count = r.read_u32()?;
    for _ in 0..markov_dir_group_count {
        let dir_id = r.read_u32()?;
        let &pwd = dir_pwds.get(dir_id as usize)?;
        let trans_count = r.read_u32()?;
        for _ in 0..trans_count {
            let prev_id = r.read_u32()?;
            let next_id = r.read_u32()?;
            if prev_id >= cmd_count || next_id >= cmd_count {
                return None;
            }
            let count = r.read_u32()?;
            let last_used = r.read_u64()?;
            if let Some(m) = markov.as_mut() {
                m.insert_dir_stats(
                    pwd,
                    CmdId::from_raw(prev_id),
                    CmdId::from_raw(next_id),
                    CommandStats {
                        count,
                        last_used,
                        last_exit_code: 0,
                    },
                );
            }
        }
    }

    if !r.is_eof() {
        return None;
    }

    Some(DecodedSnapshot {
        wal_offset,
        tree,
        markov,
        loaded_count: (global_count as usize) + total_dir_entries,
    })
}

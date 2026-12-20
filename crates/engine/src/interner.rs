use crate::fxhash::FxBuildHasher;
use std::hash::BuildHasher;

/// Compact handle referencing an interned command string in [`CommandInterner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CmdId(u32);

impl CmdId {
    /// Returns the raw numeric index of this command ID.
    #[inline]
    pub fn as_u32(self) -> u32 {
        self.0
    }

    #[inline]
    pub(crate) fn from_raw(raw: u32) -> Self {
        Self(raw)
    }
}

const EMPTY_SLOT: u32 = u32::MAX;

/// String interner storing each unique command string once without duplicate key copies.
///
/// Uses an open-addressed index table (`Vec<u32>`) backed by parallel `Box<str>` and hash arrays
/// using non-cryptographic [`FxBuildHasher`].
#[derive(Debug, Clone)]
pub struct CommandInterner {
    strings: Vec<Box<str>>,
    /// Precomputed lowercase form only for non-ASCII commands (ASCII uses zero-alloc comparison).
    lowercase: Vec<Option<Box<str>>>,
    hashes: Vec<u64>,
    buckets: Vec<u32>,
    hasher: FxBuildHasher,
}

impl Default for CommandInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandInterner {
    /// Creates an empty `CommandInterner`.
    pub fn new() -> Self {
        Self {
            strings: Vec::new(),
            lowercase: Vec::new(),
            hashes: Vec::new(),
            buckets: vec![EMPTY_SLOT; 64],
            hasher: FxBuildHasher,
        }
    }

    /// Reconstructs a `CommandInterner` in O(N) without rehashing from pre-validated unique strings
    /// ordered by `CmdId = 0..strings.len()-1` (used by binary snapshot v3 loading).
    pub fn from_unique_strings(strings: Vec<Box<str>>) -> Self {
        let len = strings.len();
        let min_cap = (len * 10 / 7).saturating_add(2);
        let cap = min_cap.next_power_of_two().max(64);
        let mut hashes = Vec::with_capacity(len);
        let mut buckets = vec![EMPTY_SLOT; cap];
        let hasher = FxBuildHasher;
        let mask = cap - 1;

        let mut lowercase = Vec::with_capacity(len);
        for (id, s) in strings.iter().enumerate() {
            lowercase.push((!s.is_ascii()).then(|| s.to_lowercase().into_boxed_str()));
            let hash = hasher.hash_one(s.as_ref());
            hashes.push(hash);
            let mut idx = (hash as usize) & mask;
            while buckets[idx] != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            buckets[idx] = id as u32;
        }

        Self {
            strings,
            lowercase,
            hashes,
            buckets,
            hasher,
        }
    }

    /// Returns the underlying command slice in `CmdId` order (`0..len`).
    #[inline]
    pub fn as_slice(&self) -> &[Box<str>] {
        &self.strings
    }

    /// Returns the number of unique interned commands.
    #[inline]
    pub fn len(&self) -> usize {
        self.strings.len()
    }

    /// Returns `true` if no commands have been interned yet.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }

    /// Resolves a [`CmdId`] back to its command string slice in O(1).
    #[inline]
    pub fn get(&self, id: CmdId) -> &str {
        &self.strings[id.0 as usize]
    }

    /// Returns the precomputed lowercase form for non-ASCII commands, or `None` for ASCII.
    #[inline]
    pub(crate) fn get_lower(&self, id: CmdId) -> Option<&str> {
        self.lowercase[id.0 as usize].as_deref()
    }

    /// Looks up `cmd` without mutating or allocating.
    #[inline]
    pub fn lookup(&self, cmd: &str) -> Option<CmdId> {
        if self.strings.is_empty() {
            return None;
        }
        let hash = self.hasher.hash_one(cmd);
        self.find_slot(cmd, hash).ok()
    }

    /// Interns `cmd`, returning its stable [`CmdId`].
    pub fn intern(&mut self, cmd: &str) -> CmdId {
        if (self.strings.len() + 1) * 10 >= self.buckets.len() * 7 {
            self.rehash();
        }

        let hash = self.hasher.hash_one(cmd);
        match self.find_slot(cmd, hash) {
            Ok(id) => id,
            Err(idx) => {
                let raw_id = u32::try_from(self.strings.len())
                    .expect("CommandInterner capacity exceeded u32::MAX");
                self.strings.push(cmd.into());
                self.lowercase
                    .push((!cmd.is_ascii()).then(|| cmd.to_lowercase().into_boxed_str()));
                self.hashes.push(hash);
                self.buckets[idx] = raw_id;
                CmdId(raw_id)
            }
        }
    }

    #[inline]
    fn find_slot(&self, cmd: &str, hash: u64) -> Result<CmdId, usize> {
        let mask = self.buckets.len() - 1;
        let mut idx = (hash as usize) & mask;

        loop {
            let slot = self.buckets[idx];
            if slot == EMPTY_SLOT {
                return Err(idx);
            }

            let existing = slot as usize;
            if self.hashes[existing] == hash && &*self.strings[existing] == cmd {
                return Ok(CmdId(slot));
            }

            idx = (idx + 1) & mask;
        }
    }

    fn rehash(&mut self) {
        let new_cap = (self.buckets.len() * 2).max(64);
        let mut new_buckets = vec![EMPTY_SLOT; new_cap];
        let mask = new_cap - 1;

        for (id, &hash) in self.hashes.iter().enumerate() {
            let mut idx = (hash as usize) & mask;
            while new_buckets[idx] != EMPTY_SLOT {
                idx = (idx + 1) & mask;
            }
            new_buckets[idx] = id as u32;
        }

        self.buckets = new_buckets;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intern_deduplicates_lookup_and_rehashes() {
        let mut interner = CommandInterner::new();
        assert!(interner.lookup("missing").is_none());

        let mut ids = Vec::new();
        for i in 0..500 {
            let cmd = format!("cmd_{i}");
            let id = interner.intern(&cmd);
            ids.push((cmd, id));
        }
        assert_eq!(interner.len(), 500);
        assert!(!interner.is_empty());

        for (cmd, expected_id) in &ids {
            assert_eq!(interner.lookup(cmd), Some(*expected_id));
            assert_eq!(interner.intern(cmd), *expected_id);
            assert_eq!(interner.get(*expected_id), cmd);
        }
        assert!(interner.lookup("cmd_999").is_none());
        assert_eq!(interner.len(), 500);

        let rebuilt = CommandInterner::from_unique_strings(interner.as_slice().to_vec());
        assert_eq!(rebuilt.len(), 500);
        for (cmd, expected_id) in &ids {
            assert_eq!(rebuilt.lookup(cmd), Some(*expected_id));
            assert_eq!(rebuilt.get(*expected_id), cmd);
        }
    }
}

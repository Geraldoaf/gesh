use std::hash::{BuildHasher, RandomState};

/// Compact handle referencing an interned command string in [`CommandInterner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CmdId(u32);

impl CmdId {
    /// Returns the raw numeric index of this command ID.
    #[inline]
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

const EMPTY_SLOT: u32 = u32::MAX;

/// String interner storing each unique command string once without duplicate key copies.
///
/// Uses an open-addressed index table (`Vec<u32>`) backed by parallel `Box<str>` and hash arrays.
#[derive(Debug, Clone)]
pub struct CommandInterner {
    strings: Vec<Box<str>>,
    hashes: Vec<u64>,
    buckets: Vec<u32>,
    hasher: RandomState,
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
            hashes: Vec::new(),
            buckets: vec![EMPTY_SLOT; 64],
            hasher: RandomState::new(),
        }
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

    /// Interns `cmd`, returning its stable [`CmdId`].
    pub fn intern(&mut self, cmd: &str) -> CmdId {
        if (self.strings.len() + 1) * 10 >= self.buckets.len() * 7 {
            self.rehash();
        }

        let hash = self.hasher.hash_one(cmd);
        let mask = self.buckets.len() - 1;
        let mut idx = (hash as usize) & mask;

        loop {
            let slot = self.buckets[idx];
            if slot == EMPTY_SLOT {
                let raw_id = u32::try_from(self.strings.len())
                    .expect("CommandInterner capacity exceeded u32::MAX");
                self.strings.push(cmd.into());
                self.hashes.push(hash);
                self.buckets[idx] = raw_id;
                return CmdId(raw_id);
            }

            let existing = slot as usize;
            if self.hashes[existing] == hash && &*self.strings[existing] == cmd {
                return CmdId(slot);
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
    fn intern_deduplicates_and_rehashes() {
        let mut interner = CommandInterner::new();
        let mut ids = Vec::new();
        for i in 0..500 {
            let cmd = format!("cmd_{i}");
            let id = interner.intern(&cmd);
            ids.push((cmd, id));
        }
        assert_eq!(interner.len(), 500);
        assert!(!interner.is_empty());

        for (cmd, expected_id) in &ids {
            assert_eq!(interner.intern(cmd), *expected_id);
            assert_eq!(interner.get(*expected_id), cmd);
        }
        assert_eq!(interner.len(), 500);
    }
}

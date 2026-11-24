use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::ops::BitXor;

const K: u64 = 0x517cc1b727220a95;

/// Fast non-cryptographic 64-bit FxHash hasher for internal engine hash maps/sets.
#[derive(Debug, Default, Clone)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add_u64(&mut self, i: u64) {
        self.hash = self.hash.rotate_left(5).bitxor(i).wrapping_mul(K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let (chunk, rest) = bytes.split_at(8);
            self.add_u64(u64::from_le_bytes(chunk.try_into().unwrap()));
            bytes = rest;
        }
        if bytes.len() >= 4 {
            let (chunk, rest) = bytes.split_at(4);
            self.add_u64(u32::from_le_bytes(chunk.try_into().unwrap()) as u64);
            bytes = rest;
        }
        if bytes.len() >= 2 {
            let (chunk, rest) = bytes.split_at(2);
            self.add_u64(u16::from_le_bytes(chunk.try_into().unwrap()) as u64);
            bytes = rest;
        }
        if let Some(&b) = bytes.first() {
            self.add_u64(b as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_u64(i as u64);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_u64(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_u64(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_u64(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_u64(i as u64);
    }
}

/// [`BuildHasher`] producing [`FxHasher`] instances.
#[derive(Debug, Default, Clone, Copy)]
pub struct FxBuildHasher;

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FxHasher::default()
    }
}

pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub(crate) type FxHashSet<T> = HashSet<T, FxBuildHasher>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fxhash_map_and_set_roundtrip() {
        let mut map: FxHashMap<String, u32> = FxHashMap::default();
        map.insert("cargo test".to_string(), 1);
        map.insert("git status".to_string(), 2);
        assert_eq!(map.get("cargo test"), Some(&1));
        assert_eq!(map.get("git status"), Some(&2));
        assert_eq!(map.get("missing"), None);

        let mut set: FxHashSet<u32> = FxHashSet::default();
        assert!(set.insert(42));
        assert!(!set.insert(42));
        assert!(set.contains(&42));
    }

    #[test]
    fn fxhash_distinguishes_similar_inputs() {
        let bh = FxBuildHasher;
        let h1 = bh.hash_one("cargo test");
        let h2 = bh.hash_one("cargo clippy");
        let h3 = bh.hash_one(123u32);
        let h4 = bh.hash_one(124u32);
        assert_ne!(h1, h2);
        assert_ne!(h3, h4);
    }
}

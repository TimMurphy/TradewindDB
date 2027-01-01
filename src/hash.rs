//! Hash tables for rows and keys, with a hash that takes much less time than the standard
//! library's.
//!
//! Each program starts it with a number of its own, so that nobody can prepare values that
//! all end up in the same place of a table.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

use crate::storage::pager::random;

pub type FastMap<K, V> = HashMap<K, V, FastState>;
pub type FastSet<K> = HashSet<K, FastState>;

/// Makes the hashers of a table.
#[derive(Clone, Copy, Default)]
pub struct FastState;

impl BuildHasher for FastState {
    type Hasher = FastHasher;

    fn build_hasher(&self) -> FastHasher {
        static SEED: OnceLock<u64> = OnceLock::new();
        FastHasher(*SEED.get_or_init(random))
    }
}

pub struct FastHasher(u64);

impl FastHasher {
    fn add(&mut self, number: u64) {
        // Both halves of the product are used, so that every bit of the number changes the
        // lowest bits as well as the highest. A table goes by both.
        let product = u128::from(self.0 ^ number) * 0x9e37_79b9_7f4a_7c15;
        self.0 = (product as u64 ^ (product >> 64) as u64).rotate_left(23);
    }
}

impl Hasher for FastHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.add(u64::from_le_bytes(*chunk));
        }
        if !rest.is_empty() {
            let mut last = [0; 8];
            last[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(last));
        }
    }

    fn write_u8(&mut self, number: u8) {
        self.add(number.into());
    }

    fn write_u32(&mut self, number: u32) {
        self.add(number.into());
    }

    fn write_u64(&mut self, number: u64) {
        self.add(number);
    }

    fn write_usize(&mut self, number: usize) {
        self.add(number as u64);
    }

    fn write_i32(&mut self, number: i32) {
        self.add(number.cast_unsigned().into());
    }

    fn write_i64(&mut self, number: i64) {
        self.add(number.cast_unsigned());
    }

    fn write_isize(&mut self, number: isize) {
        self.add(number.cast_unsigned() as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_texts_are_spread_out() {
        let hash = |value: &dyn Fn(&mut FastHasher)| {
            let mut hasher = FastState.build_hasher();
            value(&mut hasher);
            hasher.finish()
        };
        let mut low = FastSet::default();
        let mut high = FastSet::default();
        for number in 0..1000_u64 {
            let one = hash(&|hasher| hasher.write_u64(number));
            let text = format!("port {number}");
            let other = hash(&|hasher| hasher.write(text.as_bytes()));
            for hash in [one, other] {
                low.insert(hash & 0xFFFF);
                high.insert(hash >> 57);
            }
        }
        assert!(low.len() > 1900, "{}", low.len());
        assert_eq!(high.len(), 128);
        let same = hash(&|hasher| hasher.write(b"abc")) == hash(&|hasher| hasher.write(b"abc\0"));
        // The length is hashed along with a text, so this does no harm.
        assert!(same);
    }
}

//! Maps keyed by things we read from the kernel a thousand at a time.
//!
//! The standard hasher is built to withstand hostile keys; pids and app names
//! are not that, and hashing was a visible part of our own CPU use.

use std::hash::{BuildHasherDefault, Hasher};

pub type Map<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<Fast>>;
pub type Set<K> = std::collections::HashSet<K, BuildHasherDefault<Fast>>;

/// Multiply and rotate, as in rustc's own hash maps.
#[derive(Default)]
pub struct Fast(u64);

impl Fast {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for Fast {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            self.add(u64::from_ne_bytes(*w));
        }
        for &b in rest {
            self.add(b.into());
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.add(n.into());
    }
    fn write_u32(&mut self, n: u32) {
        self.add(n.into());
    }
    fn write_i32(&mut self, n: i32) {
        self.add(n as u64);
    }
    fn write_u64(&mut self, n: u64) {
        self.add(n);
    }
    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }
    fn finish(&self) -> u64 {
        // The map picks buckets by the low bits, which multiplying mixes least.
        self.0.rotate_left(26)
    }
}

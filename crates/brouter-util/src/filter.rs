//! Byte-slice interner and fast non-cryptographic integer hasher.

use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;

/// Fast non-cryptographic hasher for trusted internal integer and pointer keys.
#[derive(Debug, Default, Clone, Copy)]
pub struct FastBuildHasher;

#[derive(Debug, Default)]
pub struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for chunk in chunks {
            let v = u64::from_ne_bytes(*chunk);
            self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in remainder {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0 ^ u64::from(i)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.write_u32(i as u32);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_isize(&mut self, i: isize) {
        self.write_u64(i as u64);
    }
}

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher(0)
    }
}

/// Interning deduplicator for immutable byte slices (port of `ByteArrayUnifier`).
#[derive(Debug, Default)]
pub struct ByteArrayUnifier {
    interned: HashSet<Arc<[u8]>, FastBuildHasher>,
}

impl ByteArrayUnifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn unify(&mut self, data: &[u8]) -> Arc<[u8]> {
        if let Some(existing) = self.interned.get(data) {
            return Arc::clone(existing);
        }
        let arc: Arc<[u8]> = Arc::from(data);
        self.interned.insert(Arc::clone(&arc));
        arc
    }

    pub fn len(&self) -> usize {
        self.interned.len()
    }

    pub fn is_empty(&self) -> bool {
        self.interned.is_empty()
    }

    pub fn clear(&mut self) {
        self.interned.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unifier_deduplicates_slices() {
        let mut u = ByteArrayUnifier::new();
        let a = u.unify(b"highway=cycleway");
        let b = u.unify(b"highway=cycleway");
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(u.len(), 1);
    }
}

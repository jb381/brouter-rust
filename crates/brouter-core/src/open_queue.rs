//! Min-priority queue for the A\* open set.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// Number of one-cost-wide buckets in the circular window. Keys within
/// `[cursor, cursor + WINDOW)` live in buckets; farther keys (and keys that
/// would collide after a backward cursor move) go to the overflow heap.
const WINDOW: usize = 1 << 14;
const WINDOW_MASK: usize = WINDOW - 1;
const BIT_WORDS: usize = WINDOW / 64;
const SUMMARY_WORDS: usize = BIT_WORDS / 64;
const LAZY_BUCKET_THRESHOLD: usize = 512;
const LAZY_PROMOTE_COUNT: usize = 256;
const EMPTY: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bucket {
    head: u32,
    tail: u32,
}

impl Bucket {
    const EMPTY: Self = Self {
        head: EMPTY,
        tail: EMPTY,
    };
}

const _: () = assert!(std::mem::size_of::<Bucket>() == 8);

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    seq: u32,
    next: u32,
    payload: u64,
}

const _: () = assert!(std::mem::size_of::<Entry>() == 16);

#[inline]
fn encode_key(f_cost: i32, seq: u32) -> u64 {
    (u64::from((f_cost as u32) ^ 0x8000_0000) << 32) | u64::from(seq)
}

#[inline]
fn decode_f_cost(key: u64) -> i32 {
    (((key >> 32) as u32) ^ 0x8000_0000) as i32
}

#[inline]
fn residue(f: i64) -> usize {
    (f as u32 as usize) & WINDOW_MASK
}

/// Min-priority queue popping by `(f_cost, seq)`.
///
/// `payload` is opaque to the queue (slot index and generation tag).
///
/// `seq` is the insertion counter, so equal costs pop in insertion order. That tie-break decides
/// between equally good routes and must not change.
///
/// Most entries sit in one-cost-wide FIFO buckets relative to a moving cursor, indexed by
/// `f_cost mod WINDOW`. Because `seq` grows monotonically, a bucket of equal `f_cost` pops in
/// exact insertion order. Pass 2 (Dijkstra) is monotone, while Pass 1 may push below the last
/// popped cost; the cursor then moves back and any buckets that would alias the new window are
/// drained into the overflow heap. Keys beyond `cursor + WINDOW` also use the overflow heap, so
/// arbitrary `i32` costs remain supported.
#[derive(Debug)]
pub(crate) struct OpenQueue {
    buckets: Vec<Bucket>,
    bits: Vec<u64>,
    summary: [u64; SUMMARY_WORDS],
    entries: Vec<Entry>,
    free: u32,
    overflow: BinaryHeap<Reverse<(u64, u64)>>,
    cursor: i64,
    count: usize,
}

impl Default for OpenQueue {
    fn default() -> Self {
        Self {
            buckets: Vec::new(),
            bits: Vec::new(),
            summary: [0; SUMMARY_WORDS],
            entries: Vec::new(),
            free: EMPTY,
            overflow: BinaryHeap::new(),
            cursor: 0,
            count: 0,
        }
    }
}

impl OpenQueue {
    #[inline]
    fn init_buckets(&mut self) {
        if self.buckets.is_empty() {
            self.buckets = vec![Bucket::EMPTY; WINDOW];
            self.bits = vec![0; BIT_WORDS];
            self.summary = [0; SUMMARY_WORDS];
        }
    }

    pub(crate) fn clear(&mut self) {
        if !self.buckets.is_empty() {
            for si in 0..SUMMARY_WORDS {
                let mut s = self.summary[si];
                while s != 0 {
                    let word = si * 64 + s.trailing_zeros() as usize;
                    let mut hits = self.bits[word];
                    while hits != 0 {
                        let b = word * 64 + hits.trailing_zeros() as usize;
                        self.buckets[b] = Bucket::EMPTY;
                        hits &= hits - 1;
                    }
                    self.bits[word] = 0;
                    s &= s - 1;
                }
                self.summary[si] = 0;
            }
        }
        self.entries.clear();
        self.free = EMPTY;
        self.overflow.clear();
        self.cursor = 0;
        self.count = 0;
    }

    /// Grows the backing storage to hold at least `total` entries.
    pub(crate) fn ensure_capacity(&mut self, total: usize) {
        if total > LAZY_BUCKET_THRESHOLD {
            self.init_buckets();
        }
        if !self.buckets.is_empty() {
            self.entries.reserve(total.saturating_sub(self.entries.len()));
        }
    }

    #[inline]
    fn bucket_f_cost(&self, bucket: usize) -> i32 {
        let delta = bucket.wrapping_sub(residue(self.cursor)) & WINDOW_MASK;
        (self.cursor + delta as i64) as i32
    }

    #[inline]
    fn alloc_entry(&mut self, seq: u32, payload: u64) -> u32 {
        let idx = if self.free != EMPTY {
            let idx = self.free;
            self.free = self.entries[idx as usize].next;
            idx
        } else {
            let idx = self.entries.len() as u32;
            self.entries.push(Entry::default());
            idx
        };
        self.entries[idx as usize] = Entry {
            seq,
            next: EMPTY,
            payload,
        };
        idx
    }

    #[inline]
    fn free_entry(&mut self, idx: u32) {
        self.entries[idx as usize].next = self.free;
        self.free = idx;
    }

    #[inline]
    fn set_bit(&mut self, bucket: usize) {
        let word = bucket >> 6;
        let prev = self.bits[word];
        self.bits[word] = prev | (1u64 << (bucket & 63));
        if prev == 0 {
            self.summary[word >> 6] |= 1u64 << (word & 63);
        }
    }

    #[inline]
    fn clear_bit(&mut self, bucket: usize) {
        let word = bucket >> 6;
        let next = self.bits[word] & !(1u64 << (bucket & 63));
        self.bits[word] = next;
        if next == 0 {
            self.summary[word >> 6] &= !(1u64 << (word & 63));
        }
    }

    #[inline]
    fn evacuate_bucket(&mut self, bucket: usize) {
        let mut idx = self.buckets[bucket].head;
        if idx == EMPTY {
            return;
        }
        let f_cost = self.bucket_f_cost(bucket);
        self.buckets[bucket] = Bucket::EMPTY;
        self.clear_bit(bucket);
        while idx != EMPTY {
            let entry = self.entries[idx as usize];
            self.overflow
                .push(Reverse((encode_key(f_cost, entry.seq), entry.payload)));
            let next = entry.next;
            self.free_entry(idx);
            idx = next;
        }
    }

    /// Moves buckets whose cost residues fall in `[start, start + len) mod WINDOW` to overflow.
    fn evacuate_range(&mut self, start: usize, len: usize) {
        let mut remaining = len;
        let mut pos = start & WINDOW_MASK;
        while remaining > 0 {
            let sum_idx = pos >> 12;
            if self.summary[sum_idx] == 0 {
                let skip = (4096 - (pos & 4095)).min(remaining);
                pos = (pos + skip) & WINDOW_MASK;
                remaining -= skip;
                continue;
            }
            let word = pos >> 6;
            let bit = pos & 63;
            let take = (64 - bit).min(remaining);
            if (self.summary[sum_idx] & (1u64 << (word & 63))) == 0 {
                pos = (pos + take) & WINDOW_MASK;
                remaining -= take;
                continue;
            }
            let mask = if take == 64 {
                u64::MAX
            } else {
                ((1u64 << take) - 1) << bit
            };
            let mut hits = self.bits[word] & mask;
            while hits != 0 {
                let b = word * 64 + hits.trailing_zeros() as usize;
                self.evacuate_bucket(b);
                hits &= hits - 1;
            }
            pos = (pos + take) & WINDOW_MASK;
            remaining -= take;
        }
    }

    #[inline]
    fn evacuate_all(&mut self) {
        for si in 0..SUMMARY_WORDS {
            let mut s = self.summary[si];
            while s != 0 {
                let word = si * 64 + s.trailing_zeros() as usize;
                let mut hits = self.bits[word];
                while hits != 0 {
                    let b = word * 64 + hits.trailing_zeros() as usize;
                    self.evacuate_bucket(b);
                    hits &= hits - 1;
                }
                s &= s - 1;
            }
        }
    }

    #[inline]
    fn find_next_bucket(&self) -> Option<usize> {
        if self.buckets.is_empty() {
            return None;
        }
        let start = residue(self.cursor);
        let start_word = start >> 6;
        let start_bit = start & 63;
        let first = self.bits[start_word] & (!0u64 << start_bit);
        if first != 0 {
            return Some(start_word * 64 + first.trailing_zeros() as usize);
        }
        let start_sum = start_word >> 6;
        let start_sum_bit = start_word & 63;
        if start_sum_bit < 63 {
            let s = self.summary[start_sum] & (!0u64 << (start_sum_bit + 1));
            if s != 0 {
                let w = start_sum * 64 + s.trailing_zeros() as usize;
                return Some(w * 64 + self.bits[w].trailing_zeros() as usize);
            }
        }
        for off in 1..SUMMARY_WORDS {
            let si = (start_sum + off) & (SUMMARY_WORDS - 1);
            let s = self.summary[si];
            if s != 0 {
                let w = si * 64 + s.trailing_zeros() as usize;
                return Some(w * 64 + self.bits[w].trailing_zeros() as usize);
            }
        }
        if start_sum_bit > 0 {
            let s = self.summary[start_sum] & ((1u64 << start_sum_bit) - 1);
            if s != 0 {
                let w = start_sum * 64 + s.trailing_zeros() as usize;
                return Some(w * 64 + self.bits[w].trailing_zeros() as usize);
            }
        }
        if start_bit > 0 {
            let wrapped = self.bits[start_word] & ((1u64 << start_bit) - 1);
            if wrapped != 0 {
                return Some(start_word * 64 + wrapped.trailing_zeros() as usize);
            }
        }
        None
    }

    #[inline]
    pub(crate) fn push(&mut self, f_cost: i32, seq: u32, payload: u64) {
        if self.buckets.is_empty() {
            if self.count >= LAZY_PROMOTE_COUNT {
                self.init_buckets();
            } else {
                let f = i64::from(f_cost);
                self.cursor = if self.count == 0 {
                    f
                } else {
                    self.cursor.min(f)
                };
                self.overflow
                    .push(Reverse((encode_key(f_cost, seq), payload)));
                self.count += 1;
                return;
            }
        }
        if self.count == 0 {
            self.cursor = i64::from(f_cost);
        } else if i64::from(f_cost) < self.cursor {
            let d = self.cursor - i64::from(f_cost);
            let old_upper = self.cursor + WINDOW as i64;
            if d >= WINDOW as i64 {
                self.evacuate_all();
            } else {
                self.evacuate_range(residue(old_upper - d), d as usize);
            }
            self.cursor = i64::from(f_cost);
        }
        let f = i64::from(f_cost);
        if f - self.cursor < WINDOW as i64 {
            let bucket = residue(f);
            let eidx = self.alloc_entry(seq, payload);
            let tail = self.buckets[bucket].tail;
            if tail == EMPTY {
                self.buckets[bucket] = Bucket {
                    head: eidx,
                    tail: eidx,
                };
                self.set_bit(bucket);
            } else {
                debug_assert!(self.entries[tail as usize].seq < seq, "seq must increase");
                self.entries[tail as usize].next = eidx;
                self.buckets[bucket].tail = eidx;
            }
        } else {
            self.overflow
                .push(Reverse((encode_key(f_cost, seq), payload)));
        }
        self.count += 1;
    }

    /// Removes the entry with the smallest `(f_cost, seq)` and returns its `payload`.
    #[inline]
    pub(crate) fn pop(&mut self) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        if let Some(bucket) = self.find_next_bucket() {
            let f_cost = self.bucket_f_cost(bucket);
            let eidx = self.buckets[bucket].head;
            let entry = self.entries[eidx as usize];
            let bucket_key = encode_key(f_cost, entry.seq);
            let take_bucket = match self.overflow.peek() {
                Some(Reverse((overflow_key, _))) => bucket_key <= *overflow_key,
                None => true,
            };
            if take_bucket {
                let next = entry.next;
                if next == EMPTY {
                    self.buckets[bucket] = Bucket::EMPTY;
                    self.clear_bit(bucket);
                } else {
                    self.buckets[bucket].head = next;
                }
                self.free_entry(eidx);
                self.cursor = i64::from(f_cost);
                self.count -= 1;
                return Some(entry.payload);
            }
        }
        let Reverse((key, payload)) = self.overflow.pop()?;
        let f = i64::from(decode_f_cost(key));
        if f < self.cursor && !self.buckets.is_empty() {
            let d = self.cursor - f;
            let old_upper = self.cursor + WINDOW as i64;
            if d >= WINDOW as i64 {
                self.evacuate_all();
            } else {
                self.evacuate_range(residue(old_upper - d), d as usize);
            }
        }
        self.cursor = f;
        self.count -= 1;
        Some(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pops_by_cost_then_insertion_order() {
        let cases = [
            (i32::MIN, 0),
            (-5, 7),
            (0, 1),
            (0, u32::MAX),
            (42, 2),
            (42, 3),
            (i32::MAX, 0),
            (i32::MAX, 9),
        ];
        let mut queue = OpenQueue::default();
        queue.ensure_capacity(1024);
        let mut push_order: Vec<usize> = (0..cases.len()).collect();
        push_order.sort_by_key(|&i| (Reverse(cases[i].0), cases[i].1));
        for i in push_order {
            queue.push(cases[i].0, cases[i].1, i as u64);
        }
        for i in 0..cases.len() as u64 {
            assert_eq!(queue.pop(), Some(i));
        }
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn interleaved_operations_match_an_ordered_map() {
        let mut queue = OpenQueue::default();
        let mut reference = std::collections::BTreeMap::new();
        let mut state = 0x9e37_79b9_u32;
        for seq in 0..20_000u32 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            // Few distinct costs, so that ties are common.
            let f_cost = (state >> 16) as i32 % 97 - 48;
            queue.push(f_cost, seq, u64::from(!seq));
            reference.insert((f_cost, seq), u64::from(!seq));
            if state & 0x300 == 0 {
                for _ in 0..3 {
                    assert_eq!(queue.pop(), reference.pop_first().map(|(_, v)| v));
                }
            }
        }
        while let Some((_, v)) = reference.pop_first() {
            assert_eq!(queue.pop(), Some(v));
        }
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn non_monotone_pushes_match_an_ordered_map() {
        let mut queue = OpenQueue::default();
        let mut reference = std::collections::BTreeMap::new();
        let mut state = 0x1234_5678_u32;
        for seq in 0..500_000u32 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            // Mix small local costs, large forward jumps, and backward jumps that force cursor
            // regression and bucket evacuation.
            let f_cost = match state & 7 {
                0 => (state as i32).wrapping_add(1 << 20),
                1 => -((state >> 4) as i32 & 0x3f) - seq as i32 / 4,
                2 => i32::MIN + (state >> 12) as i32,
                3 => i32::MAX - (state >> 12) as i32,
                _ => (state >> 8) as i32 % 4096 + seq as i32,
            };
            queue.push(f_cost, seq, u64::from(seq));
            reference.insert((f_cost, seq), u64::from(seq));
            let pops = state & 3;
            for _ in 0..pops {
                assert_eq!(queue.pop(), reference.pop_first().map(|(_, v)| v));
            }
        }
        while let Some((_, v)) = reference.pop_first() {
            assert_eq!(queue.pop(), Some(v));
        }
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn window_wrap_and_cursor_regression() {
        let mut queue = OpenQueue::default();
        queue.ensure_capacity(1024);
        let mut reference = std::collections::BTreeMap::new();
        let mut seq = 0u32;
        for base in [100_000i32, -100_000, 0, 1 << 23] {
            for delta in [0i32, WINDOW as i32 / 2, WINDOW as i32 - 1, WINDOW as i32 + 7] {
                queue.push(base + delta, seq, u64::from(seq));
                reference.insert((base + delta, seq), u64::from(seq));
                seq += 1;
            }
            // Pop the minimum, then push below it to move the cursor backwards.
            assert_eq!(queue.pop(), reference.pop_first().map(|(_, v)| v));
            for back in [1i32, 37, WINDOW as i32 / 3, WINDOW as i32 + 11] {
                queue.push(base - back, seq, u64::from(seq));
                reference.insert((base - back, seq), u64::from(seq));
                seq += 1;
                assert_eq!(queue.pop(), reference.pop_first().map(|(_, v)| v));
            }
        }
        while let Some((_, v)) = reference.pop_first() {
            assert_eq!(queue.pop(), Some(v));
        }
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn reconstructs_negative_zero_and_extreme_bucket_costs() {
        let mut queue = OpenQueue::default();
        queue.ensure_capacity(1024);
        let mut reference = std::collections::BTreeMap::new();
        let mut seq = 0u32;

        // Exercise bucket reconstruction near i32::MIN, across 0, and near i32::MAX,
        // including cursor regression that triggers evacuate_bucket on bucketed entries.
        let bases = [
            i32::MIN,
            i32::MIN + 100,
            -(WINDOW as i32 / 2),
            -100,
            0,
            i32::MAX - (WINDOW as i32 - 1),
            i32::MAX - 100,
        ];
        for base in bases {
            queue.clear();
            reference.clear();
            for offset in [0i32, 1, 63, 64, 4095, 4096, WINDOW as i32 / 2, WINDOW as i32 - 1] {
                if let Some(cost) = base.checked_add(offset) {
                    queue.push(cost, seq, u64::from(seq));
                    reference.insert((cost, seq), u64::from(seq));
                    seq += 1;
                }
            }
            if let Some(back) = base.checked_sub(73) {
                // Moves cursor backwards so top buckets must evacuate with reconstructed costs.
                queue.push(back, seq, u64::from(seq));
                reference.insert((back, seq), u64::from(seq));
                seq += 1;
            }
            while let Some((_, v)) = reference.pop_first() {
                assert_eq!(queue.pop(), Some(v));
            }
            assert_eq!(queue.pop(), None);
        }
    }

    #[test]
    fn lazy_allocation_skips_buckets_for_small_searches() {
        let mut queue = OpenQueue::default();
        queue.ensure_capacity(500);
        assert!(queue.buckets.is_empty());
        assert!(queue.bits.is_empty());

        let mut reference = std::collections::BTreeMap::new();
        for seq in 0..LAZY_PROMOTE_COUNT as u32 {
            let cost = (seq as i32 * 37) % 1000 - 500;
            queue.push(cost, seq, u64::from(seq));
            reference.insert((cost, seq), u64::from(seq));
        }
        assert!(queue.buckets.is_empty());
        assert!(queue.bits.is_empty());

        for _ in 0..64 {
            assert_eq!(queue.pop(), reference.pop_first().map(|(_, v)| v));
        }
        queue.clear();
        assert!(queue.buckets.is_empty());
        assert_eq!(queue.summary, [0; SUMMARY_WORDS]);
        assert_eq!(queue.pop(), None);

        // Exceeding LAZY_PROMOTE_COUNT lazily allocates buckets and preserves ordering.
        reference.clear();
        for seq in 0..(LAZY_PROMOTE_COUNT as u32 + 50) {
            let cost = (seq as i32 * 53) % 2000 - 1000;
            queue.push(cost, seq, u64::from(seq));
            reference.insert((cost, seq), u64::from(seq));
        }
        assert!(!queue.buckets.is_empty());
        while let Some((_, v)) = reference.pop_first() {
            assert_eq!(queue.pop(), Some(v));
        }
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn clear_resets_summary_bits_and_buckets() {
        let mut queue = OpenQueue::default();
        queue.ensure_capacity(1024);
        for (i, cost) in [0i32, 1, 63, 64, 4095, 4096, 8192, 16383].into_iter().enumerate() {
            queue.push(cost, i as u32, i as u64);
        }
        assert!(queue.summary.iter().any(|&w| w != 0));
        queue.clear();
        assert_eq!(queue.summary, [0; SUMMARY_WORDS]);
        assert!(queue.bits.iter().all(|&w| w == 0));
        assert!(queue.buckets.iter().all(|&b| b == Bucket::EMPTY));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn unaligned_regression_evacuates_next_summary_block() {
        let mut q = OpenQueue::default();
        q.ensure_capacity(1024);
        q.push(8000, 0, 0);
        q.push(WINDOW as i32 + 4100, 1, 1);
        q.push(100, 2, 2); // evacuates residues [100, 8000); summary block 0 is empty
        assert_eq!([q.pop(), q.pop(), q.pop(), q.pop()], [Some(2), Some(0), Some(1), None]);
    }
}

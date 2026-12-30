//! Min-priority queue for the A\* open set.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// Number of one-cost-wide buckets in the circular window. Keys within
/// `[cursor, cursor + WINDOW)` live in buckets; farther keys (and keys that
/// would collide after a backward cursor move) go to the overflow heap.
const WINDOW: usize = 1 << 14;
const WINDOW_MASK: usize = WINDOW - 1;
const BIT_WORDS: usize = WINDOW / 64;
const EMPTY: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    f_cost: i32,
    seq: u32,
    payload: u64,
    next: u32,
}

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
    head: Vec<u32>,
    tail: Vec<u32>,
    bits: Vec<u64>,
    entries: Vec<Entry>,
    free: u32,
    overflow: BinaryHeap<Reverse<(u64, u64)>>,
    cursor: i64,
    count: usize,
}

impl Default for OpenQueue {
    fn default() -> Self {
        Self {
            head: Vec::new(),
            tail: Vec::new(),
            bits: Vec::new(),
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
        if self.head.is_empty() {
            self.head = vec![EMPTY; WINDOW];
            self.tail = vec![EMPTY; WINDOW];
            self.bits = vec![0; BIT_WORDS];
        }
    }

    pub(crate) fn clear(&mut self) {
        if !self.head.is_empty() {
            self.head.fill(EMPTY);
            self.tail.fill(EMPTY);
            self.bits.fill(0);
        }
        self.entries.clear();
        self.free = EMPTY;
        self.overflow.clear();
        self.cursor = 0;
        self.count = 0;
    }

    /// Grows the backing storage to hold at least `total` entries.
    pub(crate) fn ensure_capacity(&mut self, total: usize) {
        self.init_buckets();
        self.entries.reserve(total.saturating_sub(self.entries.len()));
    }

    #[inline]
    fn alloc_entry(&mut self, f_cost: i32, seq: u32, payload: u64) -> u32 {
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
            f_cost,
            seq,
            payload,
            next: EMPTY,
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
        self.bits[bucket >> 6] |= 1u64 << (bucket & 63);
    }

    #[inline]
    fn clear_bit(&mut self, bucket: usize) {
        self.bits[bucket >> 6] &= !(1u64 << (bucket & 63));
    }

    #[inline]
    fn evacuate_bucket(&mut self, bucket: usize) {
        let mut idx = self.head[bucket];
        if idx == EMPTY {
            return;
        }
        self.head[bucket] = EMPTY;
        self.tail[bucket] = EMPTY;
        self.clear_bit(bucket);
        while idx != EMPTY {
            let entry = self.entries[idx as usize];
            self.overflow
                .push(Reverse((encode_key(entry.f_cost, entry.seq), entry.payload)));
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
            let word = pos >> 6;
            let bit = pos & 63;
            let take = (64 - bit).min(remaining);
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
        for word in 0..BIT_WORDS {
            let mut hits = self.bits[word];
            while hits != 0 {
                let b = word * 64 + hits.trailing_zeros() as usize;
                self.evacuate_bucket(b);
                hits &= hits - 1;
            }
        }
    }

    #[inline]
    fn find_next_bucket(&self) -> Option<usize> {
        let start = residue(self.cursor);
        let start_word = start >> 6;
        let start_bit = start & 63;
        let first = self.bits[start_word] & (!0u64 << start_bit);
        if first != 0 {
            return Some(start_word * 64 + first.trailing_zeros() as usize);
        }
        for word in (start_word + 1)..BIT_WORDS {
            let bits = self.bits[word];
            if bits != 0 {
                return Some(word * 64 + bits.trailing_zeros() as usize);
            }
        }
        for word in 0..start_word {
            let bits = self.bits[word];
            if bits != 0 {
                return Some(word * 64 + bits.trailing_zeros() as usize);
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
        if self.head.is_empty() {
            self.init_buckets();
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
            let eidx = self.alloc_entry(f_cost, seq, payload);
            let tail = self.tail[bucket];
            if tail == EMPTY {
                self.head[bucket] = eidx;
                self.tail[bucket] = eidx;
                self.set_bit(bucket);
            } else {
                debug_assert!(self.entries[tail as usize].seq < seq, "seq must increase");
                self.entries[tail as usize].next = eidx;
                self.tail[bucket] = eidx;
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
            let eidx = self.head[bucket];
            let entry = self.entries[eidx as usize];
            let bucket_key = encode_key(entry.f_cost, entry.seq);
            let take_bucket = match self.overflow.peek() {
                Some(Reverse((overflow_key, _))) => bucket_key <= *overflow_key,
                None => true,
            };
            if take_bucket {
                let next = entry.next;
                self.head[bucket] = next;
                if next == EMPTY {
                    self.tail[bucket] = EMPTY;
                    self.clear_bit(bucket);
                }
                self.free_entry(eidx);
                self.cursor = i64::from(entry.f_cost);
                self.count -= 1;
                return Some(entry.payload);
            }
        }
        let Reverse((key, payload)) = self.overflow.pop()?;
        let f = i64::from(decode_f_cost(key));
        if f < self.cursor {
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
}

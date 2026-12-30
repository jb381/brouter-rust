//! Min-priority queue for the A\* open set.

const ARITY: usize = 4;

/// Four-ary min-heap popping by `(f_cost, seq)`.
///
/// `seq` is the insertion counter, so equal costs pop in insertion order. That tie-break decides
/// between equally good routes and must not change. Sort keys and payloads live in separate
/// arrays so that a sift only touches the keys it compares.
#[derive(Debug, Default)]
pub(crate) struct OpenQueue {
    /// Upper 32 bits: sign-flipped `f_cost`; lower 32 bits: `seq`.
    keys: Vec<u64>,
    /// Opaque payload accompanying each key (slot index and generation tag).
    payloads: Vec<u64>,
}

impl OpenQueue {
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.payloads.clear();
    }

    /// Grows the backing storage to hold at least `total` entries.
    pub(crate) fn ensure_capacity(&mut self, total: usize) {
        self.keys.reserve(total.saturating_sub(self.keys.len()));
        self.payloads
            .reserve(total.saturating_sub(self.payloads.len()));
    }

    #[inline]
    pub(crate) fn push(&mut self, f_cost: i32, seq: u32, payload: u64) {
        let key = (u64::from((f_cost as u32) ^ 0x8000_0000) << 32) | u64::from(seq);
        let mut pos = self.keys.len();
        self.keys.push(key);
        self.payloads.push(payload);
        while pos > 0 {
            let parent = (pos - 1) / ARITY;
            if self.keys[parent] <= key {
                break;
            }
            self.keys[pos] = self.keys[parent];
            self.payloads[pos] = self.payloads[parent];
            pos = parent;
        }
        self.keys[pos] = key;
        self.payloads[pos] = payload;
    }

    /// Removes the entry with the smallest `(f_cost, seq)` and returns its payload.
    #[inline]
    pub(crate) fn pop(&mut self) -> Option<u64> {
        let key = self.keys.pop()?;
        let payload = self.payloads.pop()?;
        let len = self.keys.len();
        if len == 0 {
            return Some(payload);
        }
        let top = self.payloads[0];
        let mut pos = 0;
        loop {
            let first = pos * ARITY + 1;
            if first >= len {
                break;
            }
            let children = &self.keys[first..(first + ARITY).min(len)];
            let mut best = 0;
            let mut best_key = children[0];
            for (i, &k) in children.iter().enumerate().skip(1) {
                if k < best_key {
                    best = i;
                    best_key = k;
                }
            }
            if key <= best_key {
                break;
            }
            self.keys[pos] = best_key;
            self.payloads[pos] = self.payloads[first + best];
            pos = first + best;
        }
        self.keys[pos] = key;
        self.payloads[pos] = payload;
        Some(top)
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
        for (i, &(f_cost, seq)) in cases.iter().enumerate().rev() {
            queue.push(f_cost, seq, i as u64);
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
            let payload = u64::from(!seq);
            queue.push(f_cost, seq, payload);
            reference.insert((f_cost, seq), payload);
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
}

//! Bit-exact port of `btools.util.BitCoderContext` split into a zero-copy
//! `BitReader<'a>` and an owning `BitWriter`.

/// Zero-copy bit-level decoder matching `btools.util.BitCoderContext` read operations.
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Index of the next unread byte in `data` (may advance past `data.len()` as virtual zero bytes).
    idx: usize,
    /// Number of valid unread bits currently in `b` (`0..=64`).
    bits: u32,
    /// Bit buffer (LSB-first).
    b: u64,
}

impl<'a> BitReader<'a> {
    #[inline]
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            idx: 0,
            bits: 0,
            b: 0,
        }
    }

    #[inline]
    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    #[inline]
    pub fn bit_position(&self) -> usize {
        (self.idx << 3).saturating_sub(self.bits as usize)
    }

    /// Refills `self.b` to `56..=63` valid bits using Fabian Giesen's Variant-4 8-byte load.
    #[inline]
    fn refill_to_56(&mut self) {
        if let Some(chunk) = self.data.get(self.idx..).and_then(|s| s.first_chunk::<8>()) {
            self.b |= u64::from_le_bytes(*chunk) << self.bits;
            self.idx += ((63 - self.bits) >> 3) as usize;
            self.bits |= 56;
            return;
        }
        self.fill_buffer_tail();
    }

    #[inline]
    fn fill_buffer(&mut self) {
        if self.bits < 32 {
            self.refill_to_56();
        }
    }

    #[inline]
    fn fill_buffer_48(&mut self) {
        if self.bits < 48 {
            self.refill_to_56();
        }
    }

    #[cold]
    #[inline(never)]
    fn fill_buffer_tail(&mut self) {
        while self.bits < 56 {
            if let Some(&byte) = self.data.get(self.idx) {
                self.b |= u64::from(byte) << self.bits;
            }
            // Match Java's idx++ behavior past idxMax so bit_position() stays exact.
            self.idx += 1;
            self.bits += 8;
        }
    }

    #[cold]
    #[inline(never)]
    fn refill_empty(&mut self) {
        if let Some(chunk) = self.data.get(self.idx..).and_then(|s| s.first_chunk::<8>()) {
            self.b = u64::from_le_bytes(*chunk);
            self.idx += 8;
            self.bits = 64;
        } else {
            self.fill_buffer_tail();
        }
    }

    #[inline]
    pub fn decode_bit(&mut self) -> bool {
        if self.bits == 0 {
            self.refill_empty();
        }
        let value = (self.b & 1) != 0;
        self.b >>= 1;
        self.bits -= 1;
        value
    }

    /// Decodes an unsigned integer in `0..=max` matching `BitCoderContext.decodeBounded`.
    #[inline]
    pub fn decode_bounded(&mut self, max: u32) -> u32 {
        if max == 0 {
            return 0;
        }
        self.fill_buffer();
        let k = max.ilog2();
        let base = 1u32 << k;
        let low_mask = base - 1;
        let low = (self.b as u32) & low_mask;
        let r = max - base;
        let extra_mask = 0u32.wrapping_sub(u32::from(low <= r));
        let high_bit = (((self.b >> k) as u32) & 1) << k;
        let value = low | (high_bit & extra_mask);
        let consumed = k + (extra_mask & 1);
        self.b >>= consumed;
        self.bits -= consumed;
        value
    }

    /// Reference slow-path `decodeVarBits2`, bounded to prevent infinite loops on truncated streams.
    #[cfg(test)]
    fn decode_var_bits_slow(&mut self) -> i32 {
        let mut range = 0u32;
        for _ in 0..31 {
            if self.decode_bit() {
                return range.wrapping_add(self.decode_bounded(range)) as i32;
            }
            range = range.wrapping_mul(2).wrapping_add(1);
        }
        // Truncated/corrupt stream with >= 31 leading zeros: stop rather than loop forever.
        0
    }

    /// Branchless `decodeVarBits` accelerated via `trailing_zeros()` with zero lookup tables.
    #[inline]
    pub fn decode_var_bits(&mut self) -> u32 {
        self.fill_buffer();
        let z = self.b.trailing_zeros();
        if z <= 15 {
            let range = (1u32 << z) - 1;
            let value = ((self.b >> (z + 1)) as u32) & range;
            let consumed = 2 * z + 1;
            self.b >>= consumed;
            self.bits -= consumed;
            return range + value;
        }
        self.decode_var_bits_large(z)
    }

    /// Decodes a signed noisy diff using a single refill on the common `z <= 15` path
    /// (`nb + 2*z + 2 <= 48`).
    ///
    /// Precondition: callers must pass `nb <= 16` (checked by `debug_assert!`).
    #[inline]
    pub fn decode_noisy_diff_small(&mut self, nb: u32) -> i32 {
        debug_assert!(nb <= 16);
        self.fill_buffer_48();
        let low = (self.b as u32) & ((1u32 << nb) - 1);
        let rest = self.b >> nb;
        let z = rest.trailing_zeros();
        if z <= 15 {
            let base = if nb > 0 {
                (low as i32).wrapping_sub(1i32 << (nb - 1))
            } else {
                0
            };
            if z == 0 {
                let consumed = nb + 1;
                self.b >>= consumed;
                self.bits -= consumed;
                return base;
            }
            let range = (1u32 << z) - 1;
            let raw = ((rest >> (z + 1)) as u32) & range;
            let mut val2 = (range + raw).wrapping_shl(nb) as i32;
            let sign_pos = 2 * z + 1;
            if ((rest >> sign_pos) & 1) != 0 {
                val2 = val2.wrapping_neg();
            }
            let consumed = nb + sign_pos + 1;
            self.b >>= consumed;
            self.bits -= consumed;
            return base.wrapping_add(val2);
        }
        self.decode_noisy_diff_fallback(nb, low, z)
    }

    #[cold]
    #[inline(never)]
    fn decode_noisy_diff_fallback(&mut self, nb: u32, low: u32, z: u32) -> i32 {
        self.b >>= nb;
        self.bits -= nb;
        let base = if nb > 0 {
            (low as i32).wrapping_sub(1i32 << (nb - 1))
        } else {
            0
        };
        let mut val2 = self.decode_var_bits_large(z).wrapping_shl(nb) as i32;
        if val2 != 0 && self.decode_bit() {
            val2 = val2.wrapping_neg();
        }
        base.wrapping_add(val2)
    }

    #[cold]
    #[inline(never)]
    fn decode_var_bits_large(&mut self, z: u32) -> u32 {
        if z <= 30 {
            let consumed = 2 * z + 1;
            let range = (1u32 << z) - 1;
            if consumed <= self.bits {
                let value = ((self.b >> (z + 1)) as u32) & range;
                self.b >>= consumed;
                self.bits -= consumed;
                return range + value;
            }
            self.b >>= z + 1;
            self.bits -= z + 1;
            self.fill_buffer();
            let value = (self.b as u32) & range;
            self.b >>= z;
            self.bits -= z;
            return range + value;
        }
        // Truncated/corrupt stream with >= 31 leading zeros: consume exactly 31 bits and return 0.
        self.b >>= 31;
        self.bits -= 31;
        0
    }

    /// Decodes `count` LSB-first bits (`0..=32`).
    #[inline]
    pub fn decode_bits(&mut self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let count = count.min(32);
        self.fill_buffer();
        let mask = u32::MAX >> (32 - count);
        let value = (self.b as u32) & mask;
        self.b >>= count;
        self.bits -= count;
        value
    }

    /// Peeks up to 24 LSB-first bits without advancing `bit_position()`.
    /// Past EOF, unread bits are zero-padded.
    #[inline]
    pub fn peek_bits(&mut self, count: u32) -> u32 {
        debug_assert!(count <= 24);
        if count == 0 {
            return 0;
        }
        let count = count.min(24);
        self.fill_buffer();
        let mask = u32::MAX >> (32 - count);
        (self.b as u32) & mask
    }

    /// Advances the reader by `count` bits (fast path when `count <= self.bits`, e.g. after [`Self::peek_bits`]).
    #[inline]
    pub fn consume_bits(&mut self, count: u32) {
        if count == 0 {
            return;
        }
        if count <= self.bits {
            self.b >>= count;
            self.bits -= count;
        } else {
            let mut rem = count - self.bits;
            self.b = 0;
            self.bits = 0;
            while rem > 0 {
                let step = rem.min(32);
                let _ = self.decode_bits(step);
                rem -= step;
            }
        }
    }

    /// Decodes `count` bits in reversed bit order (matching `BitCoderContext.decodeBitsReverse`).
    #[inline]
    pub fn decode_bits_reverse(&mut self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let count = count.min(32);
        self.decode_bits(count).reverse_bits() >> (32 - count)
    }
}

/// Owning bit-level encoder matching `btools.util.BitCoderContext` write operations.
#[derive(Debug, Clone, Default)]
pub struct BitWriter {
    buf: Vec<u8>,
    bits: u32,
    b: u64,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            bits: 0,
            b: 0,
        }
    }

    #[inline]
    pub fn bit_position(&self) -> usize {
        (self.buf.len() << 3) + self.bits as usize
    }

    /// Resets the writer to an empty bit stream while retaining allocated buffer capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.buf.clear();
        self.bits = 0;
        self.b = 0;
    }

    #[inline]
    fn flush_bytes(&mut self) {
        if self.bits >= 32 {
            self.buf.extend_from_slice(&(self.b as u32).to_le_bytes());
            self.b >>= 32;
            self.bits -= 32;
        }
        while self.bits >= 8 {
            self.buf.push((self.b & 0xff) as u8);
            self.b >>= 8;
            self.bits -= 8;
        }
    }

    #[inline]
    pub fn encode_bit(&mut self, value: bool) {
        if self.bits >= 32 {
            self.buf.extend_from_slice(&(self.b as u32).to_le_bytes());
            self.b >>= 32;
            self.bits -= 32;
        }
        if value {
            self.b |= 1u64 << self.bits;
        }
        self.bits += 1;
    }

    #[inline]
    pub fn encode_bounded(&mut self, mut max: u32, value: u32) {
        let mut im = 1u32;
        while im <= max {
            if (value & im) != 0 {
                self.encode_bit(true);
                max -= im;
            } else {
                self.encode_bit(false);
            }
            match im.checked_shl(1) {
                Some(next) if next != 0 => im = next,
                _ => break,
            }
        }
    }

    #[cfg(test)]
    fn encode_var_bits_slow(&mut self, mut value: u32) {
        let mut range = 0u32;
        while value > range {
            self.encode_bit(false);
            value -= range + 1;
            range = 2 * range + 1;
        }
        self.encode_bit(true);
        self.encode_bounded(range, value);
    }

    #[cold]
    #[inline(never)]
    fn write_bits_wide(&mut self, code: u64, total: u32) {
        self.flush_bytes();
        let room = 64 - self.bits;
        if total <= room {
            self.b |= code << self.bits;
            self.bits += total;
            return;
        }
        if room == 64 {
            // Only reachable for `total == 65` (`value == u32::MAX`), whose 65th bit is 0.
            self.buf.extend_from_slice(&code.to_le_bytes());
            self.b = 0;
            self.bits = total - 64;
        } else {
            let mask = (1u64 << room) - 1;
            self.b |= (code & mask) << self.bits;
            self.buf.extend_from_slice(&self.b.to_le_bytes());
            self.b = code >> room;
            self.bits = total - room;
        }
    }

    #[inline]
    pub fn encode_var_bits(&mut self, value: u32) {
        let n = u64::from(value) + 1;
        let z = n.ilog2(); // 0..=32
        let low = n - (1u64 << z);
        let code = (1u64 << z) | (low << (z + 1));
        let total = 2 * z + 1; // 1..=65
        if self.bits + total <= 64 {
            self.b |= code << self.bits;
            self.bits += total;
        } else {
            self.write_bits_wide(code, total);
        }
    }

    /// Encodes the lowest `count` bits of `value` LSB-first (`count <= 64`).
    #[inline]
    pub fn encode_bits_lsb(&mut self, mut count: u32, mut value: u64) {
        count = count.min(64);
        if count == 0 {
            return;
        }
        if self.bits + count > 64 {
            self.flush_bytes();
        }
        if count <= 56 {
            let mask = (1u64 << count) - 1;
            self.b |= (value & mask) << self.bits;
            self.bits += count;
            if self.bits >= 32 {
                self.flush_bytes();
            }
            return;
        }
        // 57..=64 bits: flush first (self.bits <= 7), emit 32 bits, flush, emit remaining.
        self.flush_bytes();
        self.b |= (value & 0xffff_ffff) << self.bits;
        self.bits += 32;
        self.flush_bytes();
        value >>= 32;
        count -= 32;
        let mask = if count == 32 {
            0xffff_ffff
        } else {
            (1u64 << count) - 1
        };
        self.b |= (value & mask) << self.bits;
        self.bits += count;
        if self.bits >= 32 {
            self.flush_bytes();
        }
    }

    /// Encodes `count` bits of `value` MSB-first (inverse of `decode_bits_reverse`).
    #[inline]
    pub fn encode_bits_reverse(&mut self, count: u32, value: u32) {
        let count = count.min(32);
        if count == 0 {
            return;
        }
        let reversed = value.reverse_bits() >> (32 - count);
        self.encode_bits_lsb(count, u64::from(reversed));
    }

    /// Flushes remaining buffered bits (padding with zero bits) and returns the encoded byte slice
    /// without releasing the underlying buffer. Call [`Self::clear`] before reusing.
    #[inline]
    pub fn finish_slice(&mut self) -> &[u8] {
        self.flush_bytes();
        if self.bits > 0 {
            self.buf.push((self.b & 0xff) as u8);
            self.b = 0;
            self.bits = 0;
        }
        &self.buf
    }

    /// Flushes remaining buffered bits (padding with zero bits) and returns the encoded bytes.
    pub fn finish(mut self) -> Vec<u8> {
        self.flush_bytes();
        if self.bits > 0 {
            self.buf.push((self.b & 0xff) as u8);
            self.b = 0;
            self.bits = 0;
        }
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn var_bits_round_trip() {
        let mut w = BitWriter::new();
        for i in 0..31 {
            w.encode_var_bits((1u32 << i) + 3);
        }
        for i in (0..100_000u32).step_by(13) {
            w.encode_var_bits(i);
        }
        let data = w.finish();
        let mut r = BitReader::new(&data);

        for i in 0..31 {
            assert_eq!(r.decode_var_bits(), (1u32 << i) + 3);
        }
        for i in (0..100_000u32).step_by(13) {
            assert_eq!(r.decode_var_bits(), i);
        }
    }

    #[test]
    fn var_bits_matches_slow_across_boundaries_and_truncation() {
        let mut values = Vec::new();
        values.extend(0..=512u32);
        for k in 1..=31u32 {
            let p = 1u32 << k;
            for delta in [-2i64, -1, 0, 1, 2] {
                let cand = i64::from(p) + delta;
                if cand >= 0 && cand <= i64::from(0x7fff_fffe_u32) {
                    values.push(cand as u32);
                }
            }
        }
        values.push(0x7fff_fffe);

        // Verify encoder equivalence (including u32::MAX and arbitrary bit offsets)
        for offset in 0..8u32 {
            let mut fast = BitWriter::new();
            let mut slow = BitWriter::new();
            for _ in 0..offset {
                fast.encode_bit(true);
                slow.encode_bit(true);
            }
            for &v in values.iter().chain(&[0x7fff_ffff, u32::MAX - 1, u32::MAX]) {
                fast.encode_var_bits(v);
                slow.encode_var_bits_slow(v);
                assert_eq!(fast.bit_position(), slow.bit_position(), "offset={offset} v={v}");
            }
            assert_eq!(fast.finish(), slow.finish(), "offset={offset}");
        }

        // Verify decoder equivalence against decode_var_bits_slow
        let mut w = BitWriter::new();
        for &v in &values {
            w.encode_var_bits(v);
        }
        let data = w.finish();
        let mut rf = BitReader::new(&data);
        let mut rs = BitReader::new(&data);
        for &expected in &values {
            let vf = rf.decode_var_bits();
            let vs = rs.decode_var_bits_slow() as u32;
            assert_eq!(vf, expected);
            assert_eq!(vf, vs);
            assert_eq!(rf.bit_position(), rs.bit_position());
        }

        // Truncated / all-zero stream: 31 leading zeros returns 0 and consumes exactly 31 bits
        for buf in [&[][..], &[0u8; 1][..], &[0u8; 4][..], &[0, 0, 0, 0x80][..], &[0u8; 8][..]] {
            let mut rf = BitReader::new(buf);
            let mut rs = BitReader::new(buf);
            assert_eq!(rf.decode_var_bits(), rs.decode_var_bits_slow() as u32);
            assert_eq!(rf.bit_position(), 31);
            assert_eq!(rf.bit_position(), rs.bit_position());
            // Next bit must also match (e.g., bit 31 == 1 for [0, 0, 0, 0x80])
            assert_eq!(rf.decode_bit(), rs.decode_bit());
            assert_eq!(rf.bit_position(), 32);
        }
    }

    #[test]
    fn bounded_round_trip() {
        let mut w = BitWriter::new();
        for max in 0..=300u32 {
            for val in [0, max / 3, max / 2, max] {
                w.encode_bounded(max, val);
            }
        }
        let data = w.finish();
        let mut r = BitReader::new(&data);
        for max in 0..=300u32 {
            for val in [0, max / 3, max / 2, max] {
                assert_eq!(r.decode_bounded(max), val, "max={max}, val={val}");
            }
        }
    }

    #[test]
    fn bounded_edge_values_and_bit_positions() {
        let mut maxes = vec![0u32, 1, 2, 3, 4, 7, 8, 15, 16, 255, 256, u32::MAX - 1, u32::MAX];
        for k in 1..=31u32 {
            let p = 1u32 << k;
            maxes.push(p - 1);
            maxes.push(p);
            if let Some(next) = p.checked_add(1) {
                maxes.push(next);
            }
        }
        let mut w = BitWriter::new();
        let mut cases = Vec::new();
        for &max in &maxes {
            let vals = [0, 1.min(max), max / 2, max.saturating_sub(1), max];
            for val in vals {
                w.encode_bounded(max, val);
                cases.push((max, val, w.bit_position()));
            }
        }
        let data = w.finish();
        let mut r = BitReader::new(&data);
        for (max, expected, expected_pos) in cases {
            assert_eq!(r.decode_bounded(max), expected, "max={max}");
            assert_eq!(r.bit_position(), expected_pos, "max={max} pos");
        }
    }

    #[test]
    fn bit_position_exact_past_eof() {
        for len in 0..=9usize {
            let data: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(37) ^ 0xa5).collect();
            let mut r = BitReader::new(&data);
            let mut expected = 0usize;
            for step in 0..40usize {
                match step % 5 {
                    0 => {
                        let _ = r.decode_bit();
                        expected += 1;
                    }
                    1 => {
                        let c = ((step * 7) % 33) as u32;
                        let _ = r.decode_bits(c);
                        expected += c as usize;
                    }
                    2 => {
                        let c = ((step * 5) % 33) as u32;
                        let _ = r.decode_bits_reverse(c);
                        expected += c as usize;
                    }
                    3 => {
                        let _ = r.decode_bounded(0);
                    }
                    _ => {
                        let _ = r.decode_bounded(u32::MAX);
                        expected += 32;
                    }
                }
                assert_eq!(r.bit_position(), expected, "len={len} step={step}");
            }
        }
    }

    #[test]
    fn bits_reverse_round_trip() {
        let mut w = BitWriter::new();
        let cases = [
            (0, 0),
            (1, 1),
            (4, 0b1011),
            (8, 0xa5),
            (13, 0x1a5b),
            (20, 0xd_ef12),
            (32, 0xdead_beef),
        ];
        for &(count, val) in &cases {
            w.encode_bits_reverse(count, val);
        }
        let data = w.finish();
        let mut r = BitReader::new(&data);
        for &(count, val) in &cases {
            assert_eq!(r.decode_bits_reverse(count), val);
        }
    }

    #[test]
    fn decode_bits_clamps_counts_above_32() {
        let data = [0xffu8; 16];
        let mut r = BitReader::new(&data);
        assert_eq!(r.decode_bits(32), u32::MAX);
        assert_eq!(r.decode_bits(64), u32::MAX);
        assert_eq!(r.decode_bits(u32::MAX), u32::MAX);

        let mut r2 = BitReader::new(&data);
        assert_eq!(r2.decode_bits_reverse(32), u32::MAX);
        assert_eq!(r2.decode_bits_reverse(64), u32::MAX);
        assert_eq!(r2.decode_bits_reverse(u32::MAX), u32::MAX);
    }

    #[test]
    fn peek_consume_and_encode_bits_lsb_round_trip() {
        let mut w = BitWriter::with_capacity(32);
        let samples: &[(u32, u64)] = &[
            (1, 1),
            (5, 0b10110),
            (8, 0xa5),
            (17, 0x1_5a5a),
            (32, 0xdead_beef),
            (56, 0x00ab_cdef_1234_5678),
            (57, 0x01ab_cdef_1234_5678),
            (64, 0xfedc_ba98_7654_3210),
        ];
        for &(len, val) in samples {
            w.encode_bits_lsb(len, val);
        }
        // Verify bit-for-bit parity against bit-by-bit encode_bit
        let mut w_ref = BitWriter::new();
        for &(len, val) in samples {
            for i in 0..len {
                w_ref.encode_bit(((val >> i) & 1) != 0);
            }
        }
        let fast = w.finish_slice().to_vec();
        let expected = w_ref.finish();
        assert_eq!(fast, expected);

        // Verify clear() + reuse produces identical output
        w.clear();
        assert_eq!(w.bit_position(), 0);
        w.encode_bits_reverse(32, 0x89ab_cdef);
        w.encode_bits_reverse(13, 0x1a5b);
        let reused = w.finish_slice().to_vec();
        let mut r_reused = BitReader::new(&reused);
        assert_eq!(r_reused.decode_bits_reverse(32), 0x89ab_cdef);
        assert_eq!(r_reused.decode_bits_reverse(13), 0x1a5b);

        // Verify peek_bits/consume_bits invariance past EOF
        let short = [0b1011_0101u8];
        let mut r = BitReader::new(&short);
        assert_eq!(r.bit_position(), 0);
        let p = r.peek_bits(8);
        assert_eq!(p, 0b1011_0101);
        assert_eq!(r.bit_position(), 0);
        r.consume_bits(3);
        assert_eq!(r.bit_position(), 3);
        assert_eq!(r.peek_bits(8), 0b0001_0110);
        assert_eq!(r.bit_position(), 3);
        r.consume_bits(5);
        assert_eq!(r.bit_position(), 8);
        assert_eq!(r.peek_bits(8), 0);
        assert_eq!(r.bit_position(), 8);
    }

    #[test]
    fn variant4_refill_matches_bit_by_bit_reference() {
        fn ref_bit(data: &[u8], pos: &mut usize) -> u32 {
            let byte = data.get(*pos >> 3).copied().unwrap_or(0);
            let bit = (byte >> (*pos & 7)) & 1;
            *pos += 1;
            u32::from(bit)
        }
        fn ref_bits(data: &[u8], pos: &mut usize, count: u32) -> u32 {
            let mut val = 0u32;
            for i in 0..count.min(32) {
                val |= ref_bit(data, pos) << i;
            }
            val
        }
        fn ref_var_bits(data: &[u8], pos: &mut usize) -> u32 {
            let mut range = 0u32;
            for _ in 0..31 {
                if ref_bit(data, pos) != 0 {
                    let mut v = 0u32;
                    let mut im = 1u32;
                    let mut max = range;
                    while im <= max {
                        if ref_bit(data, pos) != 0 {
                            v |= im;
                            max -= im;
                        }
                        match im.checked_shl(1) {
                            Some(next) if next != 0 => im = next,
                            _ => break,
                        }
                    }
                    return range.wrapping_add(v);
                }
                range = range.wrapping_mul(2).wrapping_add(1);
            }
            0
        }
        fn ref_noisy_diff(data: &[u8], pos: &mut usize, nb: u32) -> i32 {
            let base = if nb > 0 {
                (ref_bits(data, pos, nb) as i32).wrapping_sub(1i32 << (nb - 1))
            } else {
                0
            };
            let mut val2 = ref_var_bits(data, pos).wrapping_shl(nb) as i32;
            if val2 != 0 && ref_bit(data, pos) != 0 {
                val2 = val2.wrapping_neg();
            }
            base.wrapping_add(val2)
        }

        // Cover empty, sub-word, exact word, and multi-word buffers with alternating 0x00/0xFF
        // bytes so stale bits above `self.bits` would immediately corrupt subsequent `|=` refills.
        let mut seed = 0x1234_5678_9abc_def0_u64;
        let mut next = || -> u64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };
        for len in 0..=40usize {
            let data: Vec<u8> = (0..len)
                .map(|i| match i % 5 {
                    0 => 0xff,
                    1 => 0x00,
                    2 => 0xaa,
                    3 => 0x55,
                    _ => (next() >> 32) as u8,
                })
                .collect();
            let mut r = BitReader::new(&data);
            let mut pos = 0usize;
            for step in 0..64usize {
                match (next() >> 56) % 6 {
                    0 => {
                        assert_eq!(r.decode_bit(), ref_bit(&data, &mut pos) != 0, "len={len} step={step}");
                    }
                    1 => {
                        let c = ((next() >> 48) % 33) as u32;
                        assert_eq!(r.decode_bits(c), ref_bits(&data, &mut pos, c), "len={len} step={step} c={c}");
                    }
                    2 => {
                        let c = ((next() >> 48) % 25) as u32;
                        let mut p = pos;
                        assert_eq!(r.peek_bits(c), ref_bits(&data, &mut p, c), "len={len} step={step} peek c={c}");
                        assert_eq!(r.bit_position(), pos);
                        let consume = ((next() >> 40) % 12) as u32;
                        r.consume_bits(consume);
                        pos += consume as usize;
                    }
                    3 => {
                        assert_eq!(r.decode_var_bits(), ref_var_bits(&data, &mut pos), "len={len} step={step} var");
                    }
                    4 => {
                        let nb = [0u32, 1, 5, 8, 10, 15, 16][(next() >> 40) as usize % 7];
                        assert_eq!(
                            r.decode_noisy_diff_small(nb),
                            ref_noisy_diff(&data, &mut pos, nb),
                            "len={len} step={step} nb={nb}"
                        );
                    }
                    _ => {
                        let max = (next() >> 32) as u32 % 1000;
                        let mut tmp = BitReader::new(&data);
                        tmp.consume_bits(pos as u32);
                        let expected_val = tmp.decode_bounded(max);
                        let expected_pos = tmp.bit_position();
                        assert_eq!(r.decode_bounded(max), expected_val, "len={len} step={step} bounded max={max}");
                        pos = expected_pos;
                    }
                }
                assert_eq!(r.bit_position(), pos, "len={len} step={step} pos");
            }
        }
    }
}

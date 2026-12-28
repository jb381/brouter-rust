//! Bit-exact port of `btools.util.BitCoderContext` split into a zero-copy
//! `BitReader<'a>` and an owning `BitWriter`.

use std::sync::LazyLock;

struct LookupTables {
    vl_values: [i32; 4096],
    vl_length: [u8; 4096],
    vc_values: [u32; 4096],
    vc_length: [u8; 4096],
    reverse_byte: [u8; 256],
}

static TABLES: LazyLock<LookupTables> = LazyLock::new(|| {
    let mut vl_values = [0i32; 4096];
    let mut vl_length = [0u8; 4096];
    let mut vc_values = [0u32; 4096];
    let mut vc_length = [0u8; 4096];
    let mut reverse_byte = [0u8; 256];

    let dummy = [0u8; 8];
    for i in 0..4096u32 {
        let mut reader = BitReader {
            data: &dummy,
            idx: 2,
            bits: 14,
            b: 0x1000 + i,
        };
        let b0 = reader.bit_position();
        vl_values[i as usize] = reader.decode_var_bits_slow();
        vl_length[i as usize] = (reader.bit_position() - b0) as u8;
    }

    for i in 0..4096u32 {
        let mut w = BitWriter::with_capacity(4);
        w.encode_var_bits_slow(i);
        // Up to 23 bits fit in `w.b` if we haven't flushed; flush into u32 representation.
        let bit_len = w.bit_position();
        let bytes = w.finish();
        let mut word = 0u32;
        for (j, &byte) in bytes.iter().take(4).enumerate() {
            word |= u32::from(byte) << (j * 8);
        }
        vc_values[i as usize] = word;
        vc_length[i as usize] = bit_len as u8;
    }

    for byte in 0..256u16 {
        let mut r = 0u8;
        for i in 0..8 {
            if (byte & (1 << i)) != 0 {
                r |= 1 << (7 - i);
            }
        }
        reverse_byte[byte as usize] = r;
    }

    LookupTables {
        vl_values,
        vl_length,
        vc_values,
        vc_length,
        reverse_byte,
    }
});

/// Zero-copy bit-level decoder matching `btools.util.BitCoderContext` read operations.
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Index of the next unread byte in `data`.
    idx: usize,
    /// Number of valid unread bits currently in `b`.
    bits: u32,
    /// Bit buffer (LSB-first).
    b: u32,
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

    #[inline]
    fn fill_buffer(&mut self) {
        while self.bits < 24 {
            if self.idx < self.data.len() {
                self.b |= u32::from(self.data[self.idx]) << self.bits;
                self.idx += 1;
            } else {
                // Match Java's idx++ behavior past idxMax so bit_position() stays exact
                self.idx += 1;
            }
            self.bits += 8;
        }
    }

    #[inline]
    pub fn decode_bit(&mut self) -> bool {
        if self.bits == 0 {
            self.bits = 8;
            self.b = if self.idx < self.data.len() {
                u32::from(self.data[self.idx])
            } else {
                0
            };
            self.idx += 1;
        }
        let value = (self.b & 1) != 0;
        self.b >>= 1;
        self.bits -= 1;
        value
    }

    /// Decodes an unsigned integer in `0..=max` matching `BitCoderContext.decodeBounded`.
    #[inline]
    pub fn decode_bounded(&mut self, max: u32) -> u32 {
        let mut value = 0u32;
        let mut im = 1u32;
        while (value | im) <= max {
            if self.bits == 0 {
                self.bits = 8;
                self.b = if self.idx < self.data.len() {
                    u32::from(self.data[self.idx])
                } else {
                    0
                };
                self.idx += 1;
            }
            if (self.b & 1) != 0 {
                value |= im;
            }
            self.b >>= 1;
            self.bits -= 1;
            match im.checked_shl(1) {
                Some(next) if next != 0 => im = next,
                _ => break,
            }
        }
        value
    }

    /// Reference slow-path `decodeVarBits2`, bounded to prevent infinite loops on truncated streams.
    pub fn decode_var_bits_slow(&mut self) -> i32 {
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

    /// Fast table-accelerated `decodeVarBits`.
    #[inline]
    pub fn decode_var_bits(&mut self) -> u32 {
        let tables = &*TABLES;
        self.fill_buffer();
        let b12 = (self.b & 0xfff) as usize;
        let len = u32::from(tables.vl_length[b12]);
        if len <= 12 {
            self.b >>= len;
            self.bits -= len;
            return tables.vl_values[b12] as u32;
        }
        if len <= 23 {
            let len2 = len >> 1;
            self.b >>= len2 + 1;
            let mask = u32::MAX >> (32 - len2);
            let res = mask + (self.b & mask);
            self.b >>= len2;
            self.bits -= len;
            return res;
        }
        if (self.b & 0xff_ffff) != 0 {
            self.b >>= 12;
            let len3 = 1 + (u32::from(tables.vl_length[(self.b & 0xfff) as usize]) >> 1);
            self.b >>= len3;
            let len2 = 11 + len3;
            self.bits -= len2 + 1;
            self.fill_buffer();
            let mask = u32::MAX >> (32 - len2);
            let res = mask + (self.b & mask);
            self.b >>= len2;
            self.bits -= len2;
            return res;
        }
        self.decode_var_bits_slow() as u32
    }

    /// Decodes `count` LSB-first bits (`0..=32`).
    #[inline]
    pub fn decode_bits(&mut self, mut count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        count = count.min(32);
        if count <= 24 {
            self.fill_buffer();
            let mask = u32::MAX >> (32 - count);
            let value = self.b & mask;
            self.b >>= count;
            self.bits -= count;
            return value;
        }
        let mut value = 0u32;
        let mut shift = 0u32;
        while count > 0 {
            let chunk = count.min(24);
            let part = self.decode_bits(chunk);
            value |= part << shift;
            shift += chunk;
            count -= chunk;
        }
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
        self.b & mask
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
    pub fn decode_bits_reverse(&mut self, mut count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        count = count.min(32);
        let rev = &TABLES.reverse_byte;
        self.fill_buffer();
        let mut value = 0u32;
        while count > 8 {
            value = (value << 8) | u32::from(rev[(self.b & 0xff) as usize]);
            self.b >>= 8;
            count -= 8;
            self.bits -= 8;
            self.fill_buffer();
        }
        value = (value << count) | (u32::from(rev[(self.b & 0xff) as usize]) >> (8 - count));
        self.bits -= count;
        self.b >>= count;
        value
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
        while self.bits >= 8 {
            self.buf.push((self.b & 0xff) as u8);
            self.b >>= 8;
            self.bits -= 8;
        }
    }

    #[inline]
    pub fn encode_bit(&mut self, value: bool) {
        if self.bits >= 32 {
            self.buf.push((self.b & 0xff) as u8);
            self.b >>= 8;
            self.bits -= 8;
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

    pub fn encode_var_bits_slow(&mut self, mut value: u32) {
        let mut range = 0u32;
        while value > range {
            self.encode_bit(false);
            value -= range + 1;
            range = 2 * range + 1;
        }
        self.encode_bit(true);
        self.encode_bounded(range, value);
    }

    #[inline]
    pub fn encode_var_bits(&mut self, value: u32) {
        if value < 4096 {
            let tables = &*TABLES;
            self.flush_bytes();
            self.b |= u64::from(tables.vc_values[value as usize]) << self.bits;
            self.bits += u32::from(tables.vc_length[value as usize]);
        } else {
            self.encode_var_bits_slow(value);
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
    fn bits_reverse_round_trip() {
        let mut w = BitWriter::new();
        let cases = [(1, 1), (4, 0b1011), (8, 0xa5), (13, 0x1a5b), (20, 0xd_ef12)];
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
}

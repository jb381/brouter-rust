//! Statistical bit-level coding primitives matching `btools.codec.StatCoderContext`.

use std::ops::{Deref, DerefMut};

use brouter_util::{BitReader, BitWriter};

#[inline]
fn predictor_noisy_bits(predictor: i32) -> u32 {
    32 - (predictor.unsigned_abs() / 3).leading_zeros()
}

/// Bit reader extended with BRouter's noisy-number, noisy-diff, predicted-value,
/// and sorted-array decoders.
#[derive(Debug, Clone)]
pub struct StatBitReader<'a> {
    inner: BitReader<'a>,
}

impl<'a> Deref for StatBitReader<'a> {
    type Target = BitReader<'a>;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<'a> DerefMut for StatBitReader<'a> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl<'a> StatBitReader<'a> {
    #[inline]
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            inner: BitReader::new(data),
        }
    }

    #[inline]
    pub fn inner_mut(&mut self) -> &mut BitReader<'a> {
        &mut self.inner
    }

    /// Decodes an unsigned integer with `noisy_bits` least-significant noisy bits.
    #[inline]
    pub fn decode_noisy_number(&mut self, noisy_bits: u32) -> u32 {
        let nb = noisy_bits.min(31);
        let low = if nb > 0 {
            self.inner.decode_bits(nb)
        } else {
            0
        };
        low | (self.inner.decode_var_bits().wrapping_shl(nb))
    }

    /// Decodes a signed integer with `noisy_bits` least-significant noisy bits.
    #[inline]
    pub fn decode_noisy_diff(&mut self, noisy_bits: u32) -> i32 {
        if noisy_bits <= 16 {
            return self.inner.decode_noisy_diff_small(noisy_bits);
        }
        let nb = noisy_bits.min(31);
        let value = (self.inner.decode_bits(nb) as i32).wrapping_sub(1i32 << (nb - 1));
        let mut val2 = (self.inner.decode_var_bits().wrapping_shl(nb)) as i32;
        if val2 != 0 && self.inner.decode_bit() {
            val2 = val2.wrapping_neg();
        }
        value.wrapping_add(val2)
    }

    /// Decodes a signed integer predicted around `predictor`.
    #[inline]
    pub fn decode_predicted_value(&mut self, predictor: i32) -> i32 {
        let nb = predictor_noisy_bits(predictor);
        predictor.wrapping_add(self.decode_noisy_diff(nb))
    }

    /// Decodes a sorted array of unsigned integers whose MSB is at `next_bit_pos`
    /// (matches `StatCoderContext.decodeSortedArray`).
    pub fn decode_sorted_array(&mut self, out: &mut [u32], next_bit_pos: i32) {
        if out.is_empty() {
            return;
        }
        self.decode_sorted_array_rec(out, next_bit_pos, 0);
    }

    fn decode_sorted_array_rec(&mut self, slice: &mut [u32], next_bit_pos: i32, value: u32) {
        let subsize = slice.len();
        if subsize == 1 {
            let v = if next_bit_pos >= 0 {
                value | self.inner.decode_bits_reverse((next_bit_pos + 1) as u32)
            } else {
                value
            };
            slice[0] = v;
            return;
        }
        if subsize == 2 && next_bit_pos >= 0 {
            let size1 = self.inner.decode_bounded(2) as usize;
            if size1 == 1 {
                let bits = next_bit_pos as u32;
                let right_base = value | (1u32 << bits);
                if bits > 0 {
                    slice[0] = value | self.inner.decode_bits_reverse(bits);
                    slice[1] = right_base | self.inner.decode_bits_reverse(bits);
                } else {
                    slice[0] = value;
                    slice[1] = right_base;
                }
                return;
            }
            let next_val = if size1 == 0 {
                value | (1u32 << next_bit_pos)
            } else {
                value
            };
            self.decode_sorted_array_rec(slice, next_bit_pos - 1, next_val);
            return;
        }
        if next_bit_pos < 0 {
            slice.fill(value);
            return;
        }

        let size1 = self.inner.decode_bounded(subsize as u32) as usize;
        let (left, right) = slice.split_at_mut(size1);
        if !left.is_empty() {
            self.decode_sorted_array_rec(left, next_bit_pos - 1, value);
        }
        if !right.is_empty() {
            self.decode_sorted_array_rec(right, next_bit_pos - 1, value | (1u32 << next_bit_pos));
        }
    }
}

/// Bit writer extended with BRouter's noisy-number, noisy-diff, predicted-value,
/// and sorted-array encoders.
#[derive(Debug, Clone, Default)]
pub struct StatBitWriter {
    inner: BitWriter,
}

impl Deref for StatBitWriter {
    type Target = BitWriter;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for StatBitWriter {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl StatBitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            inner: BitWriter::with_capacity(bytes),
        }
    }

    #[inline]
    pub fn inner_mut(&mut self) -> &mut BitWriter {
        &mut self.inner
    }

    /// Encodes an unsigned integer with `noisy_bits` least-significant noisy bits.
    #[inline]
    pub fn encode_noisy_number(&mut self, mut value: u32, noisy_bits: u32) {
        let nb = noisy_bits.min(31);
        if nb > 0 {
            let mask = u32::MAX >> (32 - nb);
            self.inner.encode_bounded(mask, value & mask);
            value >>= nb;
        }
        self.inner.encode_var_bits(value);
    }

    /// Encodes a signed integer with `noisy_bits` least-significant noisy bits.
    #[inline]
    pub fn encode_noisy_diff(&mut self, mut value: i32, noisy_bits: u32) {
        let nb = noisy_bits.min(31);
        if nb > 0 {
            value = value.wrapping_add(1i32 << (nb - 1));
            let mask = u32::MAX >> (32 - nb);
            self.inner.encode_bounded(mask, (value as u32) & mask);
            value >>= nb; // arithmetic shift, matching Java `value >>= noisybits`
        }
        self.inner.encode_var_bits(value.unsigned_abs());
        if value != 0 {
            self.inner.encode_bit(value < 0);
        }
    }

    /// Encodes a signed integer predicted around `predictor`.
    #[inline]
    pub fn encode_predicted_value(&mut self, value: i32, predictor: i32) {
        let nb = predictor_noisy_bits(predictor);
        self.encode_noisy_diff(value.wrapping_sub(predictor), nb);
    }

    /// Encodes a sorted array of unsigned integers whose MSB mask is `next_bit`
    /// (e.g. `0x2000_0000` for 30-bit Morton IDs).
    pub fn encode_sorted_array(&mut self, values: &[u32], next_bit: u32) {
        if values.is_empty() {
            return;
        }
        self.encode_sorted_array_rec(values, next_bit);
    }

    fn encode_sorted_array_rec(&mut self, slice: &[u32], next_bit: u32) {
        if slice.len() == 1 {
            if next_bit != 0 {
                let count = 32 - next_bit.leading_zeros();
                self.inner.encode_bits_reverse(count, slice[0]);
            }
            return;
        }
        if next_bit == 0 {
            return;
        }

        let size1 = slice.partition_point(|&v| (v & next_bit) == 0);
        let (left, right) = slice.split_at(size1);

        self.inner.encode_bounded(slice.len() as u32, size1 as u32);
        let next = next_bit >> 1;
        if !left.is_empty() {
            self.encode_sorted_array_rec(left, next);
        }
        if !right.is_empty() {
            self.encode_sorted_array_rec(right, next);
        }
    }

    pub fn finish(self) -> Vec<u8> {
        self.inner.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noisy_number_and_diff_round_trip() {
        let mut w = StatBitWriter::new();
        for nb in 0..=10u32 {
            for &v in &[0u32, 1, 7, 15, 1023, 65535] {
                w.encode_noisy_number(v, nb);
            }
            for &v in &[-50_000i32, -17, -1, 0, 1, 17, 50_000] {
                w.encode_noisy_diff(v, nb);
            }
        }
        let data = w.finish();
        let mut r = StatBitReader::new(&data);
        for nb in 0..=10u32 {
            for &v in &[0u32, 1, 7, 15, 1023, 65535] {
                assert_eq!(r.decode_noisy_number(nb), v);
            }
            for &v in &[-50_000i32, -17, -1, 0, 1, 17, 50_000] {
                assert_eq!(r.decode_noisy_diff(nb), v);
            }
        }
    }

    #[test]
    fn predicted_value_round_trip() {
        let cases = [
            (0, 0),
            (10, 8),
            (-100, -90),
            (12_345, 10_000),
            (-5000, 5000),
        ];
        let mut w = StatBitWriter::new();
        for &(val, pred) in &cases {
            w.encode_predicted_value(val, pred);
        }
        let data = w.finish();
        let mut r = StatBitReader::new(&data);
        for &(val, pred) in &cases {
            assert_eq!(r.decode_predicted_value(pred), val);
        }
    }

    #[test]
    fn sorted_array_round_trip() {
        let input: Vec<u32> = vec![
            0, 1, 5, 5, 128, 1024, 99_999, 1_000_000, 0x1fff_fffe, 0x3fff_ffff,
        ];
        let mut w = StatBitWriter::new();
        w.encode_sorted_array(&input, 0x2000_0000);
        let data = w.finish();

        let mut out = vec![0u32; input.len()];
        let mut r = StatBitReader::new(&data);
        r.decode_sorted_array(&mut out, 29);
        assert_eq!(out, input);
    }

    #[test]
    fn noisy_methods_clamp_large_noisy_bits() {
        let mut w = StatBitWriter::new();
        w.encode_noisy_number(123, 32);
        w.encode_noisy_number(456, 64);
        w.encode_noisy_diff(-123, 32);
        w.encode_noisy_diff(456, 64);
        let data = w.finish();
        let mut r = StatBitReader::new(&data);
        assert_eq!(r.decode_noisy_number(32), 123);
        assert_eq!(r.decode_noisy_number(64), 456);
        assert_eq!(r.decode_noisy_diff(32), -123);
        assert_eq!(r.decode_noisy_diff(64), 456);
    }

    #[test]
    fn predictor_noisy_bits_matches_shift_reference() {
        let ref_fn = |predictor: i32| -> u32 {
            let mut p = predictor.unsigned_abs();
            let mut nb = 0u32;
            while p > 2 {
                nb += 1;
                p >>= 1;
            }
            nb
        };
        for p in -4096..=4096i32 {
            assert_eq!(predictor_noisy_bits(p), ref_fn(p), "p={p}");
        }
        for &p in &[i32::MIN, i32::MIN + 1, -1_000_000, 1_000_000, i32::MAX - 1, i32::MAX] {
            assert_eq!(predictor_noisy_bits(p), ref_fn(p), "p={p}");
        }
    }

    #[test]
    fn noisy_diff_fast_path_matches_general_across_widths_and_truncation() {
        let mut w = StatBitWriter::new();
        let mut cases = Vec::new();
        for nb in [0u32, 1, 2, 7, 8, 10, 15, 16, 17, 24, 31] {
            for &v in &[0i32, 1, -1, 15, -15, 255, -256, 65_535, -65_535, 1_000_000, -1_000_000] {
                w.encode_noisy_diff(v, nb);
                cases.push((nb, v, w.bit_position()));
            }
        }
        let data = w.finish();
        let mut r = StatBitReader::new(&data);
        for (nb, expected, expected_pos) in cases {
            assert_eq!(r.decode_noisy_diff(nb), expected, "nb={nb} expected={expected}");
            assert_eq!(r.bit_position(), expected_pos, "nb={nb} expected={expected} pos");
        }

        // Large z (z = 16, 20, 30) and truncated all-zero stream with nb = 0, 10, 16.
        for nb in [0u32, 10, 16] {
            let mut w = StatBitWriter::new();
            for &v in &[-(1i32 << 20), 1i32 << 20, 1i32 << 29, -(1i32 << 29)] {
                w.encode_noisy_diff(v, nb);
            }
            let buf = w.finish();
            let mut r = StatBitReader::new(&buf);
            for &v in &[-(1i32 << 20), 1i32 << 20, 1i32 << 29, -(1i32 << 29)] {
                assert_eq!(r.decode_noisy_diff(nb), v, "large z nb={nb} v={v}");
            }

            let mut rt = StatBitReader::new(&[]);
            assert_eq!(rt.decode_noisy_diff(nb), if nb > 0 { -(1i32 << (nb - 1)) } else { 0 });
            assert_eq!(rt.bit_position(), (nb + 31) as usize);
        }
    }

    #[test]
    fn noisy_diff_worst_case_consumes_nb_plus_62_bits() {
        for nb in 0..=30u32 {
            let mut w = StatBitWriter::new();
            w.encode_bits_lsb(nb, 0);
            // z = 30 is the longest var-bits code (2 * 30 + 1 = 61 bits), and its odd value
            // stays non-zero after shifting left by any nb <= 30, triggering the sign bit.
            w.encode_var_bits((1u32 << 30) - 1);
            w.encode_bit(true);
            let expected_bits = w.bit_position();
            assert_eq!(expected_bits, (nb + 62) as usize, "nb={nb}");
            let data = w.finish();

            let mut r = StatBitReader::new(&data);
            let _ = r.decode_noisy_diff(nb);
            assert_eq!(r.bit_position(), expected_bits, "nb={nb}");
        }
    }
}

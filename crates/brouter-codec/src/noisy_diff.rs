//! Adaptive noisy-bit diff coder matching `btools.codec.NoisyDiffCoder`.

use crate::error::{CodecError, Result};
use crate::stat_coder::{StatBitReader, StatBitWriter};

/// Decoder half of `NoisyDiffCoder`.
#[derive(Debug, Clone, Copy)]
pub struct NoisyDiffDecoder {
    noisy_bits: u32,
}

impl NoisyDiffDecoder {
    #[inline]
    pub fn from_reader(reader: &mut StatBitReader<'_>) -> Result<Self> {
        let noisy_bits = reader.decode_var_bits();
        if noisy_bits > 24 {
            return Err(CodecError::InvalidNoisyBits(noisy_bits));
        }
        Ok(Self { noisy_bits })
    }

    #[inline]
    pub fn decode_signed(&self, reader: &mut StatBitReader<'_>) -> i32 {
        reader.decode_noisy_diff(self.noisy_bits)
    }
}

/// 3-pass encoder half of `NoisyDiffCoder`.
#[derive(Debug, Clone, Default)]
pub struct NoisyDiffEncoder {
    tot: u32,
    freqs: [u32; 14],
    noisy_bits: u32,
    pass: u8,
}

impl NoisyDiffEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_pass(&mut self, writer: &mut StatBitWriter) {
        self.pass += 1;
        if self.pass == 3 {
            let mut nb = 0u32;
            if self.tot > 0 {
                let half = self.tot >> 1;
                let mut suffix = 0u32;
                for i in (0..14).rev() {
                    suffix += self.freqs[i];
                    if suffix >= half {
                        nb = (i + 1) as u32;
                        break;
                    }
                }
            }
            self.noisy_bits = nb;
            writer.encode_var_bits(nb);
        }
    }

    #[inline]
    pub fn encode_signed(&mut self, value: i32, writer: &mut StatBitWriter) {
        match self.pass {
            2 => self.count(value.unsigned_abs()),
            3 => writer.encode_noisy_diff(value, self.noisy_bits),
            _ => {}
        }
    }

    #[inline]
    fn count(&mut self, value: u32) {
        if value != 0 {
            let bucket = (31 - value.leading_zeros()).min(13) as usize;
            self.freqs[bucket] += 1;
        }
        self.tot += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_noisy_bits(values: &[i32]) -> u32 {
        let mut freqs = [0u32; 14];
        let mut tot = 0u32;
        for &v in values {
            let av = v.unsigned_abs();
            let mut bm = 1u32;
            for f in &mut freqs {
                if av < bm {
                    break;
                }
                *f += 1;
                bm <<= 1;
            }
            tot += 1;
        }
        let mut nb = 0u32;
        while nb < 14 && tot > 0 {
            if freqs[nb as usize] < (tot >> 1) {
                break;
            }
            nb += 1;
        }
        nb
    }

    #[test]
    fn suffix_sum_matches_reference_across_edge_cases() {
        let cases: &[&[i32]] = &[
            &[],
            &[0],
            &[1],
            &[i32::MIN],
            &[0, 0],
            &[0, 1],
            &[0, 5],
            &[0, 8191],
            &[0, 8192],
            &[0, 0, 0, 100],
            &[0, 0, 2, 100],
            &[-1, -2, -4, -8, -16, -32, -64, -128],
            &[0, 1, 2, 3, 4, 5, 7, 8, 15, 16, 4096, 8192, 100_000, i32::MAX, i32::MIN],
        ];
        for &vals in cases {
            let mut enc = NoisyDiffEncoder::new();
            let mut w = StatBitWriter::new();
            for pass in 1..=3 {
                w.clear();
                enc.begin_pass(&mut w);
                for &v in vals {
                    enc.encode_signed(v, &mut w);
                }
                if pass == 3 {
                    assert_eq!(enc.noisy_bits, reference_noisy_bits(vals), "vals={vals:?}");
                }
            }
        }
    }
}

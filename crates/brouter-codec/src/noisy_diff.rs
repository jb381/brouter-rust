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
    pub fn noisy_bits(&self) -> u32 {
        self.noisy_bits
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
            while nb < 14 && self.tot > 0 {
                if self.freqs[nb as usize] < (self.tot >> 1) {
                    break;
                }
                nb += 1;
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

    fn count(&mut self, value: u32) {
        let mut bm = 1u32;
        for f in &mut self.freqs {
            if value < bm {
                break;
            }
            *f += 1;
            bm <<= 1;
        }
        self.tot += 1;
    }
}

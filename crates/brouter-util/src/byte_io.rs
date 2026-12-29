//! Zero-copy `ByteReader<'a>`, owning `ByteWriter`, and `MixReader` matching `btools.util.*`.

use std::fmt;
use std::io::Read;

use crate::error::{Result, UtilError};

macro_rules! impl_be_readers {
    ($($name:ident -> $ty:ty),* $(,)?) => {
        $(
            #[inline]
            pub fn $name(&mut self) -> Result<$ty> {
                const N: usize = std::mem::size_of::<$ty>();
                let b: [u8; N] = self.take(N)?.try_into().unwrap();
                Ok(<$ty>::from_be_bytes(b))
            }
        )*
    };
}

macro_rules! impl_be_writers {
    ($($name:ident($ty:ty)),* $(,)?) => {
        $(
            #[inline]
            pub fn $name(&mut self, v: $ty) {
                self.buf.extend_from_slice(&v.to_be_bytes());
            }
        )*
    };
}

/// Zero-copy big-endian + varint reader matching `btools.util.ByteDataReader`.
#[derive(Debug, Clone)]
pub struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    #[inline]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    #[inline]
    pub const fn position(&self) -> usize {
        self.pos
    }

    #[inline]
    pub const fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    #[inline]
    pub const fn has_more_data(&self) -> bool {
        self.pos < self.data.len()
    }

    #[inline]
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(UtilError::UnexpectedEof {
                needed: n,
                remaining: self.remaining(),
            });
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    #[inline]
    pub fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    #[inline]
    pub fn read_bool(&mut self) -> Result<bool> {
        Ok(self.read_u8()? != 0)
    }

    impl_be_readers!(
        read_i16 -> i16,
        read_i32 -> i32,
        read_u32 -> u32,
        read_i64 -> i64,
        read_u64 -> u64,
    );

    #[inline]
    pub fn read_var_u32(&mut self) -> Result<u32> {
        let b0 = self.read_u8()?;
        if b0 < 0x80 {
            return Ok(u32::from(b0));
        }
        let b1 = self.read_u8()?;
        let v = u32::from(b0 & 0x7f) | (u32::from(b1 & 0x7f) << 7);
        if b1 < 0x80 {
            return Ok(v);
        }
        self.read_var_u32_slow(v)
    }

    #[cold]
    #[inline(never)]
    fn read_var_u32_slow(&mut self, mut v: u32) -> Result<u32> {
        for shift in [14u32, 21] {
            let b = self.read_u8()?;
            v |= u32::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return Ok(v);
            }
        }
        let b = self.read_u8()?;
        Ok(v | (u32::from(b & 0x0f) << 28))
    }

    /// Note: BRouter uses sign-magnitude `(v & 1) == 0 ? (v >> 1) : -(v >> 1)`.
    /// Using logical shift on `u32` supports the full `i32` range, with the
    /// otherwise-unused `-0` encoding (`1`) representing `i32::MIN`.
    #[inline]
    pub fn read_var_i32(&mut self) -> Result<i32> {
        let v = self.read_var_u32()?;
        let shifted = (v >> 1) as i32;
        Ok(if (v & 1) == 0 {
            shifted
        } else if shifted == 0 {
            i32::MIN
        } else {
            -shifted
        })
    }

    #[inline]
    pub fn read_var_bytes(&mut self) -> Result<Option<&'a [u8]>> {
        let len = self.read_var_u32()? as usize;
        if len == 0 {
            Ok(None)
        } else {
            Ok(Some(self.take(len)?))
        }
    }

    #[inline]
    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        self.take(len)
    }

    /// Reads a var-length size prefix and returns the end byte offset of that section.
    #[inline]
    pub fn get_end_pointer(&mut self) -> Result<usize> {
        let size = self.read_var_u32()? as usize;
        let end = self.pos.saturating_add(size);
        if end > self.data.len() {
            return Err(UtilError::UnexpectedEof {
                needed: size,
                remaining: self.remaining(),
            });
        }
        Ok(end)
    }

    #[inline]
    pub fn read_data_until(&mut self, end_pointer: usize) -> Result<Option<&'a [u8]>> {
        if end_pointer <= self.pos {
            return Ok(None);
        }
        let size = end_pointer - self.pos;
        Ok(Some(self.take(size)?))
    }
}

#[inline]
fn encode_var_u32(mut v: u32, out: &mut [u8; 5]) -> usize {
    let mut len = 0;
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        out[len] = if v == 0 { b } else { b | 0x80 };
        len += 1;
        if v == 0 {
            return len;
        }
    }
}

/// Owning big-endian + varint writer matching `btools.util.ByteDataWriter`.
#[derive(Debug, Clone, Default)]
pub struct ByteWriter {
    buf: Vec<u8>,
}

impl ByteWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[inline]
    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    impl_be_writers!(
        write_i16(i16),
        write_i32(i32),
        write_u32(u32),
        write_i64(i64),
        write_u64(u64),
    );

    #[inline]
    pub fn write_bytes(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn write_var_u32(&mut self, v: u32) {
        if v < 0x80 {
            self.buf.push(v as u8);
            return;
        }
        if v < 0x4000 {
            self.buf
                .extend_from_slice(&[(v as u8) | 0x80, (v >> 7) as u8]);
            return;
        }
        self.write_var_u32_slow(v);
    }

    #[cold]
    #[inline(never)]
    fn write_var_u32_slow(&mut self, mut v: u32) {
        while v >= 0x80 {
            self.buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    #[inline]
    pub fn write_var_i32(&mut self, v: i32) {
        let encoded = if v == i32::MIN {
            1
        } else if v < 0 {
            (v.unsigned_abs() << 1) | 1
        } else {
            (v as u32) << 1
        };
        self.write_var_u32(encoded);
    }

    #[inline]
    pub fn write_var_bytes(&mut self, data: Option<&[u8]>) {
        match data {
            None | Some([]) => self.write_var_u32(0),
            Some(slice) => {
                self.write_var_u32(slice.len() as u32);
                self.buf.extend_from_slice(slice);
            }
        }
    }

    #[inline]
    pub fn write_mode_and_desc(&mut self, is_reverse: bool, desc: Option<&[u8]>) {
        let len = desc.map_or(0, <[u8]>::len) as u32;
        let sizecode = (len << 1) | u32::from(is_reverse);
        self.write_var_u32(sizecode);
        if let Some(d) = desc {
            self.buf.extend_from_slice(d);
        }
    }

    /// Reserves a 1-byte size placeholder and returns its offset for `inject_size`.
    #[inline]
    pub fn write_size_placeholder(&mut self) -> usize {
        let offset = self.buf.len();
        self.buf.push(0);
        offset
    }

    /// Back-patches the varint byte length of everything written after `placeholder_offset`.
    pub fn inject_size(&mut self, placeholder_offset: usize) {
        let data_size = (self.buf.len() - placeholder_offset - 1) as u32;
        let mut prefix = [0u8; 5];
        let prefix_len = encode_var_u32(data_size, &mut prefix);
        if prefix_len == 1 {
            self.buf[placeholder_offset] = prefix[0];
        } else {
            let old_len = self.buf.len();
            self.buf.resize(old_len + prefix_len - 1, 0);
            self.buf
                .copy_within(placeholder_offset + 1..old_len, placeholder_offset + prefix_len);
            self.buf[placeholder_offset..placeholder_offset + prefix_len]
                .copy_from_slice(&prefix[..prefix_len]);
        }
    }
}

const MIX_READ_BUF_SIZE: usize = 4096;

/// Streaming run-length + diff bit-coded integer decoder matching `MixCoderDataInputStream`.
pub struct MixReader<R> {
    inner: R,
    buf: [u8; MIX_READ_BUF_SIZE],
    pos: usize,
    len: usize,
    last_value: i32,
    rep_count: u32,
    diff_shift: i32,
    bits: u32,
    b: u64,
}

impl<R> fmt::Debug for MixReader<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MixReader")
            .field("last_value", &self.last_value)
            .field("rep_count", &self.rep_count)
            .field("diff_shift", &self.diff_shift)
            .field("bits", &self.bits)
            .field("b", &self.b)
            .field("pos", &self.pos)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl<R: Read> MixReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: [0u8; MIX_READ_BUF_SIZE],
            pos: 0,
            len: 0,
            last_value: 0,
            rep_count: 0,
            diff_shift: 0,
            bits: 0,
            b: 0,
        }
    }

    #[inline]
    fn next_byte(&mut self) -> Result<u8> {
        if self.pos == self.len {
            self.pos = 0;
            self.len = 0;
            loop {
                match self.inner.read(&mut self.buf) {
                    Ok(0) => return Ok(0),
                    Ok(n) => {
                        self.len = n;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let byte = self.buf[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    #[inline]
    fn fill_bits(&mut self, n: u32) -> Result<()> {
        if self.bits < n {
            if self.bits <= 32
                && let Some(chunk) = self.buf[self.pos..self.len].first_chunk::<4>()
            {
                let word = u32::from_le_bytes(*chunk);
                self.b |= u64::from(word) << self.bits;
                self.pos += 4;
                self.bits += 32;
                if self.bits >= n {
                    return Ok(());
                }
            }
            self.fill_bits_slow(n)?;
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn fill_bits_slow(&mut self, n: u32) -> Result<()> {
        while self.bits < n {
            let byte = self.next_byte()?;
            self.b |= u64::from(byte) << self.bits;
            self.bits += 8;
        }
        Ok(())
    }

    #[inline]
    fn decode_bit(&mut self) -> Result<bool> {
        self.fill_bits(1)?;
        let v = (self.b & 1) != 0;
        self.b >>= 1;
        self.bits -= 1;
        Ok(v)
    }

    #[inline]
    fn decode_var_bits(&mut self) -> Result<u32> {
        self.fill_bits(31)?;
        let k = self.b.trailing_zeros();
        if k >= 31 {
            self.b >>= 31;
            self.bits -= 31;
            return Err(UtilError::VarintOverflow);
        }
        let range = (1u32 << k) - 1;
        let consumed = 2 * k + 1;
        if consumed <= self.bits {
            let payload = ((self.b >> (k + 1)) as u32) & range;
            self.b >>= consumed;
            self.bits -= consumed;
            return Ok(range + payload);
        }
        self.b >>= k + 1;
        self.bits -= k + 1;
        self.fill_bits(k)?;
        let payload = (self.b as u32) & range;
        self.b >>= k;
        self.bits -= k;
        Ok(range + payload)
    }

    pub fn read_mixed(&mut self) -> Result<i32> {
        if self.rep_count == 0 {
            let negative = self.decode_bit()?;
            let d = (self.decode_var_bits()? as i32).wrapping_add(self.diff_shift);
            self.rep_count = self.decode_var_bits()?.wrapping_add(1);
            self.last_value = if negative {
                self.last_value.wrapping_sub(d)
            } else {
                self.last_value.wrapping_add(d)
            };
            self.diff_shift = 1;
        }
        self.rep_count -= 1;
        Ok(self.last_value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn byte_reader_writer_round_trip() {
        let mut w = ByteWriter::new();
        w.write_i32(-123_456);
        w.write_i64(0x0123_4567_89ab_cdef);
        w.write_i16(-32000);
        w.write_bool(true);
        w.write_var_u32(0);
        w.write_var_u32(127);
        w.write_var_u32(128);
        w.write_var_u32(1_000_000);
        w.write_var_i32(-42);
        w.write_var_i32(42);
        w.write_var_bytes(Some(b"hello"));
        w.write_var_bytes(None);

        let ph = w.write_size_placeholder();
        w.write_bytes(&[0xaa; 300]);
        w.inject_size(ph);

        let data = w.into_vec();
        let mut r = ByteReader::new(&data);
        assert_eq!(r.read_i32().unwrap(), -123_456);
        assert_eq!(r.read_i64().unwrap(), 0x0123_4567_89ab_cdef);
        assert_eq!(r.read_i16().unwrap(), -32000);
        assert!(r.read_bool().unwrap());
        assert_eq!(r.read_var_u32().unwrap(), 0);
        assert_eq!(r.read_var_u32().unwrap(), 127);
        assert_eq!(r.read_var_u32().unwrap(), 128);
        assert_eq!(r.read_var_u32().unwrap(), 1_000_000);
        assert_eq!(r.read_var_i32().unwrap(), -42);
        assert_eq!(r.read_var_i32().unwrap(), 42);
        assert_eq!(r.read_var_bytes().unwrap(), Some(&b"hello"[..]));
        assert_eq!(r.read_var_bytes().unwrap(), None);

        let end = r.get_end_pointer().unwrap();
        let payload = r.read_data_until(end).unwrap().unwrap();
        assert_eq!(payload.len(), 300);
        assert!(payload.iter().all(|&b| b == 0xaa));
        assert!(!r.has_more_data());
    }

    #[test]
    fn mix_coder_decodes_runs_and_diffs() {
        let encoded = [0x70, 0x26, 0xe5, 0x23, 0x08, 0xe0, 0xd9];
        let seq = [10, 10, 10, 12, 12, 5, -3, -3, -3, -3, 100, 101];
        let mut r = MixReader::new(Cursor::new(&encoded));
        for &expected in &seq {
            assert_eq!(r.read_mixed().unwrap(), expected);
        }
    }

    #[test]
    fn mix_coder_handles_chunked_interrupted_and_overflow() {
        struct TrickleReader<'a> {
            data: &'a [u8],
            pos: usize,
            interrupt_next: bool,
        }
        impl Read for TrickleReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.interrupt_next = !self.interrupt_next;
                if self.interrupt_next {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "retry",
                    ));
                }
                if self.pos >= self.data.len() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.data[self.pos];
                self.pos += 1;
                Ok(1)
            }
        }

        let encoded = [0x70, 0x26, 0xe5, 0x23, 0x08, 0xe0, 0xd9];
        let seq = [10, 10, 10, 12, 12, 5, -3, -3, -3, -3, 100, 101];
        let mut r = MixReader::new(TrickleReader {
            data: &encoded,
            pos: 0,
            interrupt_next: false,
        });
        for &expected in &seq {
            assert_eq!(r.read_mixed().unwrap(), expected);
        }

        // All-zero input triggers VarintOverflow on 31 leading zeros
        let mut zero_reader = MixReader::new(Cursor::new(&[0u8; 8]));
        assert!(matches!(
            zero_reader.read_mixed(),
            Err(UtilError::VarintOverflow)
        ));
    }

    #[test]
    fn var_i32_round_trips_extremes() {
        let values = [
            i32::MIN,
            i32::MIN + 1,
            -1_073_741_825,
            -1_073_741_824,
            -1_073_741_823,
            -360_000_000,
            -1,
            0,
            1,
            360_000_000,
            1_073_741_823,
            1_073_741_824,
            i32::MAX - 1,
            i32::MAX,
        ];
        let mut w = ByteWriter::new();
        for &v in &values {
            w.write_var_i32(v);
        }
        let data = w.into_vec();
        let mut r = ByteReader::new(&data);
        for &expected in &values {
            assert_eq!(r.read_var_i32().unwrap(), expected);
        }
        assert!(!r.has_more_data());
    }
}

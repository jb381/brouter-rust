//! Zero-copy `ByteReader<'a>`, owning `ByteWriter`, and stream codecs
//! (`DiffReader`/`DiffWriter`, `MixReader`/`MixWriter`) matching `btools.util.*`.

use std::io::{Read, Write};

use crate::error::{Result, UtilError};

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
    pub const fn with_offset(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    #[inline]
    pub const fn position(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn set_position(&mut self, pos: usize) {
        self.pos = pos.min(self.data.len());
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
    pub fn as_slice(&self) -> &'a [u8] {
        self.data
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
    pub fn read_i8(&mut self) -> Result<i8> {
        Ok(self.read_u8()? as i8)
    }

    #[inline]
    pub fn read_bool(&mut self) -> Result<bool> {
        Ok(self.read_u8()? != 0)
    }

    #[inline]
    pub fn read_i16(&mut self) -> Result<i16> {
        let b = self.take(2)?;
        Ok(i16::from_be_bytes([b[0], b[1]]))
    }

    #[inline]
    pub fn read_u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    #[inline]
    pub fn read_i32(&mut self) -> Result<i32> {
        let b = self.take(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    pub fn read_u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    pub fn read_i64(&mut self) -> Result<i64> {
        let b = self.take(8)?;
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    pub fn read_u64(&mut self) -> Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    pub fn read_var_u32(&mut self) -> Result<u32> {
        let b = self.read_u8()?;
        let mut v = u32::from(b & 0x7f);
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        let b = self.read_u8()?;
        v |= u32::from(b & 0x7f) << 7;
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        let b = self.read_u8()?;
        v |= u32::from(b & 0x7f) << 14;
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        let b = self.read_u8()?;
        v |= u32::from(b & 0x7f) << 21;
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        let b = self.read_u8()?;
        v |= u32::from(b & 0x0f) << 28;
        Ok(v)
    }

    /// Note: BRouter uses sign-magnitude `(v & 1) == 0 ? (v >> 1) : -(v >> 1)` with Java's
    /// arithmetic shift on signed `i32`.
    #[inline]
    pub fn read_var_i32(&mut self) -> Result<i32> {
        let v = self.read_var_u32()? as i32;
        let shifted = v >> 1;
        Ok(if (v & 1) == 0 {
            shifted
        } else {
            shifted.wrapping_neg()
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

    #[inline]
    pub fn write_i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn write_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn write_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    #[inline]
    pub fn write_bytes(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    #[inline]
    pub fn write_var_u32(&mut self, mut v: u32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.buf.push(b);
                break;
            }
            self.buf.push(b | 0x80);
        }
    }

    #[inline]
    pub fn write_var_i32(&mut self, v: i32) {
        let encoded = if v < 0 {
            ((v.unsigned_abs()) << 1) | 1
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
        let mut prefix_len = 0usize;
        let mut v = data_size;
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                prefix[prefix_len] = b;
                prefix_len += 1;
                break;
            }
            prefix[prefix_len] = b | 0x80;
            prefix_len += 1;
        }
        if prefix_len == 1 {
            self.buf[placeholder_offset] = prefix[0];
        } else {
            let extra = prefix_len - 1;
            let old_len = self.buf.len();
            self.buf.resize(old_len + extra, 0);
            self.buf
                .copy_within(placeholder_offset + 1..old_len, placeholder_offset + prefix_len);
            self.buf[placeholder_offset..placeholder_offset + prefix_len]
                .copy_from_slice(&prefix[..prefix_len]);
        }
    }
}

/// Streaming var-length diff decoder matching `DiffCoderDataInputStream`.
#[derive(Debug)]
pub struct DiffReader<R> {
    inner: R,
    last_values: [i64; 10],
}

impl<R: Read> DiffReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            last_values: [0; 10],
        }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    pub fn inner_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        let mut b = [0u8; 1];
        self.inner.read_exact(&mut b)?;
        Ok(b[0])
    }

    pub fn read_unsigned(&mut self) -> Result<u64> {
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            if shift == 63 && b > 1 {
                return Err(UtilError::VarintOverflow);
            }
            v |= u64::from(b & 0x7f) << shift;
            if (b & 0x80) == 0 {
                return Ok(v);
            }
            shift += 7;
            if shift >= 64 {
                return Err(UtilError::VarintOverflow);
            }
        }
    }

    pub fn read_signed(&mut self) -> Result<i64> {
        let v = self.read_unsigned()? as i64;
        let shifted = v >> 1;
        Ok(if (v & 1) == 0 {
            shifted
        } else {
            shifted.wrapping_neg()
        })
    }

    pub fn read_diffed(&mut self, idx: usize) -> Result<i64> {
        let d = self.read_signed()?;
        let v = self.last_values[idx].wrapping_add(d);
        self.last_values[idx] = v;
        Ok(v)
    }
}

/// Streaming var-length diff encoder matching `DiffCoderDataOutputStream`.
#[derive(Debug)]
pub struct DiffWriter<W> {
    inner: W,
    last_values: [i64; 10],
}

impl<W: Write> DiffWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            last_values: [0; 10],
        }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    pub fn inner_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    pub fn write_unsigned(&mut self, mut v: u64) -> Result<()> {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            self.inner.write_all(&[b])?;
            if v == 0 {
                return Ok(());
            }
        }
    }

    pub fn write_signed(&mut self, v: i64) -> Result<()> {
        let encoded = if v < 0 {
            ((v.unsigned_abs()) << 1) | 1
        } else {
            (v as u64) << 1
        };
        self.write_unsigned(encoded)
    }

    pub fn write_diffed(&mut self, v: i64, idx: usize) -> Result<()> {
        let d = v.wrapping_sub(self.last_values[idx]);
        self.write_signed(d)?;
        self.last_values[idx] = v;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()?;
        Ok(())
    }
}

/// Streaming run-length + diff bit-coded integer decoder matching `MixCoderDataInputStream`.
#[derive(Debug)]
pub struct MixReader<R> {
    inner: R,
    last_value: i32,
    rep_count: u32,
    diff_shift: i32,
    bits: u32,
    b: u32,
}

impl<R: Read> MixReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            last_value: 0,
            rep_count: 0,
            diff_shift: 0,
            bits: 0,
            b: 0,
        }
    }

    fn fill_buffer(&mut self) -> Result<()> {
        let mut buf = [0u8; 1];
        while self.bits < 24 {
            match self.inner.read(&mut buf)? {
                0 => {}
                _ => {
                    self.b |= u32::from(buf[0]) << self.bits;
                }
            }
            self.bits += 8;
        }
        Ok(())
    }

    fn decode_bit(&mut self) -> Result<bool> {
        self.fill_buffer()?;
        let v = (self.b & 1) != 0;
        self.b >>= 1;
        self.bits -= 1;
        Ok(v)
    }

    fn decode_bounded(&mut self, max: u32) -> Result<u32> {
        let mut value = 0u32;
        let mut im = 1u32;
        while (value | im) <= max {
            if self.decode_bit()? {
                value |= im;
            }
            match im.checked_shl(1) {
                Some(next) if next != 0 => im = next,
                _ => break,
            }
        }
        Ok(value)
    }

    fn decode_var_bits(&mut self) -> Result<u32> {
        let mut range = 0u32;
        for _ in 0..31 {
            if self.decode_bit()? {
                return Ok(range.wrapping_add(self.decode_bounded(range)?));
            }
            range = range.wrapping_mul(2).wrapping_add(1);
        }
        Err(UtilError::VarintOverflow)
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

/// Streaming run-length + diff bit-coded integer encoder matching `MixCoderDataOutputStream`.
#[derive(Debug)]
pub struct MixWriter<W> {
    inner: W,
    last_value: i32,
    last_last_value: i32,
    rep_count: u32,
    diff_shift: i32,
    bm: u16,
    b: u8,
}

impl<W: Write> MixWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            last_value: 0,
            last_last_value: 0,
            rep_count: 0,
            diff_shift: 0,
            bm: 1,
            b: 0,
        }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    fn encode_bit(&mut self, value: bool) -> Result<()> {
        if self.bm == 0x100 {
            self.inner.write_all(&[self.b])?;
            self.bm = 1;
            self.b = 0;
        }
        if value {
            self.b |= self.bm as u8;
        }
        self.bm <<= 1;
        Ok(())
    }

    fn encode_bounded(&mut self, mut max: u32, value: u32) -> Result<()> {
        let mut im = 1u32;
        while im <= max {
            if self.bm == 0x100 {
                self.inner.write_all(&[self.b])?;
                self.bm = 1;
                self.b = 0;
            }
            if (value & im) != 0 {
                self.b |= self.bm as u8;
                max -= im;
            }
            self.bm <<= 1;
            match im.checked_shl(1) {
                Some(next) if next != 0 => im = next,
                _ => break,
            }
        }
        Ok(())
    }

    fn encode_var_bits(&mut self, mut value: u32) -> Result<()> {
        let mut range = 0u32;
        while value > range {
            self.encode_bit(false)?;
            value -= range + 1;
            range = 2 * range + 1;
        }
        self.encode_bit(true)?;
        self.encode_bounded(range, value)
    }

    pub fn write_mixed(&mut self, v: i32) -> Result<()> {
        if v != self.last_value && self.rep_count > 0 {
            let d = self.last_value.wrapping_sub(self.last_last_value);
            self.last_last_value = self.last_value;

            let negative = d < 0;
            self.encode_bit(negative)?;
            let mag = d.unsigned_abs();
            self.encode_var_bits(mag.wrapping_sub(self.diff_shift as u32))?;
            self.encode_var_bits(self.rep_count - 1)?;

            self.diff_shift = 1;
            self.rep_count = 0;
        }
        self.last_value = v;
        self.rep_count += 1;
        Ok(())
    }

    /// Finalizes the stream, flushing any pending run and partial byte, and returns the writer.
    pub fn finish(mut self) -> Result<W> {
        let v = self.last_value;
        self.write_mixed(v.wrapping_add(1))?;
        self.last_value = v;
        self.rep_count = 0;
        if self.bm > 1 {
            self.inner.write_all(&[self.b])?;
            self.bm = 1;
            self.b = 0;
        }
        self.inner.flush()?;
        Ok(self.inner)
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
    fn diff_coder_round_trip() {
        let mut buf = Vec::new();
        let vals = [100i64, 105, 102, 5000, -10, -10, 0, 1_000_000_000];
        {
            let mut w = DiffWriter::new(&mut buf);
            for &v in &vals {
                w.write_diffed(v, 0).unwrap();
            }
            w.flush().unwrap();
        }
        let mut r = DiffReader::new(Cursor::new(&buf));
        for &expected in &vals {
            assert_eq!(r.read_diffed(0).unwrap(), expected);
        }
    }

    #[test]
    fn mix_coder_round_trip() {
        let mut buf = Vec::new();
        let seq = [10, 10, 10, 12, 12, 5, -3, -3, -3, -3, 100, 101];
        {
            let mut w = MixWriter::new(&mut buf);
            for &v in &seq {
                w.write_mixed(v).unwrap();
            }
            w.finish().unwrap();
        }
        let mut r = MixReader::new(Cursor::new(&buf));
        for &expected in &seq {
            assert_eq!(r.read_mixed().unwrap(), expected);
        }
    }
}

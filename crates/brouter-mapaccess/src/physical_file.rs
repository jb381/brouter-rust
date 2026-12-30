//! `.rd5` 5°×5° container parser & integrity verifier matching `btools.mapaccess.PhysicalFile`.

use std::sync::Arc;

use brouter_util::{ByteReader, crc32, crc32_update};

use crate::error::{MapAccessError, Result};
use crate::osm_file::OsmFile;
use crate::source::SegmentReader;

/// Parsed top-level metadata for a 5°×5° `.rd5` segment container.
#[derive(Debug)]
pub struct PhysicalFile {
    pub reader: Arc<dyn SegmentReader>,
    pub file_index: [u64; 25],
    pub file_header_crcs: Option<[i32; 25]>,
    pub creation_time: i64,
    pub divisor: i32,
    pub elevation_type: u8,
    pub lookup_version: i16,
    pub lookup_minor_version: i16,
}

impl PhysicalFile {
    /// Opens a `.rd5` reader, validates its 200-byte index header, lookup version,
    /// and trailing CRC32 / format metadata.
    pub fn open(reader: Arc<dyn SegmentReader>, expected_lookup_version: Option<i16>) -> Result<Self> {
        let mut header = [0u8; 200];
        reader.read_exact_at(0, &mut header)?;
        let file_index_crc = crc32(&header);

        let mut dis = ByteReader::new(&header);
        let mut file_index = [0u64; 25];
        let mut lookup_version = -1i16;
        let mut lookup_minor_version = 0i16;

        let len = reader.len();
        let mut prev_offset = 200u64;
        for (i, slot) in file_index.iter_mut().enumerate() {
            let lv = dis.read_u64()?;
            let read_version = (lv >> 48) as i16;
            if i == 0 {
                lookup_version = read_version;
                if let Some(expected) = expected_lookup_version
                    && expected != -1 && read_version != expected {
                        return Err(MapAccessError::LookupVersionMismatch {
                            file: reader.name().to_owned(),
                            expected,
                            found: read_version,
                        });
                    }
            } else if i == 1 {
                lookup_minor_version = read_version;
            }
            let offset = lv & 0x0000_ffff_ffff_ffff;
            if offset < prev_offset || offset > len {
                return Err(MapAccessError::CorruptFile {
                    file: reader.name().to_owned(),
                    detail: format!(
                        "non-monotonic or out-of-bounds top index at {i}: {offset} (prev={prev_offset}, len={len})"
                    ),
                });
            }
            prev_offset = offset;
            *slot = offset;
        }

        let pos = file_index[24];
        let base_extra_len: u64 = 8 + 26 * 4;

        if len == pos {
            return Ok(Self {
                reader,
                file_index,
                file_header_crcs: None,
                creation_time: 0,
                divisor: 80,
                elevation_type: 3,
                lookup_version,
                lookup_minor_version,
            });
        }

        let extra_len = if len.saturating_sub(pos) > base_extra_len {
            base_extra_len + 1
        } else {
            base_extra_len
        };

        if len < pos.saturating_add(extra_len) {
            return Err(MapAccessError::CorruptFile {
                file: reader.name().to_owned(),
                detail: format!(
                    "file size {len} too short, expected at least {}",
                    pos.saturating_add(extra_len)
                ),
            });
        }

        let mut trailer = vec![0u8; extra_len as usize];
        reader.read_exact_at(pos, &mut trailer)?;
        let mut tdis = ByteReader::new(&trailer);
        let creation_time = tdis.read_i64()?;
        let crc_data = tdis.read_i32()?;

        let divisor = if crc_data == file_index_crc {
            80
        } else if (crc_data ^ 2) == file_index_crc {
            32
        } else {
            return Err(MapAccessError::Checksum {
                file: reader.name().to_owned(),
                detail: "top index checksum error".into(),
            });
        };

        let mut header_crcs = [0i32; 25];
        for slot in &mut header_crcs {
            *slot = tdis.read_i32()?;
        }

        let elevation_type = if tdis.has_more_data() {
            tdis.read_u8()?
        } else {
            3
        };

        Ok(Self {
            reader,
            file_index,
            file_header_crcs: Some(header_crcs),
            creation_time,
            divisor,
            elevation_type,
            lookup_version,
            lookup_minor_version,
        })
    }

    /// Verifies the integrity of every 1°×1° sub-file and every micro-cache CRC inside this `.rd5`,
    /// fully decoding every micro-cache payload (deep check).
    pub fn check_integrity(&self) -> Result<usize> {
        let div = self.divisor;
        let mut total_nodes = 0usize;
        for lon_deg in 0..5 {
            for lat_deg in 0..5 {
                let osmf = OsmFile::open(self, lon_deg, lat_deg)?;
                if osmf.has_data() {
                    for lon_idx in 0..div {
                        for lat_idx in 0..div {
                            let mc = osmf.decode_micro_cache(
                                lon_deg * div + lon_idx,
                                lat_deg * div + lat_idx,
                                None,
                                None,
                            )?;
                            total_nodes += mc.len();
                        }
                    }
                }
            }
        }
        Ok(total_nodes)
    }

    /// Verifies all CRC32 checksums and index bounds without decoding micro-cache payloads.
    ///
    /// Reads the container sequentially in large chunks and checks every non-empty micro-cache
    /// block's CRC32 trailer, accepting trailerless legacy containers just like
    /// [`Self::check_integrity`]. Does not catch a block whose CRC32 trailer is valid but whose
    /// encoded payload is malformed; use [`Self::check_integrity`] (`--deep`) for that.
    pub fn check_integrity_fast(&self) -> Result<()> {
        let file = self.reader.name().to_owned();
        let mut stream = ChunkedReader::new(self.reader.as_ref(), 200);
        for tile_index in 0..25usize {
            let lon_deg = (tile_index / 5) as i32;
            let lat_deg = (tile_index % 5) as i32;
            let osmf = OsmFile::open(self, lon_deg, lat_deg)?;
            if !osmf.has_data() {
                continue;
            }
            let tile_offset = osmf.file_offset;
            let tile_end = self.file_index[tile_index];
            let index_size = (osmf.pos_idx.len() * 4) as u64;
            // The sub-index was already validated by `OsmFile::open`.
            stream.skip_to(tile_offset + index_size);
            let mut prev_pos = index_size;
            for &end_u32 in &osmf.pos_idx {
                let end_pos = u64::from(end_u32);
                let block_len = end_pos - prev_pos;
                prev_pos = end_pos;
                if block_len == 0 {
                    continue;
                }
                if block_len < 4 {
                    return Err(MapAccessError::CorruptFile {
                        file: file.clone(),
                        detail: "micro-cache block shorter than 4-byte CRC".into(),
                    });
                }
                let crc_data = stream.crc_bytes(block_len - 4)?;
                let mut tail = [0u8; 4];
                stream.read_exact(&mut tail)?;
                let crc_footer = i32::from_be_bytes(tail);
                if crc_data == crc_footer {
                    return Err(MapAccessError::UnsupportedFormat(file.clone()));
                }
                if (crc_data ^ 2) != crc_footer {
                    return Err(MapAccessError::Checksum {
                        file: file.clone(),
                        detail: "micro-cache CRC mismatch".into(),
                    });
                }
            }
            // Bytes between the last micro-cache and the next tile offset were never read by
            // the decode path either; skip them without checking.
            stream.skip_to(tile_end);
        }
        Ok(())
    }
}

const CHECK_CHUNK_BYTES: usize = 256 * 1024;

/// Sequential buffered reader over a `SegmentReader` for large-chunk CRC verification.
struct ChunkedReader<'a> {
    reader: &'a dyn SegmentReader,
    buf: Vec<u8>,
    buf_start: u64,
    buf_fill: usize,
    pos: u64,
}

impl<'a> ChunkedReader<'a> {
    fn new(reader: &'a dyn SegmentReader, start: u64) -> Self {
        Self {
            reader,
            buf: vec![0u8; CHECK_CHUNK_BYTES],
            buf_start: start,
            buf_fill: 0,
            pos: start,
        }
    }

    fn ensure(&mut self) -> Result<()> {
        if self.pos < self.buf_start || self.pos >= self.buf_start + self.buf_fill as u64 {
            self.buf_start = self.pos;
            let to_read = self
                .reader
                .len()
                .saturating_sub(self.pos)
                .min(self.buf.len() as u64) as usize;
            if to_read == 0 {
                return Err(MapAccessError::CorruptFile {
                    file: self.reader.name().to_owned(),
                    detail: format!("unexpected EOF at offset {}", self.pos),
                });
            }
            self.reader
                .read_exact_at(self.pos, &mut self.buf[..to_read])?;
            self.buf_fill = to_read;
        }
        Ok(())
    }

    fn skip_to(&mut self, target: u64) {
        self.pos = target;
    }

    fn crc_bytes(&mut self, mut len: u64) -> Result<i32> {
        let mut crc = 0xffff_ffffu32;
        while len > 0 {
            self.ensure()?;
            let idx = (self.pos - self.buf_start) as usize;
            let avail = self.buf_fill - idx;
            let take = len.min(avail as u64) as usize;
            crc = crc32_update(crc, &self.buf[idx..idx + take]);
            self.pos += take as u64;
            len -= take as u64;
        }
        Ok(crc as i32)
    }

    fn read_exact(&mut self, mut out: &mut [u8]) -> Result<()> {
        while !out.is_empty() {
            self.ensure()?;
            let idx = (self.pos - self.buf_start) as usize;
            let take = out.len().min(self.buf_fill - idx);
            out[..take].copy_from_slice(&self.buf[idx..idx + take]);
            self.pos += take as u64;
            out = &mut out[take..];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rd5_diff::write_rd5_container_with_minor;
    use crate::source::MemorySegmentReader;
    use brouter_codec::MicroCache;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn encode_empty(sub_idx: usize, divisor: i32) -> Vec<u8> {
        let d = divisor;
        MicroCache::empty((sub_idx as i32) % d, (sub_idx as i32) / d, d)
            .encode()
            .unwrap()
    }

    fn build_rd5(blocks: &[usize]) -> Vec<u8> {
        let mut subs = vec![None; 1024];
        for &sub in blocks {
            subs[sub] = Some(encode_empty(sub, 32));
        }
        let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        tiles[0] = Some(subs);
        write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &tiles)
    }

    fn open(bytes: Vec<u8>) -> Result<PhysicalFile> {
        let reader: Arc<dyn SegmentReader> = Arc::new(MemorySegmentReader::new("test.rd5", bytes));
        PhysicalFile::open(reader, None)
    }

    fn top_index(bytes: &[u8]) -> [u64; 25] {
        std::array::from_fn(|i| {
            let lv = u64::from_be_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
            lv & 0x0000_ffff_ffff_ffff
        })
    }

    fn tile_ranges(bytes: &[u8], divisor: usize) -> Vec<(usize, usize)> {
        let idx = top_index(bytes);
        let mut ranges = Vec::new();
        let mut tile_start = 200usize;
        for &tile_end in &idx {
            let tile_end = tile_end as usize;
            if tile_end != tile_start {
                let index_size = divisor * divisor * 4;
                let mut prev = index_size;
                for i in 0..divisor * divisor {
                    let off = tile_start + i * 4;
                    let p = u32::from_be_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
                    if p > prev {
                        ranges.push((tile_start + prev, tile_start + p));
                    }
                    prev = p;
                }
            }
            tile_start = tile_end;
        }
        ranges
    }

    fn build_legacy_divisor80(block_payload: &[u8], corrupt_trailer: bool) -> Vec<u8> {
        const INDEX_SIZE: usize = 6400 * 4;
        let mut block = block_payload.to_vec();
        let mut crc = crc32(block_payload) ^ 2;
        if corrupt_trailer {
            crc ^= 0xff;
        }
        block.extend_from_slice(&crc.to_be_bytes());
        let tile_end = 200 + INDEX_SIZE + block.len();
        let mut out = vec![0u8; tile_end];
        for slot in 0..25usize {
            let version = 11u64 << 48;
            let value = version | tile_end as u64;
            out[slot * 8..slot * 8 + 8].copy_from_slice(&value.to_be_bytes());
        }
        let p = (INDEX_SIZE + block.len()) as u32;
        for i in 0..6400usize {
            let off = 200 + i * 4;
            out[off..off + 4].copy_from_slice(&p.to_be_bytes());
        }
        out[200 + INDEX_SIZE..].copy_from_slice(&block);
        out
    }

    #[test]
    fn fast_and_deep_accept_valid_tile() {
        let bytes = build_rd5(&[0, 500, 1023]);
        let pf = open(bytes.clone()).unwrap();
        pf.check_integrity_fast().unwrap();
        let pf = open(bytes).unwrap();
        pf.check_integrity().unwrap();
    }

    #[test]
    fn fast_detects_header_subindex_and_microtile_damage() {
        let bytes = build_rd5(&[0, 500, 1023]);
        let ranges = tile_ranges(&bytes, 32);
        assert_eq!(ranges.len(), 3);
        let trailer_start = top_index(&bytes)[24] as usize;
        assert_eq!(trailer_start + 113, bytes.len());

        let damages = [
            ("top header", 0usize),
            ("subindex", 200 + 4),
            ("first microtile payload", ranges[0].0),
            ("middle microtile payload", ranges[1].0),
            ("last microtile payload", ranges[2].0),
            ("last microtile trailer", ranges[2].1 - 1),
            ("file trailer", trailer_start + 10),
        ];
        for (label, offset) in damages {
            let mut bad = bytes.clone();
            bad[offset] ^= 0xff;
            let fast_err = open(bad.clone())
                .and_then(|pf| pf.check_integrity_fast())
                .expect_err(label);
            let deep_err = open(bad)
                .and_then(|pf| pf.check_integrity().map(|_| ()))
                .expect_err(label);
            assert!(
                matches!(
                    fast_err,
                    MapAccessError::Checksum { .. } | MapAccessError::CorruptFile { .. }
                ),
                "{label}: fast error {fast_err:?}"
            );
            assert!(
                matches!(
                    deep_err,
                    MapAccessError::Checksum { .. } | MapAccessError::CorruptFile { .. }
                ),
                "{label}: deep error {deep_err:?}"
            );
        }
    }

    #[test]
    fn fast_detects_truncation_and_empty_files() {
        let bytes = build_rd5(&[0]);
        let trailer_start = top_index(&bytes)[24] as usize;
        for len in [
            0usize,
            10,
            100,
            199,
            300,
            bytes.len() / 2,
            trailer_start + 50,
            bytes.len() - 2,
        ] {
            let bad = bytes[..len].to_vec();
            assert!(
                open(bad.clone())
                    .and_then(|pf| pf.check_integrity_fast())
                    .is_err(),
                "fast accepted truncation at {len}"
            );
            assert!(
                open(bad)
                    .and_then(|pf| pf.check_integrity().map(|_| ()))
                    .is_err(),
                "deep accepted truncation at {len}"
            );
        }
        // Dropping only the optional elevation byte leaves a valid 112-byte trailer.
        let mut without_elevation = bytes.clone();
        without_elevation.truncate(bytes.len() - 1);
        open(without_elevation.clone())
            .unwrap()
            .check_integrity_fast()
            .unwrap();
        open(without_elevation).unwrap().check_integrity().unwrap();
    }

    #[test]
    fn fast_accepts_appended_bytes_like_current_check() {
        let mut bytes = build_rd5(&[0]);
        bytes.extend_from_slice(b"trailing garbage");
        open(bytes.clone()).unwrap().check_integrity_fast().unwrap();
        open(bytes).unwrap().check_integrity().unwrap();
    }

    #[test]
    fn fast_accepts_and_validates_trailerless_legacy_container() {
        let valid = build_legacy_divisor80(&encode_empty(0, 80), false);
        let pf = open(valid.clone()).unwrap();
        assert_eq!(pf.divisor, 80);
        assert!(pf.file_header_crcs.is_none());
        pf.check_integrity_fast().unwrap();
        let pf = open(valid.clone()).unwrap();
        pf.check_integrity().unwrap();

        let damaged = build_legacy_divisor80(&encode_empty(0, 80), true);
        let err = open(damaged).unwrap().check_integrity_fast().unwrap_err();
        assert!(matches!(err, MapAccessError::Checksum { .. }), "{err:?}");

        // Out-of-range sub-index offset is rejected in a legacy container (no index CRC).
        let mut bad_offset = valid.clone();
        let off = 200 + 4;
        bad_offset[off..off + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        let err = open(bad_offset)
            .unwrap()
            .check_integrity_fast()
            .unwrap_err();
        assert!(matches!(err, MapAccessError::CorruptFile { .. }), "{err:?}");
    }

    #[test]
    fn fast_accepts_crc_valid_malformed_payload_that_deep_rejects() {
        let mut subs = vec![None; 1024];
        subs[0] = Some(vec![0u8]);
        let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        tiles[0] = Some(subs);
        let bytes = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &tiles);

        open(bytes.clone()).unwrap().check_integrity_fast().unwrap();
        assert!(open(bytes).unwrap().check_integrity().is_err());
    }

    #[test]
    fn fast_rejects_unsupported_unxored_microtile_crc_like_current_check() {
        let blocks = [0usize];
        let bytes = build_rd5(&blocks);
        let ranges = tile_ranges(&bytes, 32);
        let (start, end) = ranges[0];
        let payload = &bytes[start..end - 4];
        let unxored = crc32(payload);
        let mut bad = bytes.clone();
        bad[end - 4..end].copy_from_slice(&unxored.to_be_bytes());
        let fast_err = open(bad.clone())
            .and_then(|pf| pf.check_integrity_fast())
            .unwrap_err();
        let deep_err = open(bad)
            .and_then(|pf| pf.check_integrity().map(|_| ()))
            .unwrap_err();
        assert!(matches!(fast_err, MapAccessError::UnsupportedFormat(_)));
        assert!(matches!(deep_err, MapAccessError::UnsupportedFormat(_)));
    }

    #[test]
    fn fast_reads_large_sequential_chunks_instead_of_per_microtile() {
        #[derive(Debug)]
        struct CountingReader {
            inner: MemorySegmentReader,
            reads: AtomicUsize,
        }
        impl SegmentReader for CountingReader {
            fn name(&self) -> &str {
                self.inner.name()
            }
            fn len(&self) -> u64 {
                self.inner.len()
            }
            fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                self.inner.read_exact_at(offset, buf)
            }
        }

        // 100 arbitrary blocks of 4 KiB (~400 KiB payload) cross the 256 KiB read buffer.
        let payloads: Vec<Vec<u8>> = (0..100usize)
            .map(|i| {
                let mut p = vec![0u8; 4096];
                for (j, b) in p.iter_mut().enumerate() {
                    *b = ((i * 131 + j * 17) & 0xff) as u8;
                }
                p
            })
            .collect();
        let mut subs: Vec<Option<Vec<u8>>> = vec![None; 1024];
        for (i, p) in payloads.iter().enumerate() {
            subs[i] = Some(p.clone());
        }
        let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        tiles[0] = Some(subs);
        let bytes = write_rd5_container_with_minor(11, 0, 1_700_000_000, 3, &tiles);

        let reader = Arc::new(CountingReader {
            inner: MemorySegmentReader::new("many.rd5", bytes),
            reads: AtomicUsize::new(0),
        });
        let pf = PhysicalFile::open(Arc::clone(&reader) as Arc<dyn SegmentReader>, None).unwrap();
        let before = reader.reads.load(Ordering::Relaxed);
        pf.check_integrity_fast().unwrap();
        let check_reads = reader.reads.load(Ordering::Relaxed) - before;
        assert!(
            check_reads <= 10,
            "expected few large reads for 100 micro-tiles, got {check_reads}"
        );
    }
}

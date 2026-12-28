//! `.rd5` / `.df5` delta computation & patching matching `btools.mapaccess.Rd5DiffTool`.

use std::sync::Arc;

use brouter_codec::MicroCache;
use brouter_util::{ByteWriter, crc32};

use crate::error::Result;
use crate::osm_file::OsmFile;
use crate::physical_file::PhysicalFile;
use crate::source::SegmentReader;

/// Writes a full `.rd5` container (25 × 1°×1° sub-tiles, each 32×32 micro-caches)
/// with lookup version header, CRC32s, creation timestamp, and elevation type.
pub fn write_rd5_container(
    lookup_version: i16,
    creation_time: i64,
    elevation_type: u8,
    tiles: &[Option<Vec<Option<Vec<u8>>>>; 25],
) -> Vec<u8> {
    write_rd5_container_with_minor(lookup_version, 0, creation_time, elevation_type, tiles)
}

/// Writes a full `.rd5` container with both `lookup_version` and `lookup_minor_version`
/// (matching Java `WayLinker.compileFileIndex`, where slot 1 encodes `lookup_minor_version`).
///
/// Precomputes exact offsets in pass 1 so the entire container is written into a single
/// exact-sized allocation in pass 2.
pub fn write_rd5_container_with_minor(
    lookup_version: i16,
    lookup_minor_version: i16,
    creation_time: i64,
    elevation_type: u8,
    tiles: &[Option<Vec<Option<Vec<u8>>>>; 25],
) -> Vec<u8> {
    const NCACHES: usize = 32 * 32; // 1024
    const SUB_INDEX_BYTES: usize = NCACHES * 4; // 4096
    const HEADER_BYTES: usize = 200;
    const TRAILER_BYTES: usize = 8 + 4 + 25 * 4 + 1; // 113

    let mut file_index = [0u64; 25];
    let mut body_len = 0usize;

    for tile_idx in 0..25 {
        if let Some(sub_tiles) = &tiles[tile_idx] {
            body_len += SUB_INDEX_BYTES;
            for sub_idx in 0..NCACHES {
                if let Some(Some(encoded)) = sub_tiles.get(sub_idx)
                    && !encoded.is_empty()
                {
                    body_len += encoded.len() + 4;
                }
            }
        }
        file_index[tile_idx] = (HEADER_BYTES + body_len) as u64;
    }

    let total_len = HEADER_BYTES + body_len + TRAILER_BYTES;
    let mut out = ByteWriter::with_capacity(total_len);

    let major_bits = ((lookup_version as u16) as u64) << 48;
    let minor_bits = ((lookup_minor_version as u16) as u64) << 48;
    for (slot, &idx_val) in file_index.iter().enumerate() {
        let version_bits = if slot == 1 { minor_bits } else { major_bits };
        out.write_u64(version_bits | (idx_val & 0x0000_ffff_ffff_ffff));
    }
    debug_assert_eq!(out.len(), HEADER_BYTES);
    let top_crc = crc32(out.as_slice()) ^ 2;

    let mut header_crcs = [0i32; 25];
    for tile_idx in 0..25 {
        let Some(sub_tiles) = &tiles[tile_idx] else {
            continue;
        };
        let sub_index_start = out.len();
        let mut offset = SUB_INDEX_BYTES as u32;
        for sub_idx in 0..NCACHES {
            if let Some(Some(encoded)) = sub_tiles.get(sub_idx)
                && !encoded.is_empty()
            {
                offset += encoded.len() as u32 + 4;
            }
            out.write_u32(offset);
        }
        header_crcs[tile_idx] =
            crc32(&out.as_slice()[sub_index_start..sub_index_start + SUB_INDEX_BYTES]);

        for sub_idx in 0..NCACHES {
            if let Some(Some(encoded)) = sub_tiles.get(sub_idx)
                && !encoded.is_empty()
            {
                let c = crc32(encoded) ^ 2;
                out.write_bytes(encoded);
                out.write_i32(c);
            }
        }
    }
    debug_assert_eq!(out.len(), HEADER_BYTES + body_len);

    // Trailer: creation_time (8) + top_crc (4) + 25 * header_crcs (100) + elevation_type (1)
    out.write_i64(creation_time);
    out.write_i32(top_crc);
    for &c in &header_crcs {
        out.write_i32(c);
    }
    out.write_u8(elevation_type);
    debug_assert_eq!(out.len(), total_len);

    out.into_vec()
}

#[derive(Clone, Copy)]
enum DiffOp {
    Diff,
    Apply,
}

fn transform_rd5_pair(
    op_name: &str,
    a_reader: Arc<dyn SegmentReader>,
    b_reader: Arc<dyn SegmentReader>,
    op: DiffOp,
) -> Result<Vec<u8>> {
    let pf1 = PhysicalFile::open(a_reader, None)?;
    let pf2 = PhysicalFile::open(b_reader, None)?;
    if pf1.divisor != 32 || pf2.divisor != 32 {
        return Err(crate::error::MapAccessError::UnsupportedFormat(format!(
            "{op_name} requires divisor=32 containers"
        )));
    }

    let mut out_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let divisor = 32i32;

    for lon_deg in 0..5 {
        for lat_deg in 0..5 {
            let tile_idx = (lon_deg * 5 + lat_deg) as usize;
            let f1 = OsmFile::open(&pf1, lon_deg, lat_deg)?;
            let f2 = OsmFile::open(&pf2, lon_deg, lat_deg)?;
            if !f1.has_data() && !f2.has_data() {
                continue;
            }
            let block1 = f1.read_tile_payload_block()?;
            let block2 = f2.read_tile_payload_block()?;

            let mut subs = vec![None; (divisor * divisor) as usize];
            let mut any = false;

            for lat_sub in 0..divisor {
                for lon_sub in 0..divisor {
                    let sub_idx = (lat_sub * divisor + lon_sub) as usize;
                    let (lon_i, lat_i) = (lon_deg * divisor + lon_sub, lat_deg * divisor + lat_sub);

                    let raw1 = match &block1 {
                        Some(blk) => f1.raw_sub_tile_from_block(blk, sub_idx)?,
                        None => None,
                    };
                    let raw2 = match &block2 {
                        Some(blk) => f2.raw_sub_tile_from_block(blk, sub_idx)?,
                        None => None,
                    };

                    let encoded_out: Option<Vec<u8>> = match (op, raw1, raw2) {
                        (_, None, None) => None,

                        // Diff fast path: identical verified sub-tiles always yield an empty delta.
                        (DiffOp::Diff, Some(r1), Some(r2)) if r1 == r2 => {
                            let p1 = f1.verify_sub_tile_crc(r1)?;
                            if p1.is_empty() {
                                // Preserve CodecError on empty 4-byte payload.
                                let _ = MicroCache::decode(p1, lon_i, lat_i, divisor, None, None)?;
                            }
                            None
                        }

                        // Diff: brand-new sub-tile in updated -> decode once, skip no-op calc_delta.
                        (DiffOp::Diff, None, Some(r2)) => {
                            let p2 = f2.verify_sub_tile_crc(r2)?;
                            let m2 = MicroCache::decode(p2, lon_i, lat_i, divisor, None, None)?;
                            if m2.is_empty() {
                                None
                            } else {
                                Some(m2.encode()?)
                            }
                        }

                        // Diff: deleted sub-tile -> emit tombstones for every node in base.
                        (DiffOp::Diff, Some(r1), None) => {
                            let p1 = f1.verify_sub_tile_crc(r1)?;
                            let m1 = MicroCache::decode(p1, lon_i, lat_i, divisor, None, None)?;
                            let empty = MicroCache::empty(lon_i, lat_i, divisor);
                            let res = MicroCache::calc_delta(&m1, &empty)?;
                            if res.is_empty() {
                                None
                            } else {
                                Some(res.encode()?)
                            }
                        }

                        // Diff slow path: both present and bytes differ.
                        (DiffOp::Diff, Some(r1), Some(r2)) => {
                            let p1 = f1.verify_sub_tile_crc(r1)?;
                            let m1 = MicroCache::decode(p1, lon_i, lat_i, divisor, None, None)?;
                            let p2 = f2.verify_sub_tile_crc(r2)?;
                            let m2 = MicroCache::decode(p2, lon_i, lat_i, divisor, None, None)?;
                            let res = MicroCache::calc_delta(&m1, &m2)?;
                            if res.is_empty() {
                                None
                            } else {
                                Some(res.encode()?)
                            }
                        }

                        // Apply fast path: empty delta preserves base sub-tile verbatim after CRC check.
                        (DiffOp::Apply, Some(r1), None) => {
                            let p1 = f1.verify_sub_tile_crc(r1)?;
                            if p1.is_empty() {
                                let _ = MicroCache::decode(p1, lon_i, lat_i, divisor, None, None)?;
                                None
                            } else {
                                Some(p1.to_vec())
                            }
                        }

                        // Apply: base empty, delta present -> must decode so tombstones are stripped.
                        (DiffOp::Apply, None, Some(r2)) => {
                            let p2 = f2.verify_sub_tile_crc(r2)?;
                            let m2 = MicroCache::decode(p2, lon_i, lat_i, divisor, None, None)?;
                            let empty = MicroCache::empty(lon_i, lat_i, divisor);
                            let res = MicroCache::add_delta(&empty, &m2, false)?;
                            if res.is_empty() {
                                None
                            } else {
                                Some(res.encode()?)
                            }
                        }

                        // Apply slow path: both base and delta present.
                        (DiffOp::Apply, Some(r1), Some(r2)) => {
                            let p1 = f1.verify_sub_tile_crc(r1)?;
                            let m1 = MicroCache::decode(p1, lon_i, lat_i, divisor, None, None)?;
                            let p2 = f2.verify_sub_tile_crc(r2)?;
                            let m2 = MicroCache::decode(p2, lon_i, lat_i, divisor, None, None)?;
                            let res = MicroCache::add_delta(&m1, &m2, false)?;
                            if res.is_empty() {
                                None
                            } else {
                                Some(res.encode()?)
                            }
                        }
                    };

                    if let Some(enc) = encoded_out {
                        subs[sub_idx] = Some(enc);
                        any = true;
                    }
                }
            }
            if any {
                out_tiles[tile_idx] = Some(subs);
            }
        }
    }

    Ok(write_rd5_container_with_minor(
        pf2.lookup_version,
        pf2.lookup_minor_version,
        pf2.creation_time,
        pf2.elevation_type,
        &out_tiles,
    ))
}

/// Computes a `.df5` delta container representing `base -> updated`.
pub fn diff_rd5(
    base_reader: Arc<dyn SegmentReader>,
    updated_reader: Arc<dyn SegmentReader>,
) -> Result<Vec<u8>> {
    transform_rd5_pair("diff_rd5", base_reader, updated_reader, DiffOp::Diff)
}

/// Applies a `.df5` delta onto a base `.rd5`, producing the updated `.rd5` container.
pub fn apply_rd5_diff(
    base_reader: Arc<dyn SegmentReader>,
    delta_reader: Arc<dyn SegmentReader>,
) -> Result<Vec<u8>> {
    transform_rd5_pair("apply_rd5_diff", base_reader, delta_reader, DiffOp::Apply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::MemorySegmentReader;
    use brouter_codec::MicroCacheBuilder;
    use brouter_util::{BitWriter, RawCoord};

    fn make_way_tags() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.encode_var_bits(1);
        w.encode_var_bits(2);
        w.encode_var_bits(0);
        w.finish()
    }

    fn build_single_tile_rd5(elev: i16) -> Vec<u8> {
        build_single_tile_rd5_with_minor(elev, 0)
    }

    fn build_single_tile_rd5_with_minor(elev: i16, minor: i16) -> Vec<u8> {
        let lon_idx = 0;
        let lat_idx = 0;
        let divisor = 32;
        let mut b = MicroCacheBuilder::new(lon_idx, lat_idx, divisor);
        let n0 = RawCoord::new(100, 200);
        let n1 = RawCoord::new(500, 600);
        let way = make_way_tags();

        {
            let w = b.writer_mut();
            w.write_bool(false);
            w.write_i16(elev);
            w.write_var_bytes(None);
            let ph = w.write_size_placeholder();
            w.write_var_i32(n1.ilon - n0.ilon);
            w.write_var_i32(n1.ilat - n0.ilat);
            w.write_mode_and_desc(false, Some(&way));
            w.inject_size(ph);
        }
        b.finish_node(n0.pack_id());

        {
            let w = b.writer_mut();
            w.write_bool(false);
            w.write_i16(elev + 4);
            w.write_var_bytes(None);
            let ph = w.write_size_placeholder();
            w.write_var_i32(n0.ilon - n1.ilon);
            w.write_var_i32(n0.ilat - n1.ilat);
            w.write_mode_and_desc(true, None);
            w.inject_size(ph);
        }
        b.finish_node(n1.pack_id());

        let encoded = b.finish().encode().unwrap();
        let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        let mut subs = vec![None; 1024];
        subs[0] = Some(encoded);
        tiles[0] = Some(subs);
        write_rd5_container_with_minor(11, minor, 1_700_000_000, 3, &tiles)
    }

    #[test]
    fn rd5_write_verify_and_diff_round_trip() {
        let base = build_single_tile_rd5(400);
        let updated = build_single_tile_rd5_with_minor(440, 7);

        let r_base = Arc::new(MemorySegmentReader::new("base.rd5", base));
        let pf = PhysicalFile::open(Arc::clone(&r_base) as Arc<dyn SegmentReader>, Some(11)).unwrap();
        assert_eq!(pf.divisor, 32);
        assert_eq!(pf.lookup_minor_version, 0);
        assert_eq!(pf.check_integrity().unwrap(), 2);

        let r_upd = Arc::new(MemorySegmentReader::new("upd.rd5", updated));
        let delta = diff_rd5(
            Arc::clone(&r_base) as Arc<dyn SegmentReader>,
            r_upd,
        )
        .unwrap();

        let r_delta = Arc::new(MemorySegmentReader::new("delta.df5", delta));
        let pf_delta = PhysicalFile::open(Arc::clone(&r_delta) as Arc<dyn SegmentReader>, Some(11)).unwrap();
        assert_eq!(pf_delta.lookup_minor_version, 7);
        let recovered = apply_rd5_diff(r_base, r_delta).unwrap();
        let r_rec = Arc::new(MemorySegmentReader::new("rec.rd5", recovered));
        let pf_rec = PhysicalFile::open(r_rec, Some(11)).unwrap();
        assert_eq!(pf_rec.lookup_minor_version, 7);
        assert_eq!(pf_rec.check_integrity().unwrap(), 2);
    }

    #[test]
    fn write_container_single_exact_alloc_and_edge_shapes() {
        let mut tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
        // Empty vec tile, all-None tile, empty-slice tile, short vec, populated tile
        tiles[0] = Some(Vec::new());
        tiles[1] = Some(vec![None; 1024]);
        tiles[2] = Some(vec![Some(Vec::new()), Some(vec![1, 2, 3])]);
        let out = write_rd5_container_with_minor(11, 3, 1_700_000_000, 3, &tiles);
        assert_eq!(out.capacity(), out.len(), "container must allocate exact size once");
        let expected_len = 200 + 3 * 4096 + (3 + 4) + 113;
        assert_eq!(out.len(), expected_len);
        let reader = Arc::new(MemorySegmentReader::new("edge.rd5", out));
        let pf = PhysicalFile::open(reader, Some(11)).unwrap();
        assert_eq!(pf.lookup_minor_version, 3);
    }

    #[test]
    fn diff_and_apply_use_contiguous_block_reads_and_verify_crc() {
        use std::sync::atomic::{AtomicUsize, Ordering};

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

        let base = build_single_tile_rd5(400);
        let c_base = Arc::new(CountingReader {
            inner: MemorySegmentReader::new("base.rd5", base.clone()),
            reads: AtomicUsize::new(0),
        });
        let c_same = Arc::new(CountingReader {
            inner: MemorySegmentReader::new("same.rd5", base.clone()),
            reads: AtomicUsize::new(0),
        });

        // Identical inputs yield empty delta and use <= 4 reads (header, trailer, sub-index, 1 block)
        let delta = diff_rd5(
            Arc::clone(&c_base) as Arc<dyn SegmentReader>,
            Arc::clone(&c_same) as Arc<dyn SegmentReader>,
        )
        .unwrap();
        assert!(c_base.reads.load(Ordering::Relaxed) <= 4);
        assert_eq!(delta.len(), 200 + 113);

        // Apply empty delta preserves base bit-for-bit
        let patched = apply_rd5_diff(
            Arc::new(MemorySegmentReader::new("base.rd5", base.clone())),
            Arc::new(MemorySegmentReader::new("delta.df5", delta)),
        )
        .unwrap();
        assert_eq!(patched, base);

        // Corrupt CRC on identical inputs must STILL fail with Checksum error
        let mut corrupt = base;
        let payload_offset = 200 + 4096;
        corrupt[payload_offset] ^= 0xff;
        let err = diff_rd5(
            Arc::new(MemorySegmentReader::new("c1.rd5", corrupt.clone())),
            Arc::new(MemorySegmentReader::new("c2.rd5", corrupt)),
        )
        .unwrap_err();
        assert!(matches!(err, crate::error::MapAccessError::Checksum { .. }));
    }
}

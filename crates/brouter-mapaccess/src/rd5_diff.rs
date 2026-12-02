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
pub fn write_rd5_container_with_minor(
    lookup_version: i16,
    lookup_minor_version: i16,
    creation_time: i64,
    elevation_type: u8,
    tiles: &[Option<Vec<Option<Vec<u8>>>>; 25],
) -> Vec<u8> {
    let mut file_index = [0u64; 25];
    let mut header_crcs = [0i32; 25];
    let mut body = ByteWriter::with_capacity(65_536);

    let divisor = 32usize;
    let ncaches = divisor * divisor; // 1024
    let sub_index_bytes = ncaches * 4; // 4096

    for tile_idx in 0..25 {
        if let Some(sub_tiles) = &tiles[tile_idx] {
            let mut pos_idx = vec![0u32; ncaches];
            let mut tile_payload = ByteWriter::new();
            let mut offset = sub_index_bytes as u32;

            for (sub_idx, pos_slot) in pos_idx.iter_mut().enumerate().take(ncaches) {
                if let Some(Some(encoded)) = sub_tiles.get(sub_idx) {
                    if !encoded.is_empty() {
                        let c = crc32(encoded) ^ 2;
                        tile_payload.write_bytes(encoded);
                        tile_payload.write_i32(c);
                        offset += encoded.len() as u32 + 4;
                    }
                }
                *pos_slot = offset;
            }

            let mut sub_header = ByteWriter::with_capacity(sub_index_bytes);
            for &p in &pos_idx {
                sub_header.write_u32(p);
            }
            header_crcs[tile_idx] = crc32(sub_header.as_slice());

            body.write_bytes(sub_header.as_slice());
            body.write_bytes(tile_payload.as_slice());
        }
        file_index[tile_idx] = 200 + body.len() as u64;
    }

    let mut out = ByteWriter::with_capacity(200 + body.len() + 128);
    let major_bits = ((lookup_version as u16) as u64) << 48;
    let minor_bits = ((lookup_minor_version as u16) as u64) << 48;
    for (slot, &idx_val) in file_index.iter().enumerate() {
        let version_bits = if slot == 1 { minor_bits } else { major_bits };
        out.write_u64(version_bits | (idx_val & 0x0000_ffff_ffff_ffff));
    }
    let top_crc = crc32(out.as_slice()) ^ 2;
    out.write_bytes(body.as_slice());

    // Trailer: creation_time (8) + top_crc (4) + 25 * header_crcs (100) + elevation_type (1)
    out.write_i64(creation_time);
    out.write_i32(top_crc);
    for &c in &header_crcs {
        out.write_i32(c);
    }
    out.write_u8(elevation_type);

    out.into_vec()
}

/// Computes a `.df5` delta container representing `base -> updated`.
pub fn diff_rd5(
    base_reader: Arc<dyn SegmentReader>,
    updated_reader: Arc<dyn SegmentReader>,
) -> Result<Vec<u8>> {
    let pf1 = PhysicalFile::open(base_reader, None)?;
    let pf2 = PhysicalFile::open(updated_reader, None)?;
    if pf1.divisor != 32 || pf2.divisor != 32 {
        return Err(crate::error::MapAccessError::UnsupportedFormat(
            "diff_rd5 requires divisor=32 containers".into(),
        ));
    }

    let mut delta_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let divisor = 32i32;

    for lon_deg in 0..5 {
        for lat_deg in 0..5 {
            let tile_idx = (lon_deg * 5 + lat_deg) as usize;
            let f1 = OsmFile::open(&pf1, lon_deg, lat_deg)?;
            let f2 = OsmFile::open(&pf2, lon_deg, lat_deg)?;
            if !f1.has_data() && !f2.has_data() {
                continue;
            }
            let mut subs = vec![None; (divisor * divisor) as usize];
            let mut any_diff = false;

            for lat_sub in 0..divisor {
                for lon_sub in 0..divisor {
                    let sub_idx = (lat_sub * divisor + lon_sub) as usize;
                    let lon_i = lon_deg * divisor + lon_sub;
                    let lat_i = lat_deg * divisor + lat_sub;

                    let mc1 = if f1.has_data() {
                        f1.decode_micro_cache(lon_i, lat_i, None, None)?
                    } else {
                        MicroCache::empty(lon_i, lat_i, divisor)
                    };
                    let mc2 = if f2.has_data() {
                        f2.decode_micro_cache(lon_i, lat_i, None, None)?
                    } else {
                        MicroCache::empty(lon_i, lat_i, divisor)
                    };
                    let delta = MicroCache::calc_delta(&mc1, &mc2)?;
                    if !delta.is_empty() {
                        subs[sub_idx] = Some(delta.encode()?);
                        any_diff = true;
                    }
                }
            }
            if any_diff {
                delta_tiles[tile_idx] = Some(subs);
            }
        }
    }

    Ok(write_rd5_container(
        pf2.lookup_version,
        pf2.creation_time,
        pf2.elevation_type,
        &delta_tiles,
    ))
}

/// Applies a `.df5` delta onto a base `.rd5`, producing the updated `.rd5` container.
pub fn apply_rd5_diff(
    base_reader: Arc<dyn SegmentReader>,
    delta_reader: Arc<dyn SegmentReader>,
) -> Result<Vec<u8>> {
    let pf_base = PhysicalFile::open(base_reader, None)?;
    let pf_delta = PhysicalFile::open(delta_reader, None)?;
    if pf_base.divisor != 32 || pf_delta.divisor != 32 {
        return Err(crate::error::MapAccessError::UnsupportedFormat(
            "apply_rd5_diff requires divisor=32 containers".into(),
        ));
    }

    let mut out_tiles: [Option<Vec<Option<Vec<u8>>>>; 25] = std::array::from_fn(|_| None);
    let divisor = 32i32;

    for lon_deg in 0..5 {
        for lat_deg in 0..5 {
            let tile_idx = (lon_deg * 5 + lat_deg) as usize;
            let fb = OsmFile::open(&pf_base, lon_deg, lat_deg)?;
            let fd = OsmFile::open(&pf_delta, lon_deg, lat_deg)?;
            if !fb.has_data() && !fd.has_data() {
                continue;
            }
            let mut subs = vec![None; (divisor * divisor) as usize];
            let mut any_data = false;

            for lat_sub in 0..divisor {
                for lon_sub in 0..divisor {
                    let sub_idx = (lat_sub * divisor + lon_sub) as usize;
                    let lon_i = lon_deg * divisor + lon_sub;
                    let lat_i = lat_deg * divisor + lat_sub;

                    let mcb = if fb.has_data() {
                        fb.decode_micro_cache(lon_i, lat_i, None, None)?
                    } else {
                        MicroCache::empty(lon_i, lat_i, divisor)
                    };
                    let mcd = if fd.has_data() {
                        fd.decode_micro_cache(lon_i, lat_i, None, None)?
                    } else {
                        MicroCache::empty(lon_i, lat_i, divisor)
                    };
                    let merged = MicroCache::add_delta(&mcb, &mcd, false)?;
                    if !merged.is_empty() {
                        subs[sub_idx] = Some(merged.encode()?);
                        any_data = true;
                    }
                }
            }
            if any_data {
                out_tiles[tile_idx] = Some(subs);
            }
        }
    }

    Ok(write_rd5_container(
        pf_delta.lookup_version,
        pf_delta.creation_time,
        pf_delta.elevation_type,
        &out_tiles,
    ))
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
        write_rd5_container(11, 1_700_000_000, 3, &tiles)
    }

    #[test]
    fn rd5_write_verify_and_diff_round_trip() {
        let base = build_single_tile_rd5(400);
        let updated = build_single_tile_rd5(440);

        let r_base = Arc::new(MemorySegmentReader::new("base.rd5", base));
        let pf = PhysicalFile::open(Arc::clone(&r_base) as Arc<dyn SegmentReader>, Some(11)).unwrap();
        assert_eq!(pf.divisor, 32);
        assert_eq!(pf.check_integrity().unwrap(), 2);

        let r_upd = Arc::new(MemorySegmentReader::new("upd.rd5", updated));
        let delta = diff_rd5(
            Arc::clone(&r_base) as Arc<dyn SegmentReader>,
            r_upd,
        )
        .unwrap();

        let r_delta = Arc::new(MemorySegmentReader::new("delta.df5", delta));
        let recovered = apply_rd5_diff(r_base, r_delta).unwrap();
        let r_rec = Arc::new(MemorySegmentReader::new("rec.rd5", recovered));
        let pf_rec = PhysicalFile::open(r_rec, Some(11)).unwrap();
        assert_eq!(pf_rec.check_integrity().unwrap(), 2);
    }
}

//! `.rd5` 5°×5° container parser & integrity verifier matching `btools.mapaccess.PhysicalFile`.

use std::sync::Arc;

use brouter_util::{ByteReader, crc32};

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

    /// Verifies the integrity of every 1°×1° sub-file and every micro-cache CRC inside this `.rd5`.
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
}

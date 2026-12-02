//! 1°×1° sub-file reader inside a 5°×5° `.rd5` container (port of `btools.mapaccess.OsmFile`).

use std::sync::Arc;

use brouter_codec::{MicroCache, TagValueValidator, WaypointMatcher};
use brouter_util::{ByteReader, crc32};

use crate::error::{MapAccessError, Result};
use crate::physical_file::PhysicalFile;
use crate::source::SegmentReader;

/// Represents one 1°×1° degree square within a 5°×5° `.rd5` file.
#[derive(Debug)]
pub struct OsmFile {
    reader: Option<Arc<dyn SegmentReader>>,
    file_offset: u64,
    pos_idx: Vec<u32>,
    pub lon_degree: i32,
    pub lat_degree: i32,
    pub filename: Option<String>,
    pub divisor: i32,
    pub cell_size: i32,
    pub elevation_type: u8,
}

impl OsmFile {
    /// Returns the starting byte offset of the micro-tile payload block and its end-offset table.
    pub fn sub_tile_layout(&self) -> (u64, &[u32]) {
        (self.file_offset, &self.pos_idx)
    }

    /// Creates an empty placeholder `OsmFile` (missing `.rd5` segment).
    pub fn empty(lon_degree: i32, lat_degree: i32) -> Self {
        Self {
            reader: None,
            file_offset: 0,
            pos_idx: Vec::new(),
            lon_degree,
            lat_degree,
            filename: None,
            divisor: 32,
            cell_size: 1_000_000 / 32,
            elevation_type: 3,
        }
    }

    /// Opens the 1°×1° sub-file at `(lon_degree, lat_degree)` from a `PhysicalFile`.
    pub fn open(pf: &PhysicalFile, lon_degree: i32, lat_degree: i32) -> Result<Self> {
        let lon_mod5 = lon_degree.rem_euclid(5) as usize;
        let lat_mod5 = lat_degree.rem_euclid(5) as usize;
        let tile_index = lon_mod5 * 5 + lat_mod5;

        let divisor = pf.divisor;
        let cell_size = 1_000_000 / divisor;
        let ncaches = (divisor * divisor) as usize;
        let index_size = ncaches * 4;

        let file_offset = if tile_index > 0 {
            pf.file_index[tile_index - 1]
        } else {
            200
        };
        let tile_end = pf.file_index[tile_index];
        if file_offset == tile_end {
            return Ok(Self {
                reader: None,
                file_offset,
                pos_idx: Vec::new(),
                lon_degree,
                lat_degree,
                filename: Some(pf.reader.name().to_owned()),
                divisor,
                cell_size,
                elevation_type: pf.elevation_type,
            });
        }
        let tile_len = tile_end.saturating_sub(file_offset);
        if tile_len < index_size as u64 {
            return Err(MapAccessError::CorruptFile {
                file: pf.reader.name().to_owned(),
                detail: format!("tile {tile_index} shorter than subindex ({tile_len} < {index_size})"),
            });
        }

        let mut buf = vec![0u8; index_size];
        pf.reader.read_exact_at(file_offset, &mut buf)?;

        if let Some(crcs) = pf.file_header_crcs {
            let header_crc = crc32(&buf);
            if crcs[tile_index] != header_crc {
                return Err(MapAccessError::Checksum {
                    file: pf.reader.name().to_owned(),
                    detail: format!("sub index checksum error at tile {tile_index}"),
                });
            }
        }

        let mut dis = ByteReader::new(&buf);
        let mut pos_idx = Vec::with_capacity(ncaches);
        let mut prev_pos = index_size as u32;
        for i in 0..ncaches {
            let p = dis.read_u32()?;
            if p < prev_pos || u64::from(p) > tile_len {
                return Err(MapAccessError::CorruptFile {
                    file: pf.reader.name().to_owned(),
                    detail: format!("invalid subtile offset at {i}: {p} (prev={prev_pos}, tile_len={tile_len})"),
                });
            }
            prev_pos = p;
            pos_idx.push(p);
        }

        Ok(Self {
            reader: Some(Arc::clone(&pf.reader)),
            file_offset,
            pos_idx,
            lon_degree,
            lat_degree,
            filename: Some(pf.reader.name().to_owned()),
            divisor,
            cell_size,
            elevation_type: pf.elevation_type,
        })
    }

    #[inline]
    pub fn has_data(&self) -> bool {
        !self.pos_idx.is_empty() && self.reader.is_some()
    }

    #[inline]
    pub fn sub_idx(&self, lon_idx: i32, lat_idx: i32) -> usize {
        ((lat_idx - self.divisor * self.lat_degree) * self.divisor
            + (lon_idx - self.divisor * self.lon_degree)) as usize
    }

    /// Reads the raw encoded bytes (payload + 4-byte CRC trailer) for `sub_idx`.
    pub fn read_raw_sub_tile(&self, sub_idx: usize) -> Result<Option<Vec<u8>>> {
        let Some(reader) = &self.reader else {
            return Ok(None);
        };
        if sub_idx >= self.pos_idx.len() {
            return Err(MapAccessError::CorruptFile {
                file: self.filename.clone().unwrap_or_default(),
                detail: format!(
                    "sub-tile index {sub_idx} out of bounds (len={})",
                    self.pos_idx.len()
                ),
            });
        }
        let index_size = (self.pos_idx.len() * 4) as u32;
        let start_pos = if sub_idx == 0 {
            index_size
        } else {
            self.pos_idx[sub_idx - 1]
        };
        let end_pos = self.pos_idx[sub_idx];
        if end_pos <= start_pos {
            return Ok(None);
        }
        let size = (end_pos - start_pos) as usize;
        let mut buf = vec![0u8; size];
        reader.read_exact_at(self.file_offset + u64::from(start_pos), &mut buf)?;
        Ok(Some(buf))
    }

    /// Validates the 4-byte trailer CRC of a raw sub-tile block and returns the payload slice.
    pub fn verify_sub_tile_crc<'a>(&self, raw: &'a [u8]) -> Result<&'a [u8]> {
        if raw.len() < 4 {
            return Err(MapAccessError::CorruptFile {
                file: self.filename.clone().unwrap_or_default(),
                detail: "micro-cache block shorter than 4-byte CRC".into(),
            });
        }
        let payload_len = raw.len() - 4;
        let crc_data = crc32(&raw[..payload_len]);
        let crc_footer = ByteReader::new(&raw[payload_len..]).read_i32()?;
        if crc_data == crc_footer {
            return Err(MapAccessError::UnsupportedFormat(
                self.filename.clone().unwrap_or_default(),
            ));
        }
        if (crc_data ^ 2) != crc_footer {
            return Err(MapAccessError::Checksum {
                file: self.filename.clone().unwrap_or_default(),
                detail: "micro-cache CRC mismatch".into(),
            });
        }
        Ok(&raw[..payload_len])
    }

    /// Decodes a micro-cache at `(lon_idx, lat_idx)` with full CRC validation.
    pub fn decode_micro_cache(
        &self,
        lon_idx: i32,
        lat_idx: i32,
        way_validator: Option<&mut dyn TagValueValidator>,
        waypoint_matcher: Option<&mut dyn WaypointMatcher>,
    ) -> Result<MicroCache> {
        let sub_idx = self.sub_idx(lon_idx, lat_idx);
        let Some(raw) = self.read_raw_sub_tile(sub_idx)? else {
            return Ok(MicroCache::empty(lon_idx, lat_idx, self.divisor));
        };
        let payload = self.verify_sub_tile_crc(&raw)?;
        let mc = MicroCache::decode(
            payload,
            lon_idx,
            lat_idx,
            self.divisor,
            way_validator,
            waypoint_matcher,
        )?;
        Ok(mc)
    }
}

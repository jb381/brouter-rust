//! 1°×1° sub-file reader inside a 5°×5° `.rd5` container (port of `btools.mapaccess.OsmFile`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use brouter_codec::{DecodedTile, MicroCache, TagValueValidator, WaypointMatcher};
use brouter_util::{ByteReader, crc32};

use crate::error::{MapAccessError, Result};
use crate::physical_file::PhysicalFile;
use crate::source::SegmentReader;

static NEXT_OSMFILE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(crate) fn next_instance_id() -> u64 {
    NEXT_OSMFILE_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Represents one 1°×1° degree square within a 5°×5° `.rd5` file.
#[derive(Debug)]
pub struct OsmFile {
    instance_id: u64,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) tile_cache_owner: AtomicU64,
    reader: Option<Arc<dyn SegmentReader>>,
    pub(crate) file_offset: u64,
    pub(crate) pos_idx: Vec<u32>,
    pub lon_degree: i32,
    pub lat_degree: i32,
    pub filename: Option<String>,
    pub divisor: i32,
    pub cell_size: i32,
    pub elevation_type: u8,
}

impl OsmFile {
    /// Monotonically increasing process-unique identity for this `OsmFile` instance.
    #[inline]
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// Creates an empty placeholder `OsmFile` (missing `.rd5` segment).
    pub fn empty(lon_degree: i32, lat_degree: i32) -> Self {
        Self {
            instance_id: next_instance_id(),
            #[cfg(not(target_arch = "wasm32"))]
            tile_cache_owner: AtomicU64::new(0),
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
                instance_id: next_instance_id(),
                #[cfg(not(target_arch = "wasm32"))]
                tile_cache_owner: AtomicU64::new(0),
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
                detail: format!(
                    "tile {tile_index} shorter than subindex ({tile_len} < {index_size})"
                ),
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
                    detail: format!(
                        "invalid subtile offset at {i}: {p} (prev={prev_pos}, tile_len={tile_len})"
                    ),
                });
            }
            prev_pos = p;
            pos_idx.push(p);
        }

        Ok(Self {
            instance_id: next_instance_id(),
            #[cfg(not(target_arch = "wasm32"))]
            tile_cache_owner: AtomicU64::new(0),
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

    /// Returns the absolute file offset and raw byte length (payload + 4-byte CRC trailer)
    /// for `sub_idx`, or `Ok(None)` if this `OsmFile` or sub-tile is empty.
    #[inline]
    pub fn sub_tile_range(&self, sub_idx: usize) -> Result<Option<(u64, usize)>> {
        if self.reader.is_none() {
            return Ok(None);
        }
        let Some(&end_pos) = self.pos_idx.get(sub_idx) else {
            return Err(MapAccessError::CorruptFile {
                file: self.filename.clone().unwrap_or_default(),
                detail: format!(
                    "sub-tile index {sub_idx} out of bounds (len={})",
                    self.pos_idx.len()
                ),
            });
        };
        let index_size = (self.pos_idx.len() * 4) as u32;
        let start_pos = if sub_idx == 0 {
            index_size
        } else {
            self.pos_idx[sub_idx - 1]
        };
        if end_pos <= start_pos {
            return Ok(None);
        }
        Ok(Some((
            self.file_offset + u64::from(start_pos),
            (end_pos - start_pos) as usize,
        )))
    }

    /// Returns whether `sub_idx` has a non-empty encoded micro-tile block without doing I/O.
    #[inline]
    pub fn has_sub_tile(&self, sub_idx: usize) -> Result<bool> {
        Ok(self.sub_tile_range(sub_idx)?.is_some())
    }

    /// Reads the raw encoded bytes (payload + 4-byte CRC trailer) for `sub_idx`.
    pub fn read_raw_sub_tile(&self, sub_idx: usize) -> Result<Option<Vec<u8>>> {
        let Some((offset, size)) = self.sub_tile_range(sub_idx)? else {
            return Ok(None);
        };
        let Some(reader) = &self.reader else {
            return Ok(None);
        };
        let mut buf = vec![0u8; size];
        reader.read_exact_at(offset, &mut buf)?;
        Ok(Some(buf))
    }

    /// Reads the encoded payload of `sub_idx` and checks (and strips) its CRC trailer.
    pub fn read_verified_sub_tile_bytes(&self, sub_idx: usize) -> Result<Option<Vec<u8>>> {
        let Some(mut raw) = self.read_raw_sub_tile(sub_idx)? else {
            return Ok(None);
        };
        let payload_len = self.verify_sub_tile_crc(&raw)?.len();
        raw.truncate(payload_len);
        Ok(Some(raw))
    }

    /// Reads, checks, and decodes `sub_idx`.
    pub fn read_tile(&self, sub_idx: usize) -> Result<Option<DecodedTile>> {
        let Some(payload) = self.read_verified_sub_tile_bytes(sub_idx)? else {
            return Ok(None);
        };
        let row_col = sub_idx as i32;
        let lon_idx = self.divisor * self.lon_degree + row_col % self.divisor;
        let lat_idx = self.divisor * self.lat_degree + row_col / self.divisor;
        Ok(Some(DecodedTile::decode(&payload, lon_idx, lat_idx, self.divisor)?))
    }

    /// Reads the entire payload block (`[index_size .. pos_idx.last()]`) for this 1°×1° tile
    /// in a single contiguous `read_exact_at` call.
    pub fn read_tile_payload_block(&self) -> Result<Option<Vec<u8>>> {
        let Some(reader) = &self.reader else {
            return Ok(None);
        };
        if self.pos_idx.is_empty() {
            return Ok(None);
        }
        let index_size = (self.pos_idx.len() * 4) as u64;
        let end_pos = u64::from(*self.pos_idx.last().unwrap());
        if end_pos < index_size {
            return Err(MapAccessError::CorruptFile {
                file: self.filename.clone().unwrap_or_default(),
                detail: format!("payload end {end_pos} before sub-index end {index_size}"),
            });
        }
        let payload_len = (end_pos - index_size) as usize;
        if payload_len == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut block = vec![0u8; payload_len];
        reader.read_exact_at(self.file_offset + index_size, &mut block)?;
        Ok(Some(block))
    }

    /// Slices the raw sub-tile bytes (payload + 4-byte CRC trailer) for `sub_idx` from a block
    /// returned by [`Self::read_tile_payload_block`].
    pub fn raw_sub_tile_from_block<'a>(
        &self,
        block: &'a [u8],
        sub_idx: usize,
    ) -> Result<Option<&'a [u8]>> {
        if self.reader.is_none() {
            return Ok(None);
        }
        let Some(&end_pos) = self.pos_idx.get(sub_idx) else {
            return Err(MapAccessError::CorruptFile {
                file: self.filename.clone().unwrap_or_default(),
                detail: format!(
                    "sub-tile index {sub_idx} out of bounds (len={})",
                    self.pos_idx.len()
                ),
            });
        };
        let index_size = (self.pos_idx.len() * 4) as u32;
        let start_pos = if sub_idx == 0 {
            index_size
        } else {
            self.pos_idx[sub_idx - 1]
        };
        if end_pos <= start_pos {
            return Ok(None);
        }
        let start =
            start_pos
                .checked_sub(index_size)
                .ok_or_else(|| MapAccessError::CorruptFile {
                    file: self.filename.clone().unwrap_or_default(),
                    detail: format!("sub-tile start {start_pos} before sub-index end {index_size}"),
                })? as usize;
        let end = (end_pos - index_size) as usize;
        if start > end || end > block.len() {
            return Err(MapAccessError::CorruptFile {
                file: self.filename.clone().unwrap_or_default(),
                detail: format!(
                    "sub-tile slice [{start}..{end}] out of block bounds {}",
                    block.len()
                ),
            });
        }
        Ok(Some(&block[start..end]))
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

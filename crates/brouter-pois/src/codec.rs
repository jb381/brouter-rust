//! Safe, zero-`unsafe` `.bpoi` v1 binary container encoder and decoder.
//!
//! Layout (all multi-byte integers little-endian):
//! - Fixed 80-byte header:
//!   - `0..4`:   magic `b"BPOI"`
//!   - `4..6`:   `format_version` (`u16`, `1`)
//!   - `6..8`:   `header_len` (`u16`, `80`)
//!   - `8..12`:  `flags` (`u32`, bit 0 = zlib-compressed payload)
//!   - `12..16`: `schema_version` (`u32`)
//!   - `16..24`: `schema_fingerprint` (`u64`)
//!   - `24..40`: `west, south, east, north` (`i32 × 4`, signed microdegrees)
//!   - `40..48`: `built_at` (`u64`, Unix seconds)
//!   - `48..56`: `source_timestamp` (`u64`, Unix seconds; `0` if unknown)
//!   - `56..60`: `record_count` (`u32`)
//!   - `60..64`: `string_table_len` (`u32`)
//!   - `64..68`: `uncompressed_payload_len` (`u32`)
//!   - `68..72`: `stored_payload_len` (`u32`)
//!   - `72..74`: `grid_dim` (`u16`, `32`)
//!   - `74..76`: `record_width` (`u16`, `40`)
//!   - `76..80`: `crc32` (`u32`, BRouter CRC32 over header bytes `0..76` + stored payload)
//! - Stored payload (`stored_payload_len` bytes, optionally zlib-compressed):
//!   - `coverage_mask`: `128` bytes (32×32 bitmask)
//!   - `cell_offsets`: `1025 × u32` (`4,100` bytes; `cell_offsets[c]..cell_offsets[c+1]` gives the
//!     record index slice in cell `c`, with `cell_offsets[0] == 0` and
//!     `cell_offsets[1024] == record_count`)
//!   - `records`:       `record_count × 40` bytes
//!   - `string_table`:  `string_table_len` bytes of length-prefixed (`u16` byte length) UTF-8 strings

use std::collections::HashMap;
use std::io::{Read, Write};

use brouter_util::crc32_update;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use crate::classification::{CLASSIFICATION_SCHEMA_VERSION, classification_schema_fingerprint};
use crate::coverage::BPOI_FORMAT_VERSION;
use crate::error::{PoiError, Result};
use crate::geometry::{
    COVERAGE_MASK_BYTES, CoverageMask, TILE_CELL_COUNT, TILE_GRID_DIM, TileCoord,
};
use crate::model::{OsmElementType, OsmId, PoiCategory, PoiRecord};

pub const BPOI_MAGIC: &[u8; 4] = b"BPOI";
pub const BPOI_HEADER_LEN: usize = 80;
pub const BPOI_RECORD_WIDTH: usize = 40;
pub const BPOI_FLAG_ZLIB: u32 = 1 << 0;
pub const BPOI_KNOWN_FLAGS: u32 = BPOI_FLAG_ZLIB;

/// Safety cap on a single stored `.bpoi` file (32 MiB).
pub const MAX_STORED_TILE_BYTES: usize = 32 * 1024 * 1024;
/// Safety cap on a single decoded `.bpoi` payload (64 MiB).
pub const MAX_DECODED_TILE_BYTES: usize = 64 * 1024 * 1024;
/// Sentinel offset meaning an optional string field is absent.
const STRING_ABSENT: u32 = u32::MAX;
const CELL_OFFSETS_COUNT: usize = TILE_CELL_COUNT + 1;
const CELL_OFFSETS_BYTES: usize = CELL_OFFSETS_COUNT * 4;
const PAYLOAD_PREFIX_BYTES: usize = COVERAGE_MASK_BYTES + CELL_OFFSETS_BYTES;

/// Decoded fixed 80-byte `.bpoi` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BpoiHeader {
    pub format_version: u16,
    pub header_len: u16,
    pub flags: u32,
    pub schema_version: u32,
    pub schema_fingerprint: u64,
    pub west_micro: i32,
    pub south_micro: i32,
    pub east_micro: i32,
    pub north_micro: i32,
    pub built_at: u64,
    pub source_timestamp: u64,
    pub record_count: u32,
    pub string_table_len: u32,
    pub uncompressed_payload_len: u32,
    pub stored_payload_len: u32,
    pub grid_dim: u16,
    pub record_width: u16,
    pub crc32: u32,
}

impl BpoiHeader {
    pub fn tile_coord(&self) -> Result<TileCoord> {
        if self.west_micro.rem_euclid(1_000_000) != 0
            || self.south_micro.rem_euclid(1_000_000) != 0
            || self.east_micro != self.west_micro + 1_000_000
            || self.north_micro != self.south_micro + 1_000_000
        {
            return Err(PoiError::InvalidTile(format!(
                "tile bounds are not a canonical 1x1 degree tile: ({},{})..({},{})",
                self.west_micro, self.south_micro, self.east_micro, self.north_micro
            )));
        }
        TileCoord::new(
            (self.west_micro / 1_000_000) as i16,
            (self.south_micro / 1_000_000) as i16,
        )
    }

    pub fn is_zlib(&self) -> bool {
        (self.flags & BPOI_FLAG_ZLIB) != 0
    }
}

/// Input bundle used to encode a deterministic `.bpoi` v1 tile.
#[derive(Debug, Clone)]
pub struct BpoiTileInput {
    pub tile: TileCoord,
    pub built_at: u64,
    pub source_timestamp: u64,
    pub coverage: CoverageMask,
    pub records: Vec<PoiRecord>,
    pub compress: bool,
}

/// Validated, decoded `.bpoi` v1 tile kept in memory/LRU cache.
///
/// Retains the compact validated byte buffer (`records` + `string_table`) and `cell_offsets` so
/// string materialization only occurs for POIs matching the query.
#[derive(Debug, Clone)]
pub struct BpoiTile {
    pub header: BpoiHeader,
    pub tile: TileCoord,
    pub coverage: CoverageMask,
    cell_offsets: Vec<u32>,
    payload: Vec<u8>,
}

impl BpoiTile {
    /// Approximate memory footprint in bytes (for LRU cache accounting).
    pub fn heap_bytes(&self) -> usize {
        self.payload.len() + self.cell_offsets.len() * std::mem::size_of::<u32>()
    }

    pub fn record_count(&self) -> usize {
        self.header.record_count as usize
    }

    /// Returns the index range of records stored in sub-cell `cell_idx` (`0..1024`).
    #[inline]
    pub fn cell_record_range(&self, cell_idx: usize) -> std::ops::Range<usize> {
        if cell_idx >= TILE_CELL_COUNT {
            return 0..0;
        }
        let start = self.cell_offsets[cell_idx] as usize;
        let end = self.cell_offsets[cell_idx + 1] as usize;
        start..end
    }

    /// Reads the lightweight fixed fields (`osm_id`, `lon_micro`, `lat_micro`, `category`, `flags`)
    /// for record `idx` without allocating any strings.
    #[inline]
    pub fn record_meta(&self, idx: usize) -> Option<(OsmId, i32, i32, PoiCategory, u16)> {
        let base = PAYLOAD_PREFIX_BYTES + idx * BPOI_RECORD_WIDTH;
        let slice = self.payload.get(base..base + BPOI_RECORD_WIDTH)?;
        let osm_id_num = read_u64_le(slice, 0);
        let lon_micro = read_i32_le(slice, 8);
        let lat_micro = read_i32_le(slice, 12);
        let osm_type = OsmElementType::from_u8(slice[16])?;
        let category = PoiCategory::from_u8(slice[17])?;
        let flags = read_u16_le(slice, 18);
        Some((
            OsmId::new(osm_type, osm_id_num),
            lon_micro,
            lat_micro,
            category,
            flags,
        ))
    }

    /// Materializes the full [`PoiRecord`] (including UTF-8 strings) for record `idx`.
    pub fn read_record(&self, idx: usize) -> Result<PoiRecord> {
        let base = PAYLOAD_PREFIX_BYTES + idx * BPOI_RECORD_WIDTH;
        let slice = self
            .payload
            .get(base..base + BPOI_RECORD_WIDTH)
            .ok_or_else(|| PoiError::InvalidTile(format!("record index {idx} out of bounds")))?;
        let osm_id_num = read_u64_le(slice, 0);
        let lon_micro = read_i32_le(slice, 8);
        let lat_micro = read_i32_le(slice, 12);
        let osm_type = OsmElementType::from_u8(slice[16])
            .ok_or_else(|| PoiError::InvalidTile(format!("invalid osm_type {}", slice[16])))?;
        let category = PoiCategory::from_u8(slice[17])
            .ok_or_else(|| PoiError::InvalidTile(format!("invalid category {}", slice[17])))?;
        let flags = read_u16_le(slice, 18);

        let name_off = read_u32_le(slice, 20);
        let detail_off = read_u32_le(slice, 24);
        let hours_off = read_u32_le(slice, 28);
        let website_off = read_u32_le(slice, 32);
        let phone_off = read_u32_le(slice, 36);

        let str_base =
            PAYLOAD_PREFIX_BYTES + (self.header.record_count as usize) * BPOI_RECORD_WIDTH;
        let str_table = &self.payload[str_base..];

        Ok(PoiRecord {
            osm_id: OsmId::new(osm_type, osm_id_num),
            lon_micro,
            lat_micro,
            category,
            flags,
            name: read_interned_string(str_table, name_off)?,
            detail: read_interned_string(str_table, detail_off)?,
            opening_hours: read_interned_string(str_table, hours_off)?,
            website: read_interned_string(str_table, website_off)?,
            phone: read_interned_string(str_table, phone_off)?,
        })
    }

    /// Decodes all records in the tile.
    pub fn all_records(&self) -> Result<Vec<PoiRecord>> {
        let count = self.record_count();
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            out.push(self.read_record(i)?);
        }
        Ok(out)
    }
}

/// Computes the canonical BRouter CRC32 over header bytes `0..76` followed by `stored_payload`.
pub fn compute_bpoi_crc32(header_prefix_76: &[u8], stored_payload: &[u8]) -> u32 {
    let crc = crc32_update(0xffff_ffffu32, header_prefix_76);
    crc32_update(crc, stored_payload)
}

/// Encodes a `.bpoi` v1 binary tile deterministically (sorting records by cell, category,
/// element type, and OSM ID, deduplicating identical strings per tile, and computing CRC32).
pub fn encode_bpoi_tile(input: &BpoiTileInput) -> Result<(Vec<u8>, BpoiHeader)> {
    let mut keyed: Vec<(u16, &PoiRecord)> = Vec::with_capacity(input.records.len());
    for rec in &input.records {
        let Some(cell) = input.tile.cell_index_for_micro(rec.lon_micro, rec.lat_micro) else {
            return Err(PoiError::InvalidTile(format!(
                "record {} ({}, {}) lies outside tile {}",
                rec.osm_id, rec.lon_micro, rec.lat_micro, input.tile
            )));
        };
        keyed.push((cell, rec));
    }

    // Deterministic ordering: (cell, category, osm_type, osm_id)
    keyed.sort_unstable_by_key(|(cell, rec)| {
        (
            *cell,
            rec.category.to_u8(),
            rec.osm_id.el_type.to_u8(),
            rec.osm_id.id,
        )
    });

    // Reject duplicate OsmIds within a tile (callers must deduplicate globally first)
    for pair in keyed.windows(2) {
        if pair[0].1.osm_id == pair[1].1.osm_id {
            return Err(PoiError::InvalidTile(format!(
                "duplicate record {} in tile {}",
                pair[0].1.osm_id, input.tile
            )));
        }
    }

    let record_count = u32::try_from(keyed.len())
        .map_err(|_| PoiError::InvalidTile("record count exceeds u32::MAX".into()))?;

    let mut cell_counts = [0u32; TILE_CELL_COUNT];
    for &(cell, _) in &keyed {
        cell_counts[cell as usize] += 1;
    }
    let mut cell_offsets = Vec::with_capacity(CELL_OFFSETS_COUNT);
    let mut running = 0u32;
    cell_offsets.push(0);
    for count in cell_counts {
        running += count;
        cell_offsets.push(running);
    }

    let mut string_table = Vec::<u8>::new();
    let mut string_intern: HashMap<String, u32> = HashMap::new();
    let mut intern = |opt: Option<&str>| -> Result<u32> {
        let Some(s) = opt.filter(|s| !s.is_empty()) else {
            return Ok(STRING_ABSENT);
        };
        if let Some(&off) = string_intern.get(s) {
            return Ok(off);
        }
        let bytes = s.as_bytes();
        let len_u16 = u16::try_from(bytes.len()).map_err(|_| {
            PoiError::InvalidTile(format!("string exceeds 65535 bytes ({} bytes)", bytes.len()))
        })?;
        let offset = u32::try_from(string_table.len())
            .map_err(|_| PoiError::InvalidTile("string table exceeds u32::MAX bytes".into()))?;
        string_table.extend_from_slice(&len_u16.to_le_bytes());
        string_table.extend_from_slice(bytes);
        string_intern.insert(s.to_owned(), offset);
        Ok(offset)
    };

    let records_bytes_len = keyed
        .len()
        .checked_mul(BPOI_RECORD_WIDTH)
        .ok_or_else(|| PoiError::InvalidTile("record byte size overflow".into()))?;
    let mut record_buf = Vec::with_capacity(records_bytes_len);

    for &(_, rec) in &keyed {
        let name_off = intern(rec.name.as_deref())?;
        let detail_off = intern(rec.detail.as_deref())?;
        let hours_off = intern(rec.opening_hours.as_deref())?;
        let website_off = intern(rec.website.as_deref())?;
        let phone_off = intern(rec.phone.as_deref())?;

        record_buf.extend_from_slice(&rec.osm_id.id.to_le_bytes());
        record_buf.extend_from_slice(&rec.lon_micro.to_le_bytes());
        record_buf.extend_from_slice(&rec.lat_micro.to_le_bytes());
        record_buf.push(rec.osm_id.el_type.to_u8());
        record_buf.push(rec.category.to_u8());
        record_buf.extend_from_slice(&rec.flags.to_le_bytes());
        record_buf.extend_from_slice(&name_off.to_le_bytes());
        record_buf.extend_from_slice(&detail_off.to_le_bytes());
        record_buf.extend_from_slice(&hours_off.to_le_bytes());
        record_buf.extend_from_slice(&website_off.to_le_bytes());
        record_buf.extend_from_slice(&phone_off.to_le_bytes());
    }

    let uncompressed_len = PAYLOAD_PREFIX_BYTES
        .checked_add(record_buf.len())
        .and_then(|n| n.checked_add(string_table.len()))
        .ok_or_else(|| PoiError::InvalidTile("payload size overflow".into()))?;
    if uncompressed_len > MAX_DECODED_TILE_BYTES {
        return Err(PoiError::InvalidTile(format!(
            "uncompressed tile payload ({uncompressed_len} bytes) exceeds limit ({MAX_DECODED_TILE_BYTES})"
        )));
    }

    let mut raw_payload = Vec::with_capacity(uncompressed_len);
    raw_payload.extend_from_slice(input.coverage.as_bytes());
    for off in &cell_offsets {
        raw_payload.extend_from_slice(&off.to_le_bytes());
    }
    raw_payload.extend_from_slice(&record_buf);
    raw_payload.extend_from_slice(&string_table);

    let (flags, stored_payload) = if input.compress {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(6));
        enc.write_all(&raw_payload)
            .map_err(|e| PoiError::InvalidTile(format!("zlib encode error: {e}")))?;
        let compressed = enc
            .finish()
            .map_err(|e| PoiError::InvalidTile(format!("zlib finish error: {e}")))?;
        (BPOI_FLAG_ZLIB, compressed)
    } else {
        (0u32, raw_payload)
    };

    if stored_payload.len() > MAX_STORED_TILE_BYTES {
        return Err(PoiError::InvalidTile(format!(
            "stored tile payload ({} bytes) exceeds limit ({MAX_STORED_TILE_BYTES})",
            stored_payload.len()
        )));
    }

    let (west_micro, south_micro, east_micro, north_micro) = input.tile.bounds_micro();
    let schema_fingerprint = classification_schema_fingerprint();
    let string_table_len = u32::try_from(string_table.len())
        .map_err(|_| PoiError::InvalidTile("string table length exceeds u32".into()))?;
    let uncompressed_payload_len = u32::try_from(uncompressed_len)
        .map_err(|_| PoiError::InvalidTile("uncompressed length exceeds u32".into()))?;
    let stored_payload_len = u32::try_from(stored_payload.len())
        .map_err(|_| PoiError::InvalidTile("stored length exceeds u32".into()))?;

    let mut out = Vec::with_capacity(BPOI_HEADER_LEN + stored_payload.len());
    out.extend_from_slice(BPOI_MAGIC);
    out.extend_from_slice(&BPOI_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(BPOI_HEADER_LEN as u16).to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&CLASSIFICATION_SCHEMA_VERSION.to_le_bytes());
    out.extend_from_slice(&schema_fingerprint.to_le_bytes());
    out.extend_from_slice(&west_micro.to_le_bytes());
    out.extend_from_slice(&south_micro.to_le_bytes());
    out.extend_from_slice(&east_micro.to_le_bytes());
    out.extend_from_slice(&north_micro.to_le_bytes());
    out.extend_from_slice(&input.built_at.to_le_bytes());
    out.extend_from_slice(&input.source_timestamp.to_le_bytes());
    out.extend_from_slice(&record_count.to_le_bytes());
    out.extend_from_slice(&string_table_len.to_le_bytes());
    out.extend_from_slice(&uncompressed_payload_len.to_le_bytes());
    out.extend_from_slice(&stored_payload_len.to_le_bytes());
    out.extend_from_slice(&(TILE_GRID_DIM as u16).to_le_bytes());
    out.extend_from_slice(&(BPOI_RECORD_WIDTH as u16).to_le_bytes());
    debug_assert_eq!(out.len(), 76);

    let crc32 = compute_bpoi_crc32(&out[..76], &stored_payload);
    out.extend_from_slice(&crc32.to_le_bytes());
    out.extend_from_slice(&stored_payload);

    let header = BpoiHeader {
        format_version: BPOI_FORMAT_VERSION,
        header_len: BPOI_HEADER_LEN as u16,
        flags,
        schema_version: CLASSIFICATION_SCHEMA_VERSION,
        schema_fingerprint,
        west_micro,
        south_micro,
        east_micro,
        north_micro,
        built_at: input.built_at,
        source_timestamp: input.source_timestamp,
        record_count,
        string_table_len,
        uncompressed_payload_len,
        stored_payload_len,
        grid_dim: TILE_GRID_DIM as u16,
        record_width: BPOI_RECORD_WIDTH as u16,
        crc32,
    };
    Ok((out, header))
}

/// Parses and validates the 80-byte header and container-level CRC32 without decompressing the
/// payload.
pub fn verify_bpoi_container(bytes: &[u8]) -> Result<BpoiHeader> {
    if bytes.len() < BPOI_HEADER_LEN {
        return Err(PoiError::InvalidTile(format!(
            "tile too short ({} bytes, need at least {BPOI_HEADER_LEN})",
            bytes.len()
        )));
    }
    if bytes.len() > BPOI_HEADER_LEN + MAX_STORED_TILE_BYTES {
        return Err(PoiError::InvalidTile(format!(
            "tile exceeds max stored size ({} bytes)",
            bytes.len()
        )));
    }
    if &bytes[0..4] != BPOI_MAGIC {
        return Err(PoiError::InvalidTile("invalid .bpoi magic bytes".into()));
    }

    let format_version = read_u16_le(bytes, 4);
    let header_len = read_u16_le(bytes, 6);
    let flags = read_u32_le(bytes, 8);
    let schema_version = read_u32_le(bytes, 12);
    let schema_fingerprint = read_u64_le(bytes, 16);
    let west_micro = read_i32_le(bytes, 24);
    let south_micro = read_i32_le(bytes, 28);
    let east_micro = read_i32_le(bytes, 32);
    let north_micro = read_i32_le(bytes, 36);
    let built_at = read_u64_le(bytes, 40);
    let source_timestamp = read_u64_le(bytes, 48);
    let record_count = read_u32_le(bytes, 56);
    let string_table_len = read_u32_le(bytes, 60);
    let uncompressed_payload_len = read_u32_le(bytes, 64);
    let stored_payload_len = read_u32_le(bytes, 68);
    let grid_dim = read_u16_le(bytes, 72);
    let record_width = read_u16_le(bytes, 74);
    let crc32 = read_u32_le(bytes, 76);

    if format_version != BPOI_FORMAT_VERSION {
        return Err(PoiError::InvalidTile(format!(
            "unsupported format version {format_version}, expected {BPOI_FORMAT_VERSION}"
        )));
    }
    if usize::from(header_len) != BPOI_HEADER_LEN {
        return Err(PoiError::InvalidTile(format!(
            "unexpected header_len {header_len}, expected {BPOI_HEADER_LEN}"
        )));
    }
    if (flags & !BPOI_KNOWN_FLAGS) != 0 {
        return Err(PoiError::InvalidTile(format!(
            "unsupported header flags {flags:#010x}"
        )));
    }
    if usize::from(grid_dim) != TILE_GRID_DIM {
        return Err(PoiError::InvalidTile(format!(
            "unexpected grid_dim {grid_dim}, expected {TILE_GRID_DIM}"
        )));
    }
    if usize::from(record_width) != BPOI_RECORD_WIDTH {
        return Err(PoiError::InvalidTile(format!(
            "unexpected record_width {record_width}, expected {BPOI_RECORD_WIDTH}"
        )));
    }

    let expected_fp = classification_schema_fingerprint();
    if schema_version != CLASSIFICATION_SCHEMA_VERSION || schema_fingerprint != expected_fp {
        return Err(PoiError::IncompatibleSchema {
            expected_version: CLASSIFICATION_SCHEMA_VERSION,
            expected_fingerprint: expected_fp,
            actual_version: schema_version,
            actual_fingerprint: schema_fingerprint,
        });
    }

    let expected_file_len = BPOI_HEADER_LEN
        .checked_add(stored_payload_len as usize)
        .ok_or_else(|| PoiError::InvalidTile("stored_payload_len overflow".into()))?;
    if bytes.len() != expected_file_len {
        return Err(PoiError::InvalidTile(format!(
            "file length mismatch: header declares {expected_file_len} bytes, got {}",
            bytes.len()
        )));
    }

    if (uncompressed_payload_len as usize) > MAX_DECODED_TILE_BYTES {
        return Err(PoiError::InvalidTile(format!(
            "uncompressed payload length {uncompressed_payload_len} exceeds limit ({MAX_DECODED_TILE_BYTES})"
        )));
    }

    let expected_uncompressed = PAYLOAD_PREFIX_BYTES
        .checked_add((record_count as usize).saturating_mul(BPOI_RECORD_WIDTH))
        .and_then(|n| n.checked_add(string_table_len as usize))
        .ok_or_else(|| PoiError::InvalidTile("payload section length overflow".into()))?;
    if expected_uncompressed != uncompressed_payload_len as usize {
        return Err(PoiError::InvalidTile(format!(
            "uncompressed_payload_len {uncompressed_payload_len} does not match section sum {expected_uncompressed}"
        )));
    }

    let stored_payload = &bytes[BPOI_HEADER_LEN..];
    let computed_crc = compute_bpoi_crc32(&bytes[..76], stored_payload);
    if computed_crc != crc32 {
        return Err(PoiError::InvalidTile(format!(
            "CRC32 mismatch: expected {crc32:08x}, computed {computed_crc:08x}"
        )));
    }

    let header = BpoiHeader {
        format_version,
        header_len,
        flags,
        schema_version,
        schema_fingerprint,
        west_micro,
        south_micro,
        east_micro,
        north_micro,
        built_at,
        source_timestamp,
        record_count,
        string_table_len,
        uncompressed_payload_len,
        stored_payload_len,
        grid_dim,
        record_width,
        crc32,
    };
    let _ = header.tile_coord()?;
    Ok(header)
}

/// Decodes and validates a `.bpoi` v1 container.
///
/// Always validates container CRC32, decompression bounds, cell offset table monotonicity, and
/// record/string-table boundaries. When `deep_verify == true`, also checks every record's
/// coordinate ownership, cell placement, deterministic sort order, and UTF-8 string validity.
pub fn decode_bpoi_tile(bytes: &[u8], deep_verify: bool) -> Result<BpoiTile> {
    let header = verify_bpoi_container(bytes)?;
    let tile = header.tile_coord()?;
    let stored_payload = &bytes[BPOI_HEADER_LEN..];
    let expected_len = header.uncompressed_payload_len as usize;

    let payload = if header.is_zlib() {
        let mut dec = ZlibDecoder::new(stored_payload).take((expected_len as u64) + 1);
        let mut out = Vec::with_capacity(expected_len.min(1024 * 1024));
        dec.read_to_end(&mut out)
            .map_err(|e| PoiError::InvalidTile(format!("zlib decode error: {e}")))?;
        if out.len() != expected_len {
            return Err(PoiError::InvalidTile(format!(
                "decompressed payload length mismatch: expected {expected_len}, got {}",
                out.len()
            )));
        }
        out
    } else {
        if stored_payload.len() != expected_len {
            return Err(PoiError::InvalidTile(format!(
                "uncompressed payload length mismatch: expected {expected_len}, got {}",
                stored_payload.len()
            )));
        }
        stored_payload.to_vec()
    };

    let mut mask_bytes = [0u8; COVERAGE_MASK_BYTES];
    mask_bytes.copy_from_slice(&payload[..COVERAGE_MASK_BYTES]);
    let coverage = CoverageMask::from_bytes(mask_bytes);

    let mut cell_offsets = Vec::with_capacity(CELL_OFFSETS_COUNT);
    let mut prev = 0u32;
    for i in 0..CELL_OFFSETS_COUNT {
        let off = read_u32_le(&payload, COVERAGE_MASK_BYTES + i * 4);
        if i == 0 && off != 0 {
            return Err(PoiError::InvalidTile(format!(
                "cell_offsets[0] must be 0, got {off}"
            )));
        }
        if off < prev || off > header.record_count {
            return Err(PoiError::InvalidTile(format!(
                "non-monotonic or out-of-range cell_offsets[{i}]={off} (prev={prev}, count={})",
                header.record_count
            )));
        }
        cell_offsets.push(off);
        prev = off;
    }
    if prev != header.record_count {
        return Err(PoiError::InvalidTile(format!(
            "cell_offsets[1024] ({prev}) != record_count ({})",
            header.record_count
        )));
    }

    let bpoi_tile = BpoiTile {
        header,
        tile,
        coverage,
        cell_offsets,
        payload,
    };

    if deep_verify {
        verify_tile_deep(&bpoi_tile)?;
    }

    Ok(bpoi_tile)
}

fn verify_tile_deep(tile: &BpoiTile) -> Result<()> {
    for cell in 0..TILE_CELL_COUNT {
        let range = tile.cell_record_range(cell);
        let mut prev_key: Option<(u8, u8, u64)> = None;
        for idx in range {
            let rec = tile.read_record(idx)?;
            let actual_cell = tile
                .tile
                .cell_index_for_micro(rec.lon_micro, rec.lat_micro)
                .ok_or_else(|| {
                    PoiError::InvalidTile(format!(
                        "record {} coordinates ({}, {}) outside tile {}",
                        rec.osm_id, rec.lon_micro, rec.lat_micro, tile.tile
                    ))
                })?;
            if usize::from(actual_cell) != cell {
                return Err(PoiError::InvalidTile(format!(
                    "record {} placed in cell {cell}, expected cell {actual_cell}",
                    rec.osm_id
                )));
            }
            let key = (
                rec.category.to_u8(),
                rec.osm_id.el_type.to_u8(),
                rec.osm_id.id,
            );
            if let Some(prev) = prev_key
                && key <= prev
            {
                return Err(PoiError::InvalidTile(format!(
                    "records in cell {cell} are not strictly sorted by (category, osm_type, osm_id)"
                )));
            }
            prev_key = Some(key);
        }
    }
    Ok(())
}

fn read_interned_string(str_table: &[u8], offset: u32) -> Result<Option<String>> {
    if offset == STRING_ABSENT {
        return Ok(None);
    }
    let off = offset as usize;
    let len_bytes = str_table
        .get(off..off + 2)
        .ok_or_else(|| PoiError::InvalidTile(format!("string offset {off} out of bounds")))?;
    let len = u16::from_le_bytes([len_bytes[0], len_bytes[1]]) as usize;
    let raw = str_table.get(off + 2..off + 2 + len).ok_or_else(|| {
        PoiError::InvalidTile(format!("string slice {off}+2..+{len} exceeds string table"))
    })?;
    let s = std::str::from_utf8(raw)
        .map_err(|_| PoiError::InvalidTile(format!("invalid UTF-8 string at offset {off}")))?;
    Ok(Some(s.to_owned()))
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_i32_le(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

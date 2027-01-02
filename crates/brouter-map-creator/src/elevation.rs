//! DEM elevation raster decoders for BRouter `.bef` (SRTM/LiDAR MixCoder) and `.hgt` files
//! matching `ElevationRaster`, `ElevationRasterCoder`, `HgtReader`, and `PosUnifier`.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use brouter_util::FastBuildHasher;
use tracing::warn;

use crate::error::{MapCreatorError, Result};

/// Default memory budget for cached decoded elevation rasters (768 MiB).
///
/// Holds a full 1-arcsec 5°×5° `.bef` raster (~648 MB) or an entire 5°×5° grid of 25 SRTM1 `.hgt`
/// tiles (~648 MB) or ~250 SRTM3 `.hgt` tiles without thrashing or spiking to 5+ GB.
pub const DEFAULT_MAX_CACHE_BYTES: usize = 768 * 1024 * 1024;

/// Decoded elevation grid matching `btools.mapcreator.ElevationRaster`.
#[derive(Debug, Clone)]
pub struct ElevationRaster {
    pub ncols: i32,
    pub nrows: i32,
    pub halfcol: bool,
    pub xllcorner: f64,
    pub yllcorner: f64,
    pub cellsize: f64,
    pub no_data_value: i16,
    pub eval_array: Vec<i16>,
}

/// Fast slice-backed MixCoder bit-stream decoder matching `brouter_util::MixReader` bit-for-bit,
/// yielding entire `(value, rep_count)` runs to avoid per-cell bit/read/validation overhead.
struct MixSliceDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    b: u64,
    bits: u32,
    eof_bits_consumed: u32,
    last_value: i32,
    diff_shift: i32,
}

impl<'a> MixSliceDecoder<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            b: 0,
            bits: 0,
            eof_bits_consumed: 0,
            last_value: 0,
            diff_shift: 0,
        }
    }

    #[inline]
    fn fill_buffer(&mut self) {
        if self.bits < 32 {
            if self.pos + 4 <= self.data.len() {
                let word = u32::from_le_bytes([
                    self.data[self.pos],
                    self.data[self.pos + 1],
                    self.data[self.pos + 2],
                    self.data[self.pos + 3],
                ]);
                self.b |= u64::from(word) << self.bits;
                self.bits += 32;
                self.pos += 4;
            } else {
                while self.bits < 32 && self.pos < self.data.len() {
                    self.b |= u64::from(self.data[self.pos]) << self.bits;
                    self.pos += 1;
                    self.bits += 8;
                }
            }
        }
    }

    #[inline]
    fn decode_bit(&mut self) -> Result<bool> {
        if self.bits == 0 {
            self.fill_buffer();
            if self.bits == 0 {
                // Return a clear truncation error after at most 7 EOF zero-bit reads
                // (instead of padding forever until varint overflow); valid byte-alignment
                // padding lives inside the final byte.
                self.eof_bits_consumed += 1;
                if self.eof_bits_consumed > 7 {
                    return Err(MapCreatorError::InvalidData(
                        "truncated .bef elevation bitstream".into(),
                    ));
                }
                return Ok(false);
            }
        }
        let v = (self.b & 1) != 0;
        self.b >>= 1;
        self.bits -= 1;
        Ok(v)
    }

    #[inline]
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

    #[inline]
    fn decode_var_bits(&mut self) -> Result<u32> {
        let mut range = 0u32;
        for _ in 0..31 {
            if self.decode_bit()? {
                return Ok(range.wrapping_add(self.decode_bounded(range)?));
            }
            range = range.wrapping_mul(2).wrapping_add(1);
        }
        Err(MapCreatorError::InvalidData(
            "MixReader error: varint overflow".into(),
        ))
    }

    #[inline]
    fn next_run(&mut self) -> Result<(i16, usize)> {
        let negative = self.decode_bit()?;
        let d = (self.decode_var_bits()? as i32).wrapping_add(self.diff_shift);
        let rep_count = self.decode_var_bits()?.wrapping_add(1) as usize;
        self.last_value = if negative {
            self.last_value.wrapping_sub(d)
        } else {
            self.last_value.wrapping_add(d)
        };
        self.diff_shift = 1;
        let val = decode_bef_sample(self.last_value)?;
        Ok((val, rep_count))
    }
}

#[inline]
fn decode_bef_sample(code: i32) -> Result<i16> {
    if code == -1 {
        Ok(i16::MIN)
    } else if (0..=i32::from(i16::MAX)).contains(&code) {
        Ok(code as i16)
    } else if (i32::from(i16::MIN)..=-2).contains(&code) {
        Ok((code + 1) as i16)
    } else {
        Err(MapCreatorError::InvalidData(format!(
            ".bef sample code out of i16 range: {code}"
        )))
    }
}

impl ElevationRaster {
    /// Decodes a BRouter `.bef` elevation file (exact port of `ElevationRasterCoder.decodeRaster`).
    pub fn decode_bef(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 35 {
            return Err(MapCreatorError::InvalidData(
                "truncated .bef elevation header".into(),
            ));
        }
        let ncols = i32::from_be_bytes(bytes[0..4].try_into().unwrap());
        let nrows = i32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let halfcol = bytes[8] != 0;
        let xllcorner = f64::from_be_bytes(bytes[9..17].try_into().unwrap());
        let yllcorner = f64::from_be_bytes(bytes[17..25].try_into().unwrap());
        let cellsize = f64::from_be_bytes(bytes[25..33].try_into().unwrap());
        let no_data_value = i16::from_be_bytes(bytes[33..35].try_into().unwrap());

        if ncols <= 0 || nrows <= 0 {
            return Err(MapCreatorError::InvalidData(format!(
                "invalid .bef dimensions {ncols}x{nrows}"
            )));
        }
        if !cellsize.is_finite() || cellsize <= 0.0 {
            return Err(MapCreatorError::InvalidData(format!(
                "invalid .bef cellsize: {cellsize}"
            )));
        }
        let n_cols = ncols as usize;
        let n_rows = nrows as usize;
        let total = n_cols
            .checked_mul(n_rows)
            .ok_or_else(|| MapCreatorError::InvalidData("overflow in .bef raster size".into()))?;
        // Allow 1-arcsec 5°×5° rasters (18,001 × 18,001 = ~324M cells)
        if total > 400_000_000 {
            return Err(MapCreatorError::InvalidData(format!(
                "unreasonably large .bef raster: {total} cells"
            )));
        }

        let mut decoder = MixSliceDecoder::new(&bytes[35..]);
        let eval_array = if !halfcol {
            // Fast path: full-column raster fills contiguously by run length without double-writing.
            let mut arr = Vec::with_capacity(total);
            while arr.len() < total {
                let (val, run_len) = decoder.next_run()?;
                let take = (total - arr.len()).min(run_len);
                arr.resize(arr.len() + take, val);
            }
            arr
        } else {
            let mut arr = vec![i16::MIN; total];
            let mut run_val = i16::MIN;
            let mut run_rem = 0usize;
            for row in 0..n_rows {
                let row_slice = &mut arr[row * n_cols..(row + 1) * n_cols];
                let mut col = 0usize;
                while col < n_cols {
                    if run_rem == 0 {
                        let (val, count) = decoder.next_run()?;
                        run_val = val;
                        run_rem = count;
                    }
                    let samples_left_in_row = (n_cols - col).div_ceil(2);
                    let take = samples_left_in_row.min(run_rem);
                    for _ in 0..take {
                        row_slice[col] = run_val;
                        col += 2;
                    }
                    run_rem -= take;
                }
                let mut col = 1usize;
                while col + 1 < n_cols {
                    let l = i32::from(row_slice[col - 1]);
                    let r = i32::from(row_slice[col + 1]);
                    row_slice[col] = if l > -32_766 && r > -32_766 {
                        ((l + r) / 2) as i16
                    } else {
                        i16::MIN
                    };
                    col += 2;
                }
                if n_cols.is_multiple_of(2) && n_cols >= 2 {
                    row_slice[n_cols - 1] = row_slice[n_cols - 2];
                }
            }
            arr
        };

        Ok(Self {
            ncols,
            nrows,
            halfcol,
            xllcorner,
            yllcorner,
            cellsize,
            no_data_value,
            eval_array,
        })
    }

    /// Decodes a standard SRTM `.hgt` file (1201×1201 SRTM3 or 3601×3601 SRTM1).
    pub fn decode_hgt(bytes: &[u8], lat_deg: i32, lon_deg: i32) -> Result<Self> {
        let n = match bytes.len() {
            2_884_802 => 1201i32,  // 1201 * 1201 * 2 (SRTM3)
            25_934_402 => 3601i32, // 3601 * 3601 * 2 (SRTM1)
            other => {
                return Err(MapCreatorError::InvalidData(format!(
                    "unexpected .hgt file size: {other} bytes"
                )));
            }
        };
        let eval_array: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| {
                let v = i16::from_be_bytes(chunk);
                if v == -32_767 { i16::MIN } else { v }
            })
            .collect();
        let inv_cellsize = f64::from(n - 1);
        let cellsize = 1.0 / inv_cellsize;
        Ok(Self {
            ncols: n,
            nrows: n,
            halfcol: false,
            xllcorner: f64::from(lon_deg) - cellsize * 0.5,
            yllcorner: f64::from(lat_deg) - cellsize * 0.5,
            cellsize,
            no_data_value: i16::MIN,
            eval_array,
        })
    }

    /// Approximate heap memory footprint of this raster in bytes.
    #[inline]
    pub fn byte_size(&self) -> usize {
        self.eval_array.len() * std::mem::size_of::<i16>()
    }

    /// Bilinear elevation lookup returning BRouter's quarter-meter `selev` (`i16::MIN` if missing)
    /// (exact port of `ElevationRaster.getElevation`).
    pub fn get_elevation(&self, ilon: i32, ilat: i32) -> i16 {
        let lon = f64::from(ilon) / 1_000_000.0 - 180.0;
        let lat = f64::from(ilat) / 1_000_000.0 - 90.0;

        let dcol = (lon - self.xllcorner) / self.cellsize - 0.5;
        let drow = (lat - self.yllcorner) / self.cellsize - 0.5;
        let mut row = drow.floor() as i32;
        let mut col = dcol.floor() as i32;
        if col < 0 {
            col = 0;
        }
        if col >= self.ncols - 1 {
            col = self.ncols - 2;
        }
        if row < 0 {
            row = 0;
        }
        if row >= self.nrows - 1 {
            row = self.nrows - 2;
        }
        if col < 0 || row < 0 {
            return i16::MIN;
        }
        let wrow = (drow - f64::from(row)).clamp(0.0, 1.0);
        let wcol = (dcol - f64::from(col)).clamp(0.0, 1.0);

        let (Some(e00), Some(e01), Some(e10), Some(e11)) = (
            self.get(row, col),
            self.get(row, col + 1),
            self.get(row + 1, col),
            self.get(row + 1, col + 1),
        ) else {
            return i16::MIN;
        };

        let eval = (1.0 - wrow) * (1.0 - wcol) * e00
            + (1.0 - wrow) * wcol * e01
            + wrow * (1.0 - wcol) * e10
            + wrow * wcol * e11;

        if eval < -1000.0 {
            i16::MIN
        } else {
            (eval * 4.0) as i16
        }
    }

    #[inline]
    fn get(&self, r: i32, c: i32) -> Option<f64> {
        let stride = self.ncols as usize;
        let row_idx = (self.nrows - 1 - r) as usize;
        let e = self.eval_array[row_idx * stride + c as usize];
        if e == i16::MIN || e <= -32_766 {
            None
        } else {
            Some(f64::from(e))
        }
    }
}

/// Zero-allocation raster cache key distinguishing 5°×5° SRTM `.bef` tiles and 1°×1° `.hgt` tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RasterKey {
    Srtm(i32, i32),
    Hgt(i32, i32),
}

#[derive(Debug)]
struct CacheEntry {
    raster: Option<Arc<ElevationRaster>>,
    bytes: usize,
    last_used: u64,
}

/// Caching DEM provider supporting `.bef` (primary + fallback dirs) and `.hgt` tiles
/// with zero-allocation keys and a byte-budgeted LRU eviction policy.
#[derive(Debug)]
pub struct ElevationProvider {
    primary_dir: Option<PathBuf>,
    fallback_dir: Option<PathBuf>,
    cache: HashMap<RasterKey, CacheEntry, FastBuildHasher>,
    cached_bytes: usize,
    max_cache_bytes: usize,
    access_tick: u64,
    read_buf: Vec<u8>,
    last_srtm: Option<(RasterKey, Option<Arc<ElevationRaster>>)>,
    /// Last resolved resolution type (`1` for 1-arcsec `nrows > 6001`, `3` for 3-arcsec).
    pub last_elevation_type: u8,
}

impl ElevationProvider {
    pub fn new(primary_dir: Option<PathBuf>, fallback_dir: Option<PathBuf>) -> Self {
        Self::with_max_cache_bytes(primary_dir, fallback_dir, DEFAULT_MAX_CACHE_BYTES)
    }

    pub fn with_max_cache_bytes(
        primary_dir: Option<PathBuf>,
        fallback_dir: Option<PathBuf>,
        max_cache_bytes: usize,
    ) -> Self {
        Self {
            primary_dir,
            fallback_dir,
            cache: HashMap::with_hasher(FastBuildHasher),
            cached_bytes: 0,
            max_cache_bytes,
            access_tick: 0,
            read_buf: Vec::new(),
            last_srtm: None,
            last_elevation_type: 3,
        }
    }

    /// Returns whether any DEM directory is configured.
    #[inline]
    pub fn has_dirs(&self) -> bool {
        self.primary_dir.is_some() || self.fallback_dir.is_some()
    }

    #[inline]
    pub(crate) fn dirs(&self) -> (Option<&Path>, Option<&Path>) {
        (self.primary_dir.as_deref(), self.fallback_dir.as_deref())
    }

    /// Returns total decoded raster bytes currently resident in the LRU cache.
    #[inline]
    pub fn cached_bytes(&self) -> usize {
        self.cached_bytes
    }

    #[inline]
    pub(crate) fn get_cached(&mut self, key: RasterKey) -> Option<Option<Arc<ElevationRaster>>> {
        if let Some(entry) = self.cache.get_mut(&key) {
            self.access_tick += 1;
            entry.last_used = self.access_tick;
            Some(entry.raster.clone())
        } else {
            None
        }
    }

    pub(crate) fn insert_cached(&mut self, key: RasterKey, raster: Option<Arc<ElevationRaster>>) {
        // Remove previous entry if replacing (e.g. concurrent load race across parallel workers).
        if let Some(old) = self.cache.remove(&key) {
            self.cached_bytes = self.cached_bytes.saturating_sub(old.bytes);
        }

        let new_bytes = raster.as_ref().map_or(0, |r| r.byte_size());
        if new_bytes > 0 {
            while self.cached_bytes + new_bytes > self.max_cache_bytes {
                let Some(evict_key) = self
                    .cache
                    .iter()
                    .filter(|(_, e)| e.bytes > 0)
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(&k, _)| k)
                else {
                    break;
                };
                if let Some(evicted) = self.cache.remove(&evict_key) {
                    self.cached_bytes = self.cached_bytes.saturating_sub(evicted.bytes);
                }
                if self
                    .last_srtm
                    .as_ref()
                    .is_some_and(|(k, _)| *k == evict_key)
                {
                    self.last_srtm = None;
                }
            }
        }

        self.access_tick += 1;
        self.cached_bytes += new_bytes;
        self.cache.insert(
            key,
            CacheEntry {
                raster,
                bytes: new_bytes,
                last_used: self.access_tick,
            },
        );
    }

    /// Generates `srtm_XX_YY` tile indices matching `PosUnifier.srtmForNode`.
    #[inline]
    pub fn srtm_tile_indices(ilon: i32, ilat: i32) -> (i32, i32) {
        let srtm_lon_idx = (ilon + 5_000_000) / 5_000_000;
        let srtm_lat_idx = (654_999_999 - ilat) / 5_000_000 - 100;
        (srtm_lon_idx, srtm_lat_idx)
    }

    /// Generates `(lat_deg, lon_deg)` 1°×1° HGT tile indices in pure integer math.
    #[inline]
    pub(crate) fn hgt_tile_indices(ilon: i32, ilat: i32) -> (i32, i32) {
        let lon_deg = (ilon - 180_000_000).div_euclid(1_000_000);
        let lat_deg = (ilat - 90_000_000).div_euclid(1_000_000);
        (lat_deg, lon_deg)
    }

    pub fn srtm_filename(srtm_lon_idx: i32, srtm_lat_idx: i32) -> String {
        format!("srtm_{srtm_lon_idx:02}_{srtm_lat_idx:02}")
    }

    fn hgt_filename_from_deg(lat_deg: i32, lon_deg: i32) -> String {
        let lat_pref = if lat_deg < 0 { 'S' } else { 'N' };
        let lon_pref = if lon_deg < 0 { 'W' } else { 'E' };
        format!(
            "{lat_pref}{:02}{lon_pref}{:03}",
            lat_deg.unsigned_abs(),
            lon_deg.unsigned_abs()
        )
    }

    #[inline]
    pub(crate) fn elevation_type_for(key: RasterKey, raster: &ElevationRaster) -> u8 {
        match key {
            RasterKey::Srtm(_, _) => {
                if raster.nrows > 6001 {
                    1
                } else {
                    3
                }
            }
            RasterKey::Hgt(_, _) => {
                if raster.nrows >= 3601 {
                    1
                } else {
                    3
                }
            }
        }
    }

    /// Looks up quarter-meter elevation `selev` for `(ilon, ilat)`, loading rasters lazily.
    pub fn get_elevation(&mut self, ilon: i32, ilat: i32) -> i16 {
        if !self.has_dirs() {
            return i16::MIN;
        }
        let (sx, sy) = Self::srtm_tile_indices(ilon, ilat);
        let srtm_key = RasterKey::Srtm(sx, sy);

        // Hot single-slot check for consecutive queries within the same 5°×5° SRTM tile
        if let Some((last_key, ref last_raster)) = self.last_srtm
            && last_key == srtm_key
        {
            if let Some(r) = last_raster {
                self.last_elevation_type = Self::elevation_type_for(srtm_key, r);
                return r.get_elevation(ilon, ilat);
            }
        } else {
            let raster = match self.get_cached(srtm_key) {
                Some(cached) => cached,
                None => {
                    let loaded = Self::load_key_with_buf(
                        self.primary_dir.as_deref(),
                        self.fallback_dir.as_deref(),
                        srtm_key,
                        &mut self.read_buf,
                    )
                    .map(Arc::new);
                    self.insert_cached(srtm_key, loaded.clone());
                    loaded
                }
            };
            self.last_srtm = Some((srtm_key, raster.clone()));
            if let Some(r) = raster {
                self.last_elevation_type = Self::elevation_type_for(srtm_key, &r);
                return r.get_elevation(ilon, ilat);
            }
        }

        // Try .hgt fallback if no .bef matched
        let (lat_deg, lon_deg) = Self::hgt_tile_indices(ilon, ilat);
        let hgt_key = RasterKey::Hgt(lat_deg, lon_deg);
        let hgt_raster = match self.get_cached(hgt_key) {
            Some(cached) => cached,
            None => {
                let loaded = Self::load_key_with_buf(
                    self.primary_dir.as_deref(),
                    self.fallback_dir.as_deref(),
                    hgt_key,
                    &mut self.read_buf,
                )
                .map(Arc::new);
                self.insert_cached(hgt_key, loaded.clone());
                loaded
            }
        };
        if let Some(r) = hgt_raster {
            self.last_elevation_type = Self::elevation_type_for(hgt_key, &r);
            return r.get_elevation(ilon, ilat);
        }

        i16::MIN
    }

    pub(crate) fn load_key_with_buf(
        primary_dir: Option<&Path>,
        fallback_dir: Option<&Path>,
        key: RasterKey,
        read_buf: &mut Vec<u8>,
    ) -> Option<ElevationRaster> {
        match key {
            RasterKey::Srtm(sx, sy) => {
                let filename = format!("{}.bef", Self::srtm_filename(sx, sy));
                Self::load_raster_with_buf(
                    primary_dir,
                    fallback_dir,
                    &filename,
                    read_buf,
                    ElevationRaster::decode_bef,
                )
            }
            RasterKey::Hgt(lat_deg, lon_deg) => {
                let filename = format!("{}.hgt", Self::hgt_filename_from_deg(lat_deg, lon_deg));
                Self::load_raster_with_buf(primary_dir, fallback_dir, &filename, read_buf, |b| {
                    ElevationRaster::decode_hgt(b, lat_deg, lon_deg)
                })
            }
        }
    }

    fn load_raster_with_buf(
        primary_dir: Option<&Path>,
        fallback_dir: Option<&Path>,
        filename: &str,
        read_buf: &mut Vec<u8>,
        decode: impl Fn(&[u8]) -> Result<ElevationRaster>,
    ) -> Option<ElevationRaster> {
        for dir in [primary_dir, fallback_dir].into_iter().flatten() {
            let path = dir.join(filename);
            let mut file = match File::open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    warn!(file = %path.display(), error = %e, "failed to open DEM raster");
                    continue;
                }
            };
            read_buf.clear();
            if let Ok(meta) = file.metadata() {
                if !meta.is_file() {
                    continue;
                }
                let len = meta.len() as usize;
                if read_buf.capacity() < len {
                    read_buf.reserve(len - read_buf.len());
                }
            }
            match file.read_to_end(read_buf) {
                Ok(_) => match decode(read_buf) {
                    Ok(raster) => return Some(raster),
                    Err(e) => {
                        warn!(file = %path.display(), error = %e, "failed to decode DEM raster");
                    }
                },
                Err(e) => {
                    warn!(file = %path.display(), error = %e, "failed to read DEM raster");
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_util::{MixReader, RawCoord};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn decode_dreieich_bef_tiles() {
        let mut provider =
            ElevationProvider::new(Some(PathBuf::from("../../fixtures/map-creator")), None);
        // Dreieich coordinates around (8.720897, 50.002515) & (8.723658, 49.997510)
        let c1 = RawCoord::from_lon_lat(8.720897, 50.002515);
        let c2 = RawCoord::from_lon_lat(8.723658, 49.997510);
        let e1 = provider.get_elevation(c1.ilon, c1.ilat);
        let e2 = provider.get_elevation(c2.ilon, c2.ilat);
        assert_ne!(e1, i16::MIN, "should decode srtm_38_02.bef");
        assert_ne!(e2, i16::MIN, "should decode srtm_38_03.bef");
        // Golden testtrack0.gpx has Dreieich around 155m - 175m elevation
        let m1 = f64::from(e1) / 4.0;
        let m2 = f64::from(e2) / 4.0;
        assert!((120.0..=220.0).contains(&m1), "unexpected elev m1={m1}");
        assert!((120.0..=220.0).contains(&m2), "unexpected elev m2={m2}");
    }

    #[test]
    fn mix_slice_decoder_matches_mix_reader_on_dreieich_bef() {
        let bytes = fs::read("../../fixtures/map-creator/srtm_38_02.bef").unwrap();
        let raster = ElevationRaster::decode_bef(&bytes).unwrap();
        let mut ref_reader = MixReader::new(&bytes[35..]);
        // Spot-check first 20,000 samples against MixReader
        for (i, &actual) in raster.eval_array.iter().take(20_000).enumerate() {
            let code = ref_reader.read_mixed().unwrap();
            let expected = decode_bef_sample(code).unwrap();
            assert_eq!(actual, expected, "mismatch at sample {i}");
        }
    }

    #[test]
    fn byte_budgeted_lru_evicts_least_recently_used() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("brouter_elev_lru_{nonce}"));
        fs::create_dir_all(&dir).unwrap();

        // Create 3 tiny 2x2 .bef files (8 bytes per decoded eval_array)
        let make_tile = |name: &str, elev: u32| {
            let mut w = brouter_util::BitWriter::with_capacity(16);
            w.encode_bit(false);
            w.encode_var_bits(elev);
            w.encode_var_bits(3); // 4 cells
            let mut bytes = make_bef_header(2, 2, false, 1.0);
            bytes.extend_from_slice(&w.finish());
            fs::write(dir.join(format!("{name}.bef")), bytes).unwrap();
        };
        // srtm_37_02, srtm_38_02, srtm_39_02
        make_tile("srtm_37_02", 100);
        make_tile("srtm_38_02", 200);
        make_tile("srtm_39_02", 300);

        // Budget fits at most 2 rasters (2 * 8 = 16 bytes)
        let mut provider = ElevationProvider::with_max_cache_bytes(Some(dir.clone()), None, 16);

        let k1 = RasterKey::Srtm(37, 2);
        let k2 = RasterKey::Srtm(38, 2);
        let k3 = RasterKey::Srtm(39, 2);

        let r1 = Arc::new(
            ElevationProvider::load_key_with_buf(Some(&dir), None, k1, &mut Vec::new()).unwrap(),
        );
        let r2 = Arc::new(
            ElevationProvider::load_key_with_buf(Some(&dir), None, k2, &mut Vec::new()).unwrap(),
        );
        let r3 = Arc::new(
            ElevationProvider::load_key_with_buf(Some(&dir), None, k3, &mut Vec::new()).unwrap(),
        );

        provider.insert_cached(k1, Some(r1));
        provider.insert_cached(k2, Some(r2));
        assert_eq!(provider.cached_bytes(), 16);

        // Touch k1 so k2 becomes least recently used
        assert!(provider.get_cached(k1).is_some());

        // Insert k3 -> must evict k2 (not k1!)
        provider.insert_cached(k3, Some(r3));
        assert_eq!(provider.cached_bytes(), 16);
        assert!(provider.get_cached(k1).is_some(), "k1 should remain cached");
        assert!(
            provider.get_cached(k2).is_none(),
            "k2 should have been evicted"
        );
        assert!(provider.get_cached(k3).is_some(), "k3 should be cached");

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_bef_header(ncols: i32, nrows: i32, halfcol: bool, cellsize: f64) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(64);
        bytes.extend_from_slice(&ncols.to_be_bytes());
        bytes.extend_from_slice(&nrows.to_be_bytes());
        bytes.push(u8::from(halfcol));
        bytes.extend_from_slice(&0.0f64.to_be_bytes()); // xllcorner
        bytes.extend_from_slice(&0.0f64.to_be_bytes()); // yllcorner
        bytes.extend_from_slice(&cellsize.to_be_bytes());
        bytes.extend_from_slice(&i16::MIN.to_be_bytes());
        bytes
    }

    #[test]
    fn grid_boundary_preserves_missing_west_sample() {
        let mut raster = ElevationRaster::decode_hgt(&vec![0; 2_884_802], 0, 0).unwrap();
        // Division rounds the column just below 75. A reciprocal multiply would
        // select the next cell and silently bypass the missing sample at 74.
        raster.eval_array[1200 * 1201 + 74] = i16::MIN;
        assert_eq!(raster.get_elevation(180_062_500, 90_000_000), i16::MIN);
    }

    #[test]
    fn decode_bef_rejects_invalid_cellsize() {
        for bad in [0.0, -0.001, f64::NAN, f64::INFINITY] {
            let bytes = make_bef_header(2, 2, false, bad);
            assert!(
                ElevationRaster::decode_bef(&bytes).is_err(),
                "expected error for cellsize={bad}"
            );
        }
    }

    #[test]
    fn decode_bef_halfcol_even_ncols_populates_last_column() {
        // Encode constant sample value 100 repeated 4 times (2 rows x 2 sampled cols for ncols=4, halfcol=true)
        let mut w = brouter_util::BitWriter::with_capacity(16);
        w.encode_bit(false); // positive sign
        w.encode_var_bits(100); // d = 100
        w.encode_var_bits(3); // rep_count = 3 + 1 = 4
        let mut bytes = make_bef_header(4, 2, true, 0.001);
        bytes.extend_from_slice(&w.finish());

        let raster = ElevationRaster::decode_bef(&bytes).expect("decode halfcol even ncols");
        assert_eq!(raster.eval_array, vec![100; 8]);
    }

    #[test]
    fn decode_bef_rejects_out_of_i16_sample() {
        let mut w = brouter_util::BitWriter::with_capacity(16);
        w.encode_bit(false); // positive sign
        w.encode_var_bits(40_000); // > i16::MAX
        w.encode_var_bits(0); // rep_count = 1
        let mut bytes = make_bef_header(1, 1, false, 0.001);
        bytes.extend_from_slice(&w.finish());
        assert!(ElevationRaster::decode_bef(&bytes).is_err());
    }

    #[test]
    fn decode_bef_rejects_negative_sentinel_collision() {
        let mut w = brouter_util::BitWriter::with_capacity(16);
        w.encode_bit(true); // negative sign
        w.encode_var_bits(32_769); // code == -32_769 -> adjusted == i16::MIN (nodata sentinel)
        w.encode_var_bits(0); // rep_count = 1
        let mut bytes = make_bef_header(1, 1, false, 0.001);
        bytes.extend_from_slice(&w.finish());
        assert!(ElevationRaster::decode_bef(&bytes).is_err());
    }

    #[test]
    fn decode_bef_rejects_truncated_bitstream() {
        let bytes = fs::read("../../fixtures/map-creator/srtm_38_02.bef").unwrap();
        assert!(ElevationRaster::decode_bef(&bytes).is_ok());
        // Truncate inside the MixCoder payload so decoder runs past EOF.
        let truncated = &bytes[..bytes.len() - 10];
        let err = ElevationRaster::decode_bef(truncated)
            .expect_err("truncated .bef bitstream must fail");
        assert!(
            err.to_string().contains("truncated"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn hgt_tile_indices_match_floor_across_hemispheres() {
        for (lon, lat, exp_lat, exp_lon) in [
            (8.72, 50.002, 50, 8),
            (0.0, 0.0, 0, 0),
            (-0.5, -0.5, -1, -1),
            (-1.0, -1.0, -1, -1),
            (-180.0, -90.0, -90, -180),
        ] {
            let c = RawCoord::from_lon_lat(lon, lat);
            assert_eq!(
                ElevationProvider::hgt_tile_indices(c.ilon, c.ilat),
                (exp_lat, exp_lon),
                "lon={lon}, lat={lat}"
            );
        }
    }
}

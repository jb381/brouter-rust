//! DEM elevation raster decoders for BRouter `.bef` (SRTM/LiDAR MixCoder) and `.hgt` files
//! matching `ElevationRaster`, `ElevationRasterCoder`, `HgtReader`, and `PosUnifier`.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;

use brouter_util::MixReader;
use tracing::warn;

use crate::error::{MapCreatorError, Result};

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

        let col_step = if halfcol { 2 } else { 1 };
        let mut reader = MixReader::new(&bytes[35..]);
        let mut eval_array = vec![i16::MIN; total];
        for row in 0..n_rows {
            let row_off = row * n_cols;
            let mut col = 0;
            while col < n_cols {
                let code = reader
                    .read_mixed()
                    .map_err(|e| MapCreatorError::InvalidData(format!("MixReader error: {e}")))?;
                let val = if code == -1 {
                    i16::MIN
                } else if code < 0 {
                    let adjusted = code.checked_add(1).ok_or_else(|| {
                        MapCreatorError::InvalidData(format!(
                            ".bef sample code out of i16 range: {code}"
                        ))
                    })?;
                    if adjusted == i32::from(i16::MIN) {
                        return Err(MapCreatorError::InvalidData(format!(
                            ".bef sample code out of i16 range: {code}"
                        )));
                    }
                    i16::try_from(adjusted).map_err(|_| {
                        MapCreatorError::InvalidData(format!(
                            ".bef sample code out of i16 range: {code}"
                        ))
                    })?
                } else {
                    i16::try_from(code).map_err(|_| {
                        MapCreatorError::InvalidData(format!(
                            ".bef sample code out of i16 range: {code}"
                        ))
                    })?
                };
                eval_array[row_off + col] = val;
                col += col_step;
            }
            if halfcol {
                let mut col = 1;
                while col + 1 < n_cols {
                    let l = i32::from(eval_array[row_off + col - 1]);
                    let r = i32::from(eval_array[row_off + col + 1]);
                    eval_array[row_off + col] = if l > -32_766 && r > -32_766 {
                        ((l + r) / 2) as i16
                    } else {
                        i16::MIN
                    };
                    col += 2;
                }
                if n_cols.is_multiple_of(2) && n_cols >= 2 {
                    eval_array[row_off + n_cols - 1] = eval_array[row_off + n_cols - 2];
                }
            }
        }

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
        let total = (n as usize) * (n as usize);
        let mut eval_array = Vec::with_capacity(total);
        for chunk in bytes.as_chunks::<2>().0 {
            let v = i16::from_be_bytes([chunk[0], chunk[1]]);
            eval_array.push(if v == -32_767 { i16::MIN } else { v });
        }
        let cellsize = 1.0 / f64::from(n - 1);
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

const MAX_CACHED_RASTERS: usize = 8;

/// Caching DEM provider supporting `.bef` (primary + fallback dirs) and `.hgt` tiles.
#[derive(Debug)]
pub struct ElevationProvider {
    primary_dir: Option<PathBuf>,
    fallback_dir: Option<PathBuf>,
    cache: HashMap<String, Option<ElevationRaster>>,
    loaded_order: VecDeque<String>,
    last_key: Option<(i32, i32)>,
    last_name: Option<String>,
    /// Last resolved resolution type (`1` for 1-arcsec `nrows > 6001`, `3` for 3-arcsec).
    pub last_elevation_type: u8,
}

impl ElevationProvider {
    pub fn new(primary_dir: Option<PathBuf>, fallback_dir: Option<PathBuf>) -> Self {
        Self {
            primary_dir,
            fallback_dir,
            cache: HashMap::new(),
            loaded_order: VecDeque::new(),
            last_key: None,
            last_name: None,
            last_elevation_type: 3,
        }
    }

    fn insert_cache(&mut self, name: String, raster: Option<ElevationRaster>) {
        if raster.is_some() {
            while self.loaded_order.len() >= MAX_CACHED_RASTERS {
                if let Some(old) = self.loaded_order.pop_front() {
                    self.cache.remove(&old);
                }
            }
            self.loaded_order.push_back(name.clone());
        }
        self.cache.insert(name, raster);
    }

    /// Generates `srtm_XX_YY` filename matching `PosUnifier.srtmForNode`.
    pub fn srtm_tile_indices(ilon: i32, ilat: i32) -> (i32, i32) {
        let srtm_lon_idx = (ilon + 5_000_000) / 5_000_000;
        let srtm_lat_idx = (654_999_999 - ilat) / 5_000_000 - 100;
        (srtm_lon_idx, srtm_lat_idx)
    }

    pub fn srtm_filename(srtm_lon_idx: i32, srtm_lat_idx: i32) -> String {
        format!("srtm_{srtm_lon_idx:02}_{srtm_lat_idx:02}")
    }

    pub fn hgt_filename(ilon: i32, ilat: i32) -> (String, i32, i32) {
        let lon = (f64::from(ilon) - 180_000_000.0) / 1_000_000.0;
        let lat = (f64::from(ilat) - 90_000_000.0) / 1_000_000.0;
        let lat_deg = lat.floor() as i32;
        let lon_deg = lon.floor() as i32;
        let lat_pref = if lat_deg < 0 { 'S' } else { 'N' };
        let lon_pref = if lon_deg < 0 { 'W' } else { 'E' };
        let name = format!(
            "{lat_pref}{:02}{lon_pref}{:03}",
            lat_deg.unsigned_abs(),
            lon_deg.unsigned_abs()
        );
        (name, lat_deg, lon_deg)
    }

    /// Looks up quarter-meter elevation `selev` for `(ilon, ilat)`, loading rasters lazily.
    pub fn get_elevation(&mut self, ilon: i32, ilat: i32) -> i16 {
        if self.primary_dir.is_none() && self.fallback_dir.is_none() {
            return i16::MIN;
        }
        let key = Self::srtm_tile_indices(ilon, ilat);
        let name = if self.last_key == Some(key) {
            self.last_name.clone().unwrap()
        } else {
            let n = Self::srtm_filename(key.0, key.1);
            self.last_key = Some(key);
            self.last_name = Some(n.clone());
            n
        };

        if !self.cache.contains_key(&name) {
            let raster = self.load_bef(&name);
            if let Some(r) = &raster {
                self.last_elevation_type = if r.nrows > 6001 { 1 } else { 3 };
            }
            self.insert_cache(name.clone(), raster);
        }

        if let Some(Some(r)) = self.cache.get(&name) {
            self.last_elevation_type = if r.nrows > 6001 { 1 } else { 3 };
            return r.get_elevation(ilon, ilat);
        }

        // Try .hgt fallback if no .bef matched
        let (hgt_name, lat_deg, lon_deg) = Self::hgt_filename(ilon, ilat);
        if !self.cache.contains_key(&hgt_name) {
            let raster = self.load_hgt(&hgt_name, lat_deg, lon_deg);
            self.insert_cache(hgt_name.clone(), raster);
        }
        if let Some(Some(r)) = self.cache.get(&hgt_name) {
            self.last_elevation_type = if r.nrows >= 3601 { 1 } else { 3 };
            return r.get_elevation(ilon, ilat);
        }

        i16::MIN
    }

    fn load_raster(
        &self,
        filename: &str,
        decode: impl Fn(&[u8]) -> Result<ElevationRaster>,
    ) -> Option<ElevationRaster> {
        for dir in [self.primary_dir.as_deref(), self.fallback_dir.as_deref()]
            .into_iter()
            .flatten()
        {
            let path = dir.join(filename);
            if !path.is_file() {
                continue;
            }
            match fs::read(&path) {
                Ok(bytes) => match decode(&bytes) {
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

    fn load_bef(&self, base_name: &str) -> Option<ElevationRaster> {
        self.load_raster(&format!("{base_name}.bef"), ElevationRaster::decode_bef)
    }

    fn load_hgt(&self, base_name: &str, lat_deg: i32, lon_deg: i32) -> Option<ElevationRaster> {
        self.load_raster(&format!("{base_name}.hgt"), |b| {
            ElevationRaster::decode_hgt(b, lat_deg, lon_deg)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brouter_util::RawCoord;

    #[test]
    fn decode_dreieich_bef_tiles() {
        let mut provider = ElevationProvider::new(
            Some(PathBuf::from("../../fixtures/map-creator")),
            None,
        );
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
}

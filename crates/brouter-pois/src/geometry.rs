//! Geographic tile coordinates (1°×1°), 32×32 spatial sub-grid, coverage bitmasks,
//! route projection, and corridor cell enumeration.

use std::collections::{BTreeMap, BinaryHeap};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{PoiError, Result};
use crate::model::{MapBounds, RouteSample};

/// Microdegrees per degree (`1_000_000`).
pub const MICRO_DEG_PER_DEG: i32 = 1_000_000;
/// Sub-grid dimension along each axis of a 1°×1° tile (`32 × 32 = 1,024` cells).
/// Matches BRouter's 1/32° routing micro-tile resolution (`31,250` microdegrees).
pub const TILE_GRID_DIM: usize = 32;
/// Total sub-cells per 1°×1° tile.
pub const TILE_CELL_COUNT: usize = TILE_GRID_DIM * TILE_GRID_DIM;
/// Width/height of one sub-cell in microdegrees (`1_000_000 / 32 = 31_250`).
pub const CELL_SIZE_MICRO: i32 = MICRO_DEG_PER_DEG / (TILE_GRID_DIM as i32);
/// Number of bytes in a 1024-bit sub-cell coverage mask.
pub const COVERAGE_MASK_BYTES: usize = TILE_CELL_COUNT / 8;

/// 1°×1° POI tile coordinate identified by its southwest integer degree corner.
///
/// Ownership is half-open `[lon_deg, lon_deg + 1) × [lat_deg, lat_deg + 1)`, with world boundaries
/// `lon = +180°` clamped into `lon_deg = 179` and `lat = +90°` clamped into `lat_deg = 89`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TileCoord {
    pub lon_deg: i16,
    pub lat_deg: i16,
}

impl TileCoord {
    pub fn new(lon_deg: i16, lat_deg: i16) -> Result<Self> {
        if !(-180..=179).contains(&lon_deg) || !(-90..=89).contains(&lat_deg) {
            return Err(PoiError::InvalidTileName(format!(
                "tile coordinate out of range: lon={lon_deg}, lat={lat_deg}"
            )));
        }
        Ok(Self { lon_deg, lat_deg })
    }

    /// Maps signed microdegrees `(lon_micro, lat_micro)` to the owning 1°×1° tile and 32×32 sub-cell.
    pub fn from_micro(lon_micro: i32, lat_micro: i32) -> Option<(Self, u16)> {
        if !(-180_000_000..=180_000_000).contains(&lon_micro)
            || !(-90_000_000..=90_000_000).contains(&lat_micro)
        {
            return None;
        }
        let lon_deg = if lon_micro == 180_000_000 {
            179i16
        } else {
            lon_micro.div_euclid(MICRO_DEG_PER_DEG) as i16
        };
        let lat_deg = if lat_micro == 90_000_000 {
            89i16
        } else {
            lat_micro.div_euclid(MICRO_DEG_PER_DEG) as i16
        };
        let tile = Self { lon_deg, lat_deg };
        let cell = tile.cell_index_for_micro(lon_micro, lat_micro)?;
        Some((tile, cell))
    }

    /// Returns the `0..1024` sub-cell index `(y * 32 + x)` for a coordinate owned by this tile.
    pub fn cell_index_for_micro(self, lon_micro: i32, lat_micro: i32) -> Option<u16> {
        let west = i32::from(self.lon_deg) * MICRO_DEG_PER_DEG;
        let south = i32::from(self.lat_deg) * MICRO_DEG_PER_DEG;
        let east = west + MICRO_DEG_PER_DEG;
        let north = south + MICRO_DEG_PER_DEG;

        let in_lon = if self.lon_deg == 179 {
            (west..=east).contains(&lon_micro)
        } else {
            (west..east).contains(&lon_micro)
        };
        let in_lat = if self.lat_deg == 89 {
            (south..=north).contains(&lat_micro)
        } else {
            (south..north).contains(&lat_micro)
        };
        if !in_lon || !in_lat {
            return None;
        }

        let x = ((lon_micro - west) / CELL_SIZE_MICRO).clamp(0, (TILE_GRID_DIM - 1) as i32) as u16;
        let y = ((lat_micro - south) / CELL_SIZE_MICRO).clamp(0, (TILE_GRID_DIM - 1) as i32) as u16;
        Some(y * (TILE_GRID_DIM as u16) + x)
    }

    /// Canonical tile name (e.g. `E8_N50`, `W5_S10`).
    pub fn name(self) -> String {
        let lon_str = if self.lon_deg < 0 {
            format!("W{}", self.lon_deg.unsigned_abs())
        } else {
            format!("E{}", self.lon_deg)
        };
        let lat_str = if self.lat_deg < 0 {
            format!("S{}", self.lat_deg.unsigned_abs())
        } else {
            format!("N{}", self.lat_deg)
        };
        format!("{lon_str}_{lat_str}")
    }

    /// Parses a canonical 1°×1° tile name (with or without `.bpoi` suffix).
    pub fn parse_name(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let base = trimmed.strip_suffix(".bpoi").unwrap_or(trimmed);
        let Some((lon_part, lat_part)) = base.split_once('_') else {
            return Err(PoiError::InvalidTileName(raw.to_owned()));
        };
        let parse_axis = |part: &str, pos: char, neg: char| -> Option<i16> {
            let mut chars = part.chars();
            let prefix = chars.next()?;
            let digits = chars.as_str();
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            if digits.len() > 1 && digits.starts_with('0') {
                return None;
            }
            let mag: i16 = digits.parse().ok()?;
            if prefix == pos {
                Some(mag)
            } else if prefix == neg {
                if mag == 0 {
                    return None; // canonical zero is E0 / N0, never W0 / S0
                }
                mag.checked_neg()
            } else {
                None
            }
        };

        let lon_deg = parse_axis(lon_part, 'E', 'W')
            .ok_or_else(|| PoiError::InvalidTileName(raw.to_owned()))?;
        let lat_deg = parse_axis(lat_part, 'N', 'S')
            .ok_or_else(|| PoiError::InvalidTileName(raw.to_owned()))?;
        let coord = Self::new(lon_deg, lat_deg)?;
        if coord.name() != base {
            return Err(PoiError::InvalidTileName(raw.to_owned()));
        }
        Ok(coord)
    }

    /// Tile geographic bounding box in WGS84 degrees.
    pub fn bounds(self) -> MapBounds {
        MapBounds {
            west: f64::from(self.lon_deg),
            south: f64::from(self.lat_deg),
            east: f64::from(self.lon_deg + 1),
            north: f64::from(self.lat_deg + 1),
        }
    }

    /// Tile geographic bounds in signed microdegrees `(west, south, east, north)`.
    pub fn bounds_micro(self) -> (i32, i32, i32, i32) {
        let w = i32::from(self.lon_deg) * MICRO_DEG_PER_DEG;
        let s = i32::from(self.lat_deg) * MICRO_DEG_PER_DEG;
        (w, s, w + MICRO_DEG_PER_DEG, s + MICRO_DEG_PER_DEG)
    }

    /// Bounding box in degrees of sub-cell `cell_idx` (`0..1024`).
    pub fn cell_bounds(self, cell_idx: usize) -> MapBounds {
        let x = (cell_idx % TILE_GRID_DIM) as i32;
        let y = (cell_idx / TILE_GRID_DIM) as i32;
        let west_m = i32::from(self.lon_deg) * MICRO_DEG_PER_DEG + x * CELL_SIZE_MICRO;
        let south_m = i32::from(self.lat_deg) * MICRO_DEG_PER_DEG + y * CELL_SIZE_MICRO;
        MapBounds {
            west: f64::from(west_m) / 1_000_000.0,
            south: f64::from(south_m) / 1_000_000.0,
            east: f64::from(west_m + CELL_SIZE_MICRO) / 1_000_000.0,
            north: f64::from(south_m + CELL_SIZE_MICRO) / 1_000_000.0,
        }
    }
}

impl fmt::Display for TileCoord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// 1024-bit (128-byte) spatial coverage mask over a 1°×1° tile's 32×32 sub-cells.
///
/// Bit `(y * 32 + x)` is stored at `bytes[idx / 8] & (1 << (idx % 8))`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CoverageMask {
    bytes: [u8; COVERAGE_MASK_BYTES],
}

impl Default for CoverageMask {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl fmt::Debug for CoverageMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CoverageMask({}/1024)", self.count_covered())
    }
}

impl CoverageMask {
    pub const EMPTY: Self = Self {
        bytes: [0u8; COVERAGE_MASK_BYTES],
    };
    pub const FULL: Self = Self {
        bytes: [0xFFu8; COVERAGE_MASK_BYTES],
    };

    pub const fn from_bytes(bytes: [u8; COVERAGE_MASK_BYTES]) -> Self {
        Self { bytes }
    }

    pub const fn as_bytes(&self) -> &[u8; COVERAGE_MASK_BYTES] {
        &self.bytes
    }

    #[inline]
    pub fn set(&mut self, cell_idx: usize) {
        if cell_idx < TILE_CELL_COUNT {
            self.bytes[cell_idx / 8] |= 1u8 << (cell_idx % 8);
        }
    }

    #[inline]
    pub fn get(&self, cell_idx: usize) -> bool {
        cell_idx < TILE_CELL_COUNT && (self.bytes[cell_idx / 8] & (1u8 << (cell_idx % 8))) != 0
    }

    pub fn union_with(&mut self, other: &Self) {
        for (a, &b) in self.bytes.iter_mut().zip(other.bytes.iter()) {
            *a |= b;
        }
    }

    pub fn intersect(&self, other: &Self) -> Self {
        let mut out = [0u8; COVERAGE_MASK_BYTES];
        for ((dst, &a), &b) in out
            .iter_mut()
            .zip(self.bytes.iter())
            .zip(other.bytes.iter())
        {
            *dst = a & b;
        }
        Self { bytes: out }
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.iter().all(|&b| b == 0)
    }

    pub fn is_full(&self) -> bool {
        self.bytes.iter().all(|&b| b == 0xFF)
    }

    pub fn count_covered(&self) -> u32 {
        self.bytes.iter().map(|b| b.count_ones()).sum()
    }

    pub fn iter_set_cells(&self) -> impl Iterator<Item = usize> + '_ {
        self.bytes.iter().enumerate().flat_map(|(byte_i, &b)| {
            (0..8).filter_map(move |bit| {
                ((b & (1u8 << bit)) != 0).then_some(byte_i * 8 + bit)
            })
        })
    }

    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(COVERAGE_MASK_BYTES * 2);
        for &b in &self.bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }

    pub fn from_hex(hex: &str) -> Result<Self> {
        let s = hex.trim();
        if s.len() != COVERAGE_MASK_BYTES * 2 {
            return Err(PoiError::InvalidCoverageMask(format!(
                "expected {} hex chars, got {}",
                COVERAGE_MASK_BYTES * 2,
                s.len()
            )));
        }
        let mut bytes = [0u8; COVERAGE_MASK_BYTES];
        let raw = s.as_bytes();
        for i in 0..COVERAGE_MASK_BYTES {
            let hi = decode_hex_nibble(raw[i * 2])
                .ok_or_else(|| PoiError::InvalidCoverageMask("invalid hex character".into()))?;
            let lo = decode_hex_nibble(raw[i * 2 + 1])
                .ok_or_else(|| PoiError::InvalidCoverageMask("invalid hex character".into()))?;
            bytes[i] = (hi << 4) | lo;
        }
        Ok(Self { bytes })
    }
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Great-circle distance in meters using the haversine formula.
pub fn haversine_m(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    const EARTH_R_M: f64 = 6_371_000.0;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let a = (dlat * 0.5).sin().powi(2) + phi1.cos() * phi2.cos() * (dlon * 0.5).sin().powi(2);
    2.0 * EARTH_R_M * a.sqrt().clamp(0.0, 1.0).asin()
}

/// Closest position on a route polyline, including distances along and away from it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouteProjection {
    pub lon: f64,
    pub lat: f64,
    pub cum_dist_m: f64,
    pub off_route_m: f64,
}

#[inline]
fn wrap_lon_delta(degrees: f64) -> f64 {
    if degrees > 180.0 {
        degrees - 360.0
    } else if degrees < -180.0 {
        degrees + 360.0
    } else {
        degrees
    }
}

/// Projects `(lon, lat)` onto `points` using locally unwrapped equirectangular segment math.
pub fn project_onto_route(
    points: &[RouteSample],
    lon: f64,
    lat: f64,
) -> Option<RouteProjection> {
    let first = points.first()?;
    let mut best = RouteProjection {
        lon: first.lon,
        lat: first.lat,
        cum_dist_m: first.cum_dist_m,
        off_route_m: haversine_m(lon, lat, first.lon, first.lat),
    };
    if points.len() == 1 {
        return Some(best);
    }
    const METERS_PER_DEG: f64 = 111_320.0;
    let m_per_lon = METERS_PER_DEG * lat.to_radians().cos().abs().max(0.01);
    let mut best_d_sq = f64::INFINITY;
    for pair in points.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        let delta_lon = wrap_lon_delta(b.lon - a.lon);
        let ax = wrap_lon_delta(a.lon - lon) * m_per_lon;
        let ay = (a.lat - lat) * METERS_PER_DEG;
        let dx = delta_lon * m_per_lon;
        let dy = (b.lat - a.lat) * METERS_PER_DEG;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 1e-6 {
            (-(ax * dx + ay * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let px = ax + t * dx;
        let py = ay + t * dy;
        let d_sq = px * px + py * py;
        if d_sq < best_d_sq {
            best_d_sq = d_sq;
            best.lon = wrap_lon_delta(a.lon + t * delta_lon);
            best.lat = a.lat + t * (b.lat - a.lat);
            best.cum_dist_m = a.cum_dist_m + t * (b.cum_dist_m - a.cum_dist_m);
        }
    }
    best.off_route_m = best_d_sq.sqrt();
    Some(best)
}

/// Projects `(lon, lat)` onto only the indexed route segments `segment_indices` (each index `i`
/// refers to the segment `points[i] -> points[i + 1]`), avoiding O(N * M) scans on long routes.
pub fn project_onto_route_segments(
    points: &[RouteSample],
    segment_indices: &[usize],
    lon: f64,
    lat: f64,
) -> Option<RouteProjection> {
    if points.len() < 2 || segment_indices.is_empty() {
        return project_onto_route(points, lon, lat);
    }
    const METERS_PER_DEG: f64 = 111_320.0;
    let m_per_lon = METERS_PER_DEG * lat.to_radians().cos().abs().max(0.01);
    let mut best_d_sq = f64::INFINITY;
    let mut best = RouteProjection {
        lon: points[0].lon,
        lat: points[0].lat,
        cum_dist_m: points[0].cum_dist_m,
        off_route_m: f64::INFINITY,
    };
    for &seg_idx in segment_indices {
        let Some(a) = points.get(seg_idx) else {
            continue;
        };
        let Some(b) = points.get(seg_idx + 1) else {
            continue;
        };
        let delta_lon = wrap_lon_delta(b.lon - a.lon);
        let ax = wrap_lon_delta(a.lon - lon) * m_per_lon;
        let ay = (a.lat - lat) * METERS_PER_DEG;
        let dx = delta_lon * m_per_lon;
        let dy = (b.lat - a.lat) * METERS_PER_DEG;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 1e-6 {
            (-(ax * dx + ay * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let px = ax + t * dx;
        let py = ay + t * dy;
        let d_sq = px * px + py * py;
        if d_sq < best_d_sq {
            best_d_sq = d_sq;
            best.lon = wrap_lon_delta(a.lon + t * delta_lon);
            best.lat = a.lat + t * (b.lat - a.lat);
            best.cum_dist_m = a.cum_dist_m + t * (b.cum_dist_m - a.cum_dist_m);
        }
    }
    if best_d_sq.is_finite() {
        best.off_route_m = best_d_sq.sqrt();
        Some(best)
    } else {
        None
    }
}

/// Computes a padded bounding box around `points` for `radius_m` (clamped to `100..=5000`).
pub fn route_bounds_padded(points: &[RouteSample], radius_m: u32) -> Option<MapBounds> {
    let first = points.first()?;
    let (mut south, mut north) = (first.lat, first.lat);
    let (mut west, mut east) = (first.lon, first.lon);
    for p in points.iter().skip(1) {
        south = south.min(p.lat);
        north = north.max(p.lat);
        west = west.min(p.lon);
        east = east.max(p.lon);
    }
    let pad_m = f64::from(radius_m.clamp(100, 5000)) + 100.0;
    let dlat = pad_m / 111_320.0;
    let max_abs_lat = south.abs().max(north.abs());
    let dlon = pad_m / (111_320.0 * max_abs_lat.to_radians().cos().abs().max(0.15));
    Some(MapBounds {
        south: (south - dlat).max(-89.99),
        west: (west - dlon).max(-179.99),
        north: (north + dlat).min(89.99),
        east: (east + dlon).min(179.99),
    })
}

/// Simplifies a route polyline using max-deviation-first Douglas-Peucker, returning simplified
/// `(lat, lon)` vertices and the conservative remaining deviation padding in meters.
pub fn simplify_route_for_corridor(
    points: &[RouteSample],
    radius_m: u32,
    max_points: usize,
) -> (Vec<(f64, f64)>, u32) {
    debug_assert!(points.len() >= 2 && max_points >= 2);
    let tolerance = (radius_m / 5).clamp(20, 80);
    let deviation = |start: usize, end: usize| {
        let a = &points[start];
        let b = &points[end];
        let mid_lat = (a.lat + b.lat) * 0.5;
        let m_per_lon = 111_320.0 * mid_lat.to_radians().cos().abs().max(0.01);
        let dx = wrap_lon_delta(b.lon - a.lon) * m_per_lon;
        let dy = (b.lat - a.lat) * 111_320.0;
        let len_sq = dx * dx + dy * dy;

        let mut max_d_sq = 0.0_f64;
        let mut split_idx = start;
        for (idx, p) in points.iter().enumerate().take(end).skip(start + 1) {
            let px = wrap_lon_delta(p.lon - a.lon) * m_per_lon;
            let py = (p.lat - a.lat) * 111_320.0;
            let t = if len_sq > 1e-6 {
                ((px * dx + py * dy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let ex = px - t * dx;
            let ey = py - t * dy;
            let d_sq = ex * ex + ey * ey;
            if d_sq > max_d_sq {
                max_d_sq = d_sq;
                split_idx = idx;
            }
        }
        (max_d_sq.sqrt().ceil() as u32, start, split_idx, end)
    };

    let last = points.len() - 1;
    let mut keep = vec![0, last];
    let mut segments = BinaryHeap::from([deviation(0, last)]);
    let padding = loop {
        let (error, start, split, end) = segments.pop().unwrap();
        if error <= tolerance || keep.len() >= max_points {
            break error.max(tolerance);
        }
        keep.push(split);
        segments.push(deviation(start, split));
        segments.push(deviation(split, end));
    };
    keep.sort_unstable();
    let mut simplified: Vec<_> = keep
        .into_iter()
        .map(|idx| (points[idx].lat, points[idx].lon))
        .collect();
    simplified
        .dedup_by_key(|(lat, lon)| ((*lat * 1e5).round() as i32, (*lon * 1e5).round() as i32));
    (simplified, padding)
}

/// Inserts every 1°×1° tile and 32×32 sub-cell intersecting `bounds` into `out`.
pub fn mark_bbox_cells(bounds: MapBounds, out: &mut BTreeMap<TileCoord, CoverageMask>) {
    if !bounds.is_valid() {
        return;
    }
    let min_lon_m = (bounds.west * 1_000_000.0).floor().clamp(-180_000_000.0, 180_000_000.0) as i32;
    let max_lon_m = (bounds.east * 1_000_000.0).ceil().clamp(-180_000_000.0, 180_000_000.0) as i32;
    let min_lat_m = (bounds.south * 1_000_000.0).floor().clamp(-90_000_000.0, 90_000_000.0) as i32;
    let max_lat_m = (bounds.north * 1_000_000.0).ceil().clamp(-90_000_000.0, 90_000_000.0) as i32;

    // Inclusive of the east/north edges to match `MapBounds::contains(lon, lat)`: a point sitting
    // exactly on a cell boundary (`k * CELL_SIZE_MICRO`) belongs to cell `k`, not `k - 1`.
    let min_gx = min_lon_m.div_euclid(CELL_SIZE_MICRO).clamp(-180 * 32, 180 * 32 - 1);
    let max_gx = max_lon_m.div_euclid(CELL_SIZE_MICRO).clamp(min_gx, 180 * 32 - 1);
    let min_gy = min_lat_m.div_euclid(CELL_SIZE_MICRO).clamp(-90 * 32, 90 * 32 - 1);
    let max_gy = max_lat_m.div_euclid(CELL_SIZE_MICRO).clamp(min_gy, 90 * 32 - 1);

    let min_tx = min_gx.div_euclid(TILE_GRID_DIM as i32);
    let max_tx = max_gx.div_euclid(TILE_GRID_DIM as i32);
    let min_ty = min_gy.div_euclid(TILE_GRID_DIM as i32);
    let max_ty = max_gy.div_euclid(TILE_GRID_DIM as i32);

    for tx in min_tx..=max_tx {
        for ty in min_ty..=max_ty {
            let tile = TileCoord {
                lon_deg: tx as i16,
                lat_deg: ty as i16,
            };
            let mask = out.entry(tile).or_default();
            let gx_start = min_gx.max(tx * TILE_GRID_DIM as i32);
            let gx_end = max_gx.min((tx + 1) * TILE_GRID_DIM as i32 - 1);
            let gy_start = min_gy.max(ty * TILE_GRID_DIM as i32);
            let gy_end = max_gy.min((ty + 1) * TILE_GRID_DIM as i32 - 1);
            for gy in gy_start..=gy_end {
                let ly = (gy - ty * TILE_GRID_DIM as i32) as usize;
                let row = ly * TILE_GRID_DIM;
                for gx in gx_start..=gx_end {
                    let lx = (gx - tx * TILE_GRID_DIM as i32) as usize;
                    mask.set(row + lx);
                }
            }
        }
    }
}

/// Enumerates all 1°×1° tiles and 32×32 sub-cells required for a bounding-box query.
pub fn required_cells_for_bbox(bounds: MapBounds) -> BTreeMap<TileCoord, CoverageMask> {
    let mut out = BTreeMap::new();
    mark_bbox_cells(bounds, &mut out);
    out
}

/// Computes padded envelope(s) for a single route segment, splitting antimeridian crossings cleanly.
pub fn segment_padded_envelopes(a: &RouteSample, b: &RouteSample, radius_m: u32) -> Vec<MapBounds> {
    let pad_m = f64::from(radius_m);
    let dlat = pad_m / 111_320.0;
    let south = (a.lat.min(b.lat) - dlat).max(-90.0);
    let north = (a.lat.max(b.lat) + dlat).min(90.0);
    let max_abs_lat = south.abs().max(north.abs());
    let dlon = pad_m / (111_320.0 * max_abs_lat.to_radians().cos().abs().max(0.15));

    let raw_diff = b.lon - a.lon;
    if raw_diff.abs() <= 180.0 {
        let west = a.lon.min(b.lon) - dlon;
        let east = a.lon.max(b.lon) + dlon;
        split_lon_envelope(south, west, north, east)
    } else {
        // Segment crosses the antimeridian: split into east (+180) and west (-180) halves.
        let pos_min = a.lon.max(b.lon);
        let neg_max = a.lon.min(b.lon);
        let mut out = split_lon_envelope(south, pos_min - dlon, north, 180.0);
        out.extend(split_lon_envelope(south, -180.0, north, neg_max + dlon));
        out
    }
}

fn split_lon_envelope(south: f64, west: f64, north: f64, east: f64) -> Vec<MapBounds> {
    let mut out = Vec::with_capacity(2);
    if east - west >= 360.0 {
        out.push(MapBounds {
            south,
            west: -180.0,
            north,
            east: 180.0,
        });
        return out;
    }
    if west < -180.0 {
        out.push(MapBounds {
            south,
            west: west + 360.0,
            north,
            east: 180.0,
        });
        out.push(MapBounds {
            south,
            west: -180.0,
            north,
            east: east.min(180.0),
        });
    } else if east > 180.0 {
        out.push(MapBounds {
            south,
            west: west.max(-180.0),
            north,
            east: 180.0,
        });
        out.push(MapBounds {
            south,
            west: -180.0,
            north,
            east: east - 360.0,
        });
    } else {
        let b = MapBounds {
            south,
            west,
            north,
            east,
        };
        if b.is_valid() {
            out.push(b);
        }
    }
    out
}

/// Required cells and per-cell route segment index for a corridor query.
///
/// Using the union of padded segment envelopes (instead of the whole route's bounding box) keeps
/// diagonal and long routes tight, while indexing each cell to its nearby route segment indices
/// avoids quadratic projection overhead on routes with thousands of vertices.
#[derive(Debug, Clone)]
pub struct CorridorCellPlan {
    pub required_cells: BTreeMap<TileCoord, CoverageMask>,
    pub cell_segments: BTreeMap<(TileCoord, u16), Vec<usize>>,
}

pub fn plan_corridor_cells(
    points: &[RouteSample],
    radius_m: u32,
    max_tiles: usize,
    max_cells: usize,
) -> Result<CorridorCellPlan> {
    let mut required_cells: BTreeMap<TileCoord, CoverageMask> = BTreeMap::new();
    let mut cell_segments: BTreeMap<(TileCoord, u16), Vec<usize>> = BTreeMap::new();
    let mut total_cells: usize = 0;

    for (seg_idx, pair) in points.windows(2).enumerate() {
        for env in segment_padded_envelopes(&pair[0], &pair[1], radius_m) {
            let mut seg_cells = BTreeMap::new();
            mark_bbox_cells(env, &mut seg_cells);
            for (tile, seg_mask) in seg_cells {
                if !required_cells.contains_key(&tile) && required_cells.len() >= max_tiles {
                    return Err(PoiError::LimitExceeded(format!(
                        "corridor crosses more than {max_tiles} POI tiles"
                    )));
                }
                let tile_mask = required_cells.entry(tile).or_default();
                for cell in seg_mask.iter_set_cells() {
                    if !tile_mask.get(cell) {
                        tile_mask.set(cell);
                        total_cells += 1;
                        if total_cells > max_cells {
                            return Err(PoiError::LimitExceeded(format!(
                                "corridor exceeds maximum {max_cells} spatial cells"
                            )));
                        }
                    }
                    let list = cell_segments.entry((tile, cell as u16)).or_default();
                    if list.last().copied() != Some(seg_idx) {
                        list.push(seg_idx);
                    }
                }
            }
        }
    }

    Ok(CorridorCellPlan {
        required_cells,
        cell_segments,
    })
}

/// Computes total route length in meters from `RouteSample` coordinates.
pub fn route_length_m(points: &[RouteSample]) -> f64 {
    points
        .windows(2)
        .map(|w| haversine_m(w[0].lon, w[0].lat, w[1].lon, w[1].lat))
        .sum()
}

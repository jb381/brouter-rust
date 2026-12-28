//! Pure-Rust Squadrats tile math, exact route-to-tile intersection (2D DDA),
//! Yard & Übersquadrat trophy computation, anonymous API client, GeoJSON/KML fallback import,
//! and localStorage preference persistence.

use std::collections::{HashMap, HashSet, VecDeque};
use std::f64::consts::PI;
use std::fmt;
use std::hash::{Hash, Hasher};

use brouter_util::FastBuildHasher;
use gloo_net::http::Request;
use leptos::prelude::*;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::RoutePoint;
use crate::map_bridge;
use crate::state::{ExploreSection, SidebarTab, UiState};

/// Fast non-cryptographic `HashSet` keyed by [`TileCoord`].
pub type TileSet = HashSet<TileCoord, FastBuildHasher>;
/// Fast non-cryptographic `HashMap` keyed by [`TileCoord`].
pub type TileMap<V> = HashMap<TileCoord, V, FastBuildHasher>;

/// Zoom level for Squadrats (~1.5–2.4 km per tile depending on latitude).
pub const ZOOM_SQUADRAT: u8 = 14;
/// Zoom level for Squadratinhos (1/8th linear size of a Squadrat, 64 per Squadrat).
pub const ZOOM_SQUADRATINHO: u8 = 17;

/// Maximum latitude representable in Web Mercator slippy-map tiles.
const MAX_MERCATOR_LAT: f64 = 85.051_128_78;

/// An OSM slippy-map tile coordinate `(x, y)` at a known zoom level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TileCoord {
    pub x: u32,
    pub y: u32,
}

impl Hash for TileCoord {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Pack (x, y) into one u64 so FastHasher is bijective across all u32 x u32 coordinates.
        state.write_u64((u64::from(self.x) << 32) | u64::from(self.y));
    }
}

impl TileCoord {
    pub const fn new(x: u32, y: u32) -> Self {
        Self { x, y }
    }
}

/// Display zoom mode for the Squadrats map overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SquadratsGridMode {
    /// Automatically shows Squadrats (z14) at zoom <= 13 and Squadratinhos (z17) at zoom >= 14.
    Auto,
    /// Always show Squadrats (z14).
    Squadrats,
    /// Always show Squadratinhos (z17).
    Squadratinhos,
    /// Render both z14 and z17 simultaneously.
    Both,
}

impl SquadratsGridMode {
    pub const fn as_js_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Squadrats => "z14",
            Self::Squadratinhos => "z17",
            Self::Both => "both",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Squadrats => "Squadrats",
            Self::Squadratinhos => "Squadratinhos",
            Self::Both => "Both",
        }
    }
}

/// Origin of the currently loaded Squadrats dataset (keeps Partner API v1 OAuth pluggable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SquadratsSource {
    AnonymousUid(String),
    ImportedFile(String),
}

impl SquadratsSource {
    pub fn label(&self) -> String {
        match self {
            Self::AnonymousUid(_) => "Connected".to_owned(),
            Self::ImportedFile(name) => format!("Imported · {name}"),
        }
    }
}

/// User preferences persisted in `localStorage` (never written to the shareable URL hash).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SquadratsPrefs {
    pub uid: String,
    pub visible: bool,
    pub grid_mode: SquadratsGridMode,
    pub opacity: f64,
    pub show_grid: bool,
    pub show_yard: bool,
    pub show_uber: bool,
    pub show_targets: bool,
    pub show_route_new: bool,
}

impl Default for SquadratsPrefs {
    fn default() -> Self {
        Self {
            uid: String::new(),
            visible: true,
            grid_mode: SquadratsGridMode::Auto,
            opacity: 0.26,
            show_grid: true,
            show_yard: true,
            show_uber: true,
            show_targets: false,
            show_route_new: true,
        }
    }
}

const PREFS_STORAGE_KEY: &str = "brouter_squadrats_prefs_v1";

/// Loads persisted Squadrats preferences from `localStorage`, returning defaults on failure.
pub fn load_prefs() -> SquadratsPrefs {
    #[cfg(target_arch = "wasm32")]
    {
        let raw = web_sys::window()
            .and_then(|w| w.local_storage().ok().flatten())
            .and_then(|s| s.get_item(PREFS_STORAGE_KEY).ok().flatten());
        if let Some(json) = raw
            && let Ok(mut parsed) = serde_json::from_str::<SquadratsPrefs>(&json)
        {
            parsed.opacity = parsed.opacity.clamp(0.05, 0.85);
            return parsed;
        }
    }
    SquadratsPrefs::default()
}

/// Saves Squadrats preferences to `localStorage` (best-effort, ignores quota/privacy errors).
pub fn save_prefs(prefs: &SquadratsPrefs) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Ok(json) = serde_json::to_string(prefs)
            && let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten())
        {
            let _ = storage.set_item(PREFS_STORAGE_KEY, &json);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (prefs, PREFS_STORAGE_KEY);
    }
}

/// Rectangular Übersquadrat / Übersquadratinho square in slippy tile coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UberSquare {
    /// Top-left tile X coordinate.
    pub x: u32,
    /// Top-left tile Y coordinate.
    pub y: u32,
    /// Side length in tiles (`size x size`).
    pub size: u32,
}

impl UberSquare {
    /// Geographic bounding box `(west, south, east, north)` for this square at `zoom`.
    pub fn geo_bounds(self, zoom: u8) -> (f64, f64, f64, f64) {
        let max_idx = (1u32 << zoom).saturating_sub(1);
        let x0 = self.x.min(max_idx);
        let y0 = self.y.min(max_idx);
        let x1 = x0
            .saturating_add(self.size.saturating_sub(1))
            .min(max_idx);
        let y1 = y0
            .saturating_add(self.size.saturating_sub(1))
            .min(max_idx);
        let (west, _, _, north) = tile_to_bounds(x0, y0, zoom);
        let (_, south, east, _) = tile_to_bounds(x1, y1, zoom);
        (west, south, east, north)
    }
}

/// Computed trophy metrics and tile subsets for a single zoom level (z14 or z17).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LayerTrophies {
    pub total: usize,
    pub yard_tiles: TileSet,
    pub yard_size: usize,
    pub backyard_count: usize,
    pub uber: Option<UberSquare>,
    /// Unvisited tiles that are 1 tile away from directly extending the Yard.
    pub yard_targets: Vec<TileCoord>,
    /// Cached Yard candidate component IDs for `O(|new|)` incremental Yard delta merges.
    pub(crate) yard_comp_id: TileMap<u32>,
    /// Sizes of each cached Yard candidate component, indexed by component ID.
    pub(crate) yard_comp_sizes: Vec<usize>,
    /// All visited tiles sorted by `(x, y)` for `O(log N)` bounded Übersquadrat DP extraction.
    pub(crate) sorted_tiles: Vec<TileCoord>,
}

/// Full loaded Squadrats dataset (visited tiles + precomputed trophies).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquadratsDataset {
    pub source: SquadratsSource,
    pub timestamp_ms: Option<u64>,
    pub z14_tiles: TileSet,
    pub z17_tiles: TileSet,
    pub z17_locked: bool,
    pub z14: LayerTrophies,
    pub z17: LayerTrophies,
}

impl SquadratsDataset {
    pub fn from_tile_sets(
        source: SquadratsSource,
        timestamp_ms: Option<u64>,
        z14_tiles: TileSet,
        z17_tiles: TileSet,
        z17_locked: bool,
    ) -> Self {
        let z14 = compute_layer_trophies(&z14_tiles, ZOOM_SQUADRAT);
        let z17 = compute_layer_trophies(&z17_tiles, ZOOM_SQUADRATINHO);
        Self {
            source,
            timestamp_ms,
            z14_tiles,
            z17_tiles,
            z17_locked,
            z14,
            z17,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.z14_tiles.is_empty() && self.z17_tiles.is_empty()
    }
}

/// Live tile-hunting impact of a planned route against a `SquadratsDataset`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SquadratsRouteImpact {
    pub crossed_z14: usize,
    pub new_z14: Vec<TileCoord>,
    pub crossed_z17: usize,
    pub new_z17: Vec<TileCoord>,
    pub z14_yard_gain: usize,
    pub z14_uber_before: u32,
    pub z14_uber_after: u32,
    pub z17_yard_gain: usize,
    pub z17_uber_before: u32,
    pub z17_uber_after: u32,
}

impl SquadratsRouteImpact {
    pub fn has_any_new(&self) -> bool {
        !self.new_z14.is_empty() || !self.new_z17.is_empty()
    }

    pub fn has_trophy_upgrade(&self) -> bool {
        self.z14_yard_gain > 0
            || self.z17_yard_gain > 0
            || self.z14_uber_after > self.z14_uber_before
            || self.z17_uber_after > self.z17_uber_before
    }
}

/// Packs a list of `TileCoord`s into a flat `[x0, y0, x1, y1, ...]` `Vec<u32>`
/// for zero-JSON transfer to JS `Uint32Array`.
pub fn pack_tile_pairs<'a>(tiles: impl IntoIterator<Item = &'a TileCoord>) -> Vec<u32> {
    let iter = tiles.into_iter();
    let (lower, _) = iter.size_hint();
    let mut out = Vec::with_capacity(lower.saturating_mul(2));
    for t in iter {
        out.push(t.x);
        out.push(t.y);
    }
    out
}

/// Unpacks flat `[x0, y0, x1, y1, ...]` pairs back into a [`TileSet`].
pub fn unpack_tile_pairs(flat: &[u32], zoom: u8) -> TileSet {
    let limit = 1u32 << zoom;
    let mut out = TileSet::with_capacity_and_hasher(flat.len() / 2, FastBuildHasher);
    for &[x, y] in flat.as_chunks::<2>().0 {
        if x < limit && y < limit {
            out.insert(TileCoord::new(x, y));
        }
    }
    out
}

/// Converts `(lon, lat)` in degrees to continuous slippy-map tile coordinates `(x, y)` at `zoom`.
pub fn lon_lat_to_tile_f64(lon: f64, lat: f64, zoom: u8) -> (f64, f64) {
    if !lon.is_finite() || !lat.is_finite() {
        return (0.0, 0.0);
    }
    let n = f64::from(1u32 << zoom);
    let clamped_lon = lon.clamp(-180.0, 180.0);
    let clamped_lat = lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
    let lat_rad = clamped_lat.to_radians();
    let x = (((clamped_lon + 180.0) / 360.0) * n).clamp(0.0, n - 1e-9);
    let merc = (lat_rad.tan() + 1.0 / lat_rad.cos()).ln();
    let y = ((1.0 - merc / PI) * 0.5 * n).clamp(0.0, n - 1e-9);
    (x, y)
}

/// Converts `(lon, lat)` in degrees to integer slippy-map `TileCoord` at `zoom`.
#[cfg(test)]
pub fn lon_lat_to_tile(lon: f64, lat: f64, zoom: u8) -> TileCoord {
    let max_idx = (1u32 << zoom) - 1;
    let (fx, fy) = lon_lat_to_tile_f64(lon, lat, zoom);
    TileCoord::new((fx.floor() as u32).min(max_idx), (fy.floor() as u32).min(max_idx))
}

/// Converts integer slippy-map tile `(x, y)` at `zoom` into geographic `(west, south, east, north)`.
pub fn tile_to_bounds(x: u32, y: u32, zoom: u8) -> (f64, f64, f64, f64) {
    let n = f64::from(1u32 << zoom);
    let west = (f64::from(x) / n) * 360.0 - 180.0;
    let east = (f64::from(x + 1) / n) * 360.0 - 180.0;
    let north = (PI * (1.0 - 2.0 * f64::from(y) / n)).sinh().atan().to_degrees();
    let south = (PI * (1.0 - 2.0 * f64::from(y + 1) / n)).sinh().atan().to_degrees();
    (west, south, east, north)
}

/// Exact 2D DDA (Amanatides–Woo) traversal of a single continuous tile-space segment `(x0, y0) -> (x1, y1)`.
/// Skips redundant `HashSet` inserts when consecutive steps remain in `last_inserted`.
fn traverse_segment_dda(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    max_idx: u32,
    out: &mut TileSet,
    last_inserted: &mut TileCoord,
) {
    let mut ix = (x0.floor() as i64).clamp(0, i64::from(max_idx));
    let mut iy = (y0.floor() as i64).clamp(0, i64::from(max_idx));
    let tx = (x1.floor() as i64).clamp(0, i64::from(max_idx));
    let ty = (y1.floor() as i64).clamp(0, i64::from(max_idx));

    let start_tile = TileCoord::new(ix as u32, iy as u32);
    if start_tile != *last_inserted {
        out.insert(start_tile);
        *last_inserted = start_tile;
    }
    if ix == tx && iy == ty {
        return;
    }

    let dx = x1 - x0;
    let dy = y1 - y0;

    let step_x: i64 = if dx > 0.0 {
        1
    } else if dx < 0.0 {
        -1
    } else {
        0
    };
    let step_y: i64 = if dy > 0.0 {
        1
    } else if dy < 0.0 {
        -1
    } else {
        0
    };

    let t_delta_x = if step_x != 0 {
        (1.0 / dx).abs()
    } else {
        f64::INFINITY
    };
    let t_delta_y = if step_y != 0 {
        (1.0 / dy).abs()
    } else {
        f64::INFINITY
    };

    let mut t_max_x = if step_x > 0 {
        ((ix + 1) as f64 - x0) * t_delta_x
    } else if step_x < 0 {
        (x0 - ix as f64) * t_delta_x
    } else {
        f64::INFINITY
    };

    let mut t_max_y = if step_y > 0 {
        ((iy + 1) as f64 - y0) * t_delta_y
    } else if step_y < 0 {
        (y0 - iy as f64) * t_delta_y
    } else {
        f64::INFINITY
    };

    let max_steps = ((tx - ix).abs() + (ty - iy).abs() + 2).min(100_000);
    for _ in 0..max_steps {
        if ix == tx && iy == ty {
            break;
        }
        if t_max_x < t_max_y {
            ix += step_x;
            t_max_x += t_delta_x;
        } else if t_max_y < t_max_x {
            iy += step_y;
            t_max_y += t_delta_y;
        } else {
            // Exact corner crossing: step both axes
            ix += step_x;
            iy += step_y;
            t_max_x += t_delta_x;
            t_max_y += t_delta_y;
        }
        if ix < 0 || iy < 0 || ix > i64::from(max_idx) || iy > i64::from(max_idx) {
            break;
        }
        let tile = TileCoord::new(ix as u32, iy as u32);
        if tile != *last_inserted {
            out.insert(tile);
            *last_inserted = tile;
        }
    }
    let end_tile = TileCoord::new(tx as u32, ty as u32);
    if end_tile != *last_inserted {
        out.insert(end_tile);
        *last_inserted = end_tile;
    }
}

/// Computes the exact set of slippy-map tiles at `zoom` intersected by a polyline iterator.
fn tiles_crossed_by_iter(
    mut coords: impl Iterator<Item = (f64, f64)>,
    zoom: u8,
) -> TileSet {
    let mut out = TileSet::with_hasher(FastBuildHasher);
    let Some((first_lon, first_lat)) = coords.next() else {
        return out;
    };
    let n = f64::from(1u32 << zoom);
    let max_idx = (1u32 << zoom) - 1;

    let mut prev = lon_lat_to_tile_f64(first_lon, first_lat, zoom);
    let mut last_inserted = TileCoord::new(
        (prev.0.floor() as u32).min(max_idx),
        (prev.1.floor() as u32).min(max_idx),
    );
    out.insert(last_inserted);

    for (lon, lat) in coords {
        let cur = lon_lat_to_tile_f64(lon, lat, zoom);
        // Skip antimeridian wrap jumps instead of traversing the whole globe
        if (cur.0 - prev.0).abs() > n * 0.5 {
            let tile = TileCoord::new(
                (cur.0.floor() as u32).min(max_idx),
                (cur.1.floor() as u32).min(max_idx),
            );
            if tile != last_inserted {
                out.insert(tile);
                last_inserted = tile;
            }
        } else {
            traverse_segment_dda(prev.0, prev.1, cur.0, cur.1, max_idx, &mut out, &mut last_inserted);
        }
        prev = cur;
    }
    out
}

/// Computes both z14 and z17 crossed tiles in a single pass with a single Mercator projection per vertex.
fn tiles_crossed_z14_and_z17(
    mut coords: impl Iterator<Item = (f64, f64)>,
) -> (TileSet, TileSet) {
    let mut out14 = TileSet::with_hasher(FastBuildHasher);
    let mut out17 = TileSet::with_hasher(FastBuildHasher);
    let Some((first_lon, first_lat)) = coords.next() else {
        return (out14, out17);
    };
    let n17 = f64::from(1u32 << ZOOM_SQUADRATINHO);
    let max_idx14 = (1u32 << ZOOM_SQUADRAT) - 1;
    let max_idx17 = (1u32 << ZOOM_SQUADRATINHO) - 1;

    let mut prev17 = lon_lat_to_tile_f64(first_lon, first_lat, ZOOM_SQUADRATINHO);
    let mut prev14 = (prev17.0 * 0.125, prev17.1 * 0.125);
    let mut last14 = TileCoord::new(
        (prev14.0.floor() as u32).min(max_idx14),
        (prev14.1.floor() as u32).min(max_idx14),
    );
    let mut last17 = TileCoord::new(
        (prev17.0.floor() as u32).min(max_idx17),
        (prev17.1.floor() as u32).min(max_idx17),
    );
    out14.insert(last14);
    out17.insert(last17);

    for (lon, lat) in coords {
        let cur17 = lon_lat_to_tile_f64(lon, lat, ZOOM_SQUADRATINHO);
        let cur14 = (cur17.0 * 0.125, cur17.1 * 0.125);
        if (cur17.0 - prev17.0).abs() > n17 * 0.5 {
            let t14 = TileCoord::new(
                (cur14.0.floor() as u32).min(max_idx14),
                (cur14.1.floor() as u32).min(max_idx14),
            );
            if t14 != last14 {
                out14.insert(t14);
                last14 = t14;
            }
            let t17 = TileCoord::new(
                (cur17.0.floor() as u32).min(max_idx17),
                (cur17.1.floor() as u32).min(max_idx17),
            );
            if t17 != last17 {
                out17.insert(t17);
                last17 = t17;
            }
        } else {
            traverse_segment_dda(prev14.0, prev14.1, cur14.0, cur14.1, max_idx14, &mut out14, &mut last14);
            traverse_segment_dda(prev17.0, prev17.1, cur17.0, cur17.1, max_idx17, &mut out17, &mut last17);
        }
        prev14 = cur14;
        prev17 = cur17;
    }
    (out14, out17)
}

/// Computes the exact set of slippy-map tiles at `zoom` intersected by a polyline of `(lon, lat)` coordinates.
#[cfg(test)]
pub fn tiles_crossed_by_coords(coords: &[(f64, f64)], zoom: u8) -> TileSet {
    tiles_crossed_by_iter(coords.iter().copied(), zoom)
}

#[inline]
fn has_all_four_neighbors(tiles: &TileSet, t: TileCoord, limit: u32) -> bool {
    let Some(left) = t.x.checked_sub(1) else {
        return false;
    };
    let Some(up) = t.y.checked_sub(1) else {
        return false;
    };
    let right = t.x + 1;
    let down = t.y + 1;
    right < limit
        && down < limit
        && tiles.contains(&TileCoord::new(left, t.y))
        && tiles.contains(&TileCoord::new(right, t.y))
        && tiles.contains(&TileCoord::new(t.x, up))
        && tiles.contains(&TileCoord::new(t.x, down))
}

/// Two-column rolling 2D DP for the largest solid `N x N` square over a stream of `(x, y)`-sorted tiles.
struct UberDpStepper {
    cur_x: u32,
    has_cur_col: bool,
    has_prev_col: bool,
    prev_col: Vec<(u32, u32)>,
    cur_col: Vec<(u32, u32)>,
    prev_idx: usize,
    prev_in_col_y: Option<u32>,
    prev_in_col_side: u32,
    best_size: u32,
    best_br: TileCoord,
}

impl UberDpStepper {
    fn new() -> Self {
        Self {
            cur_x: 0,
            has_cur_col: false,
            has_prev_col: false,
            prev_col: Vec::new(),
            cur_col: Vec::new(),
            prev_idx: 0,
            prev_in_col_y: None,
            prev_in_col_side: 0,
            best_size: 0,
            best_br: TileCoord::new(0, 0),
        }
    }

    #[inline]
    fn push(&mut self, t: TileCoord) {
        if !self.has_cur_col {
            self.cur_x = t.x;
            self.has_cur_col = true;
            self.has_prev_col = false;
        } else if t.x != self.cur_x {
            debug_assert!(t.x > self.cur_x);
            self.has_prev_col = self.cur_x.checked_add(1) == Some(t.x);
            std::mem::swap(&mut self.prev_col, &mut self.cur_col);
            self.cur_col.clear();
            self.cur_x = t.x;
            self.prev_idx = 0;
            self.prev_in_col_y = None;
            self.prev_in_col_side = 0;
        } else if self.prev_in_col_y == Some(t.y) {
            return;
        } else {
            debug_assert!(self.prev_in_col_y.is_none_or(|py| t.y > py));
        }

        let side = if t.x > 0 && t.y > 0 && self.has_prev_col {
            let up = if self.prev_in_col_y == Some(t.y - 1) {
                self.prev_in_col_side
            } else {
                0
            };
            if up == 0 {
                1
            } else {
                let diag_y = t.y - 1;
                while self.prev_idx < self.prev_col.len()
                    && self.prev_col[self.prev_idx].0 < diag_y
                {
                    self.prev_idx += 1;
                }
                if self.prev_idx < self.prev_col.len()
                    && self.prev_col[self.prev_idx].0 == diag_y
                {
                    let diag = self.prev_col[self.prev_idx].1;
                    let left = if self.prev_idx + 1 < self.prev_col.len()
                        && self.prev_col[self.prev_idx + 1].0 == t.y
                    {
                        self.prev_col[self.prev_idx + 1].1
                    } else {
                        0
                    };
                    1 + up.min(diag).min(left)
                } else {
                    1
                }
            }
        } else {
            1
        };

        self.cur_col.push((t.y, side));
        self.prev_in_col_y = Some(t.y);
        self.prev_in_col_side = side;
        if side > self.best_size {
            self.best_size = side;
            self.best_br = t;
        }
    }

    fn finish_uber(&self) -> Option<UberSquare> {
        (self.best_size > 0).then(|| UberSquare {
            x: self.best_br.x - (self.best_size - 1),
            y: self.best_br.y - (self.best_size - 1),
            size: self.best_size,
        })
    }
}

/// Computes Yard (largest 4-connected surrounded tile cluster), Backyards, Übersquadrat (max N×N square),
/// 1-tile Yard-expansion target candidates, and cached spatial indices for a tile set at `zoom`.
pub fn compute_layer_trophies(tiles: &TileSet, zoom: u8) -> LayerTrophies {
    let total = tiles.len();
    if total == 0 {
        return LayerTrophies::default();
    }
    let limit = 1u32 << zoom;

    // Sort all visited tiles once: shared by canonical Yard BFS, Übersquadrat DP, and incremental DP queries.
    let mut sorted_tiles: Vec<TileCoord> = tiles.iter().copied().collect();
    sorted_tiles.sort_unstable();

    // 1. Yard candidates: visited tiles whose 4 orthogonal neighbors are all visited
    let mut yard_candidates = TileSet::with_hasher(FastBuildHasher);
    for &t in &sorted_tiles {
        if has_all_four_neighbors(tiles, t, limit) {
            yard_candidates.insert(t);
        }
    }

    // 2. 4-connected components of yard_candidates -> largest is Yard (deterministic tie-break by min coord)
    // Iterating `sorted_tiles` ensures every component's seed `start` is its exact lexicographic minimum,
    // making component IDs and tie-breaking 100% deterministic.
    let mut yard_comp_id = TileMap::with_capacity_and_hasher(yard_candidates.len(), FastBuildHasher);
    let mut yard_comp_sizes = Vec::new();
    let mut best_yard = TileSet::with_hasher(FastBuildHasher);
    let mut queue = VecDeque::new();

    for &start in &sorted_tiles {
        if !yard_candidates.contains(&start) || yard_comp_id.contains_key(&start) {
            continue;
        }
        let comp_id = yard_comp_sizes.len() as u32;
        let mut comp = TileSet::with_hasher(FastBuildHasher);
        yard_comp_id.insert(start, comp_id);
        comp.insert(start);
        queue.push_back(start);

        while let Some(cur) = queue.pop_front() {
            let neighbors = [
                cur.x.checked_sub(1).map(|nx| TileCoord::new(nx, cur.y)),
                (cur.x + 1 < limit).then(|| TileCoord::new(cur.x + 1, cur.y)),
                cur.y.checked_sub(1).map(|ny| TileCoord::new(cur.x, ny)),
                (cur.y + 1 < limit).then(|| TileCoord::new(cur.x, cur.y + 1)),
            ];
            for nb in neighbors.into_iter().flatten() {
                if yard_candidates.contains(&nb) && !yard_comp_id.contains_key(&nb) {
                    yard_comp_id.insert(nb, comp_id);
                    comp.insert(nb);
                    queue.push_back(nb);
                }
            }
        }
        yard_comp_sizes.push(comp.len());
        if comp.len() > best_yard.len() {
            best_yard = comp;
        }
    }

    let yard_size = best_yard.len();
    let backyard_count = yard_comp_sizes.len().saturating_sub(1);

    // 3. Übersquadrat: largest N x N filled square via O(K) 2-column rolling DP on `sorted_tiles`
    let uber = compute_uber_square_sorted(&sorted_tiles);

    // 4. 1-tile Yard targets: unvisited in-bounds tiles whose collection immediately grows the Yard
    //    either by completing a Yard-adjacent frontier tile's 4th neighbor OR by filling a 1-tile
    //    donut hole adjacent to the Yard (where all 4 orthogonal neighbors are already visited).
    let mut target_set = TileSet::with_hasher(FastBuildHasher);
    for &yt in &best_yard {
        let frontier_neighbors = [
            yt.x.checked_sub(1).map(|nx| TileCoord::new(nx, yt.y)),
            (yt.x + 1 < limit).then(|| TileCoord::new(yt.x + 1, yt.y)),
            yt.y.checked_sub(1).map(|ny| TileCoord::new(yt.x, ny)),
            (yt.y + 1 < limit).then(|| TileCoord::new(yt.x, yt.y + 1)),
        ];
        for f in frontier_neighbors.into_iter().flatten() {
            if best_yard.contains(&f) {
                continue;
            }
            if !tiles.contains(&f) {
                // 1-tile donut hole directly adjacent to the Yard
                if has_all_four_neighbors(tiles, f, limit) {
                    target_set.insert(f);
                }
                continue;
            }
            // Visited frontier tile: if exactly 1 of its 4 in-bounds neighbors is unvisited,
            // collecting that tile immediately turns `f` into a Yard tile.
            let mut missing = None;
            let mut missing_count = 0u8;
            let f_nbs = [
                f.x.checked_sub(1).map(|nx| TileCoord::new(nx, f.y)),
                (f.x + 1 < limit).then(|| TileCoord::new(f.x + 1, f.y)),
                f.y.checked_sub(1).map(|ny| TileCoord::new(f.x, ny)),
                (f.y + 1 < limit).then(|| TileCoord::new(f.x, f.y + 1)),
            ];
            for nb in f_nbs {
                match nb {
                    Some(c) if tiles.contains(&c) => {}
                    Some(c) => {
                        missing = Some(c);
                        missing_count += 1;
                    }
                    None => {
                        missing_count += 1;
                    }
                }
            }
            if missing_count == 1
                && let Some(gap) = missing
            {
                target_set.insert(gap);
            }
        }
    }
    let mut yard_targets: Vec<TileCoord> = target_set.into_iter().collect();
    yard_targets.sort_unstable();

    LayerTrophies {
        total,
        yard_tiles: best_yard,
        yard_size,
        backyard_count,
        uber,
        yard_targets,
        yard_comp_id,
        yard_comp_sizes,
        sorted_tiles,
    }
}

/// Computes the largest solid `N x N` square in a `(x, y)`-sorted tile slice.
fn compute_uber_square_sorted(sorted: &[TileCoord]) -> Option<UberSquare> {
    if sorted.is_empty() {
        return None;
    }
    let mut stepper = UberDpStepper::new();
    for &t in sorted {
        stepper.push(t);
    }
    stepper.finish_uber()
}

#[inline]
fn dsu_find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

#[inline]
fn dsu_union(parent: &mut [usize], size: &mut [usize], a: usize, b: usize) {
    let mut ra = dsu_find(parent, a);
    let mut rb = dsu_find(parent, b);
    if ra == rb {
        return;
    }
    if size[ra] < size[rb] {
        std::mem::swap(&mut ra, &mut rb);
    }
    parent[rb] = ra;
    size[ra] += size[rb];
}

/// Yields tiles from `sorted` inside `[win_min_x..=win_max_x] × [win_min_y..=win_max_y]`
/// in `(x, y)` order via binary search per occupied column (zero allocation).
struct WindowTileIter<'a> {
    sorted: &'a [TileCoord],
    col_cursor: usize,
    col_hi: usize,
    win_min_y: u32,
    win_max_y: u32,
    slice: &'a [TileCoord],
    slice_idx: usize,
}

impl<'a> WindowTileIter<'a> {
    fn new(
        sorted: &'a [TileCoord],
        win_min_x: u32,
        win_max_x: u32,
        win_min_y: u32,
        win_max_y: u32,
    ) -> Self {
        let col_lo = sorted.partition_point(|t| t.x < win_min_x);
        let col_hi = col_lo + sorted[col_lo..].partition_point(|t| t.x <= win_max_x);
        Self {
            sorted,
            col_cursor: col_lo,
            col_hi,
            win_min_y,
            win_max_y,
            slice: &[],
            slice_idx: 0,
        }
    }
}

impl Iterator for WindowTileIter<'_> {
    type Item = TileCoord;

    #[inline]
    fn next(&mut self) -> Option<TileCoord> {
        loop {
            if self.slice_idx < self.slice.len() {
                let item = self.slice[self.slice_idx];
                self.slice_idx += 1;
                return Some(item);
            }
            if self.col_cursor >= self.col_hi {
                return None;
            }
            let bx = self.sorted[self.col_cursor].x;
            let rest = &self.sorted[self.col_cursor..self.col_hi];
            let col_len = rest.partition_point(|t| t.x == bx);
            let col = &rest[..col_len];
            self.col_cursor += col_len;

            let y_lo = col.partition_point(|t| t.y < self.win_min_y);
            let y_hi = y_lo + col[y_lo..].partition_point(|t| t.y <= self.win_max_y);
            self.slice = &col[y_lo..y_hi];
            self.slice_idx = 0;
        }
    }
}

/// Fast exact trophy delta when adding `new_tiles` to `base_tiles`:
/// - Yard delta uses cached `yard_comp_id` / `yard_comp_sizes` + DSU in `O(|new| · α(|new|))`.
/// - Übersquadrat delta extracts `[min_x - base_uber..=max_x + base_uber] × [min_y - base_uber..=max_y + base_uber]`
///   from `sorted_tiles` via binary search and streams a two-pointer merge into the 2-column rolling DP.
fn compute_projected_deltas(
    base_tiles: &TileSet,
    base_trophies: &LayerTrophies,
    new_tiles: &[TileCoord],
    zoom: u8,
) -> (usize, u32) {
    let base_uber = base_trophies.uber.map_or(0, |u| u.size);
    if new_tiles.is_empty() {
        return (0, base_uber);
    }
    let limit = 1u32 << zoom;

    // 1. Identify newly surrounded yard candidates (strictly disjoint from existing yard_comp_id)
    let mut new_set = TileSet::with_capacity_and_hasher(new_tiles.len(), FastBuildHasher);
    let mut candidates_to_check =
        TileSet::with_capacity_and_hasher(new_tiles.len() * 5, FastBuildHasher);
    for &t in new_tiles {
        if t.x >= limit || t.y >= limit {
            continue;
        }
        new_set.insert(t);
        candidates_to_check.insert(t);
        if let Some(lx) = t.x.checked_sub(1) {
            candidates_to_check.insert(TileCoord::new(lx, t.y));
        }
        if t.x + 1 < limit {
            candidates_to_check.insert(TileCoord::new(t.x + 1, t.y));
        }
        if let Some(uy) = t.y.checked_sub(1) {
            candidates_to_check.insert(TileCoord::new(t.x, uy));
        }
        if t.y + 1 < limit {
            candidates_to_check.insert(TileCoord::new(t.x, t.y + 1));
        }
    }
    if new_set.is_empty() {
        return (0, base_uber);
    }

    let is_present = |c: TileCoord| base_tiles.contains(&c) || new_set.contains(&c);
    let mut newly_surrounded = Vec::new();
    for c in candidates_to_check {
        if base_trophies.yard_comp_id.contains_key(&c) || !is_present(c) {
            continue;
        }
        let Some(lx) = c.x.checked_sub(1) else {
            continue;
        };
        let Some(uy) = c.y.checked_sub(1) else {
            continue;
        };
        let rx = c.x + 1;
        let dy = c.y + 1;
        if rx < limit
            && dy < limit
            && is_present(TileCoord::new(lx, c.y))
            && is_present(TileCoord::new(rx, c.y))
            && is_present(TileCoord::new(c.x, uy))
            && is_present(TileCoord::new(c.x, dy))
        {
            newly_surrounded.push(c);
        }
    }

    // 2. O(|newly_surrounded| · α(|newly_surrounded|)) Yard merge via DSU + cached base components
    let new_yard_size = if newly_surrounded.is_empty() {
        base_trophies.yard_size
    } else {
        let k = newly_surrounded.len();
        let mut new_yard_idx = TileMap::with_capacity_and_hasher(k, FastBuildHasher);
        for (i, &c) in newly_surrounded.iter().enumerate() {
            new_yard_idx.insert(c, i);
        }
        let mut parent: Vec<usize> = (0..k).collect();
        let mut size: Vec<usize> = vec![1; k];
        let mut comp_owner: HashMap<u32, usize, FastBuildHasher> =
            HashMap::with_hasher(FastBuildHasher);

        for (di, &d) in newly_surrounded.iter().enumerate() {
            let nbs = [
                d.x.checked_sub(1).map(|nx| TileCoord::new(nx, d.y)),
                (d.x + 1 < limit).then(|| TileCoord::new(d.x + 1, d.y)),
                d.y.checked_sub(1).map(|ny| TileCoord::new(d.x, ny)),
                (d.y + 1 < limit).then(|| TileCoord::new(d.x, d.y + 1)),
            ];
            for nb in nbs.into_iter().flatten() {
                if let Some(&nj) = new_yard_idx.get(&nb) {
                    dsu_union(&mut parent, &mut size, di, nj);
                } else if let Some(&cid) = base_trophies.yard_comp_id.get(&nb) {
                    if let Some(&owner_di) = comp_owner.get(&cid) {
                        dsu_union(&mut parent, &mut size, di, owner_di);
                    } else {
                        comp_owner.insert(cid, di);
                        let root = dsu_find(&mut parent, di);
                        size[root] += base_trophies.yard_comp_sizes[cid as usize];
                    }
                }
            }
        }
        let best_merged = size.into_iter().max().unwrap_or(0);
        base_trophies.yard_size.max(best_merged)
    };

    // 3. Exact bounded Übersquadrat DP using `sorted_tiles` binary search + 2-column rolling DP.
    // Any square strictly larger than `base_uber` must contain at least one tile in `new_tiles`
    // and cannot overhang `[min_x..=max_x] × [min_y..=max_y]` by more than `base_uber` tiles.
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (u32::MAX, 0u32, u32::MAX, 0u32);
    let mut is_sorted = true;
    let mut prev_valid: Option<TileCoord> = None;
    for &t in new_tiles {
        if t.x >= limit || t.y >= limit {
            continue;
        }
        min_x = min_x.min(t.x);
        max_x = max_x.max(t.x);
        min_y = min_y.min(t.y);
        max_y = max_y.max(t.y);
        if prev_valid.is_some_and(|p| p > t) {
            is_sorted = false;
        }
        prev_valid = Some(t);
    }

    let sorted_new_owned;
    let sorted_new: &[TileCoord] = if is_sorted {
        new_tiles
    } else {
        let mut tmp: Vec<TileCoord> = new_tiles
            .iter()
            .copied()
            .filter(|t| t.x < limit && t.y < limit)
            .collect();
        tmp.sort_unstable();
        sorted_new_owned = tmp;
        &sorted_new_owned
    };

    let margin = base_uber;
    let win_min_x = min_x.saturating_sub(margin);
    let win_max_x = max_x.saturating_add(margin);
    let win_min_y = min_y.saturating_sub(margin);
    let win_max_y = max_y.saturating_add(margin);

    let mut base_iter = WindowTileIter::new(
        &base_trophies.sorted_tiles,
        win_min_x,
        win_max_x,
        win_min_y,
        win_max_y,
    );
    let mut next_base = base_iter.next();
    let mut ni = 0usize;
    let mut stepper = UberDpStepper::new();

    loop {
        while ni < sorted_new.len() && (sorted_new[ni].x >= limit || sorted_new[ni].y >= limit) {
            ni += 1;
        }
        match (next_base, sorted_new.get(ni).copied()) {
            (Some(b), Some(n)) => {
                if b <= n {
                    stepper.push(b);
                    next_base = base_iter.next();
                } else {
                    stepper.push(n);
                    ni += 1;
                }
            }
            (Some(b), None) => {
                stepper.push(b);
                next_base = base_iter.next();
            }
            (None, Some(n)) => {
                stepper.push(n);
                ni += 1;
            }
            (None, None) => break,
        }
    }
    let new_uber = base_uber.max(stepper.best_size);

    (new_yard_size.saturating_sub(base_trophies.yard_size), new_uber)
}

/// Evaluates how many new Squadrats, Squadratinhos, Yard, and Übersquadrat upgrades a route achieves.
pub fn analyze_route_impact(
    dataset: &SquadratsDataset,
    points: &[RoutePoint],
) -> SquadratsRouteImpact {
    if points.len() < 2 {
        return SquadratsRouteImpact::default();
    }
    analyze_coords_iter(dataset, points.iter().map(|p| (p.lon, p.lat)))
}

/// Evaluates Squadrats impact for an arbitrary polyline of `(lon, lat)` pairs (used for routes or parcours).
#[cfg(test)]
pub fn analyze_coords_impact(
    dataset: &SquadratsDataset,
    coords: &[(f64, f64)],
) -> SquadratsRouteImpact {
    if coords.len() < 2 {
        return SquadratsRouteImpact::default();
    }
    analyze_coords_iter(dataset, coords.iter().copied())
}

fn analyze_coords_iter(
    dataset: &SquadratsDataset,
    coords: impl Iterator<Item = (f64, f64)>,
) -> SquadratsRouteImpact {
    let check_z17 = !dataset.z17_locked && !dataset.z17_tiles.is_empty();
    let (z14_crossed, z17_crossed_opt) = if check_z17 {
        let (c14, c17) = tiles_crossed_z14_and_z17(coords);
        (c14, Some(c17))
    } else {
        (tiles_crossed_by_iter(coords, ZOOM_SQUADRAT), None)
    };

    let mut new_z14: Vec<TileCoord> = z14_crossed
        .iter()
        .copied()
        .filter(|t| !dataset.z14_tiles.contains(t))
        .collect();
    new_z14.sort_unstable();

    let (z14_yard_gain, z14_uber_after) =
        compute_projected_deltas(&dataset.z14_tiles, &dataset.z14, &new_z14, ZOOM_SQUADRAT);

    let (crossed_z17, new_z17, z17_yard_gain, z17_uber_after) =
        if let Some(z17_crossed) = z17_crossed_opt {
            let mut n17: Vec<TileCoord> = z17_crossed
                .iter()
                .copied()
                .filter(|t| !dataset.z17_tiles.contains(t))
                .collect();
            n17.sort_unstable();
            let (yg, ua) = compute_projected_deltas(
                &dataset.z17_tiles,
                &dataset.z17,
                &n17,
                ZOOM_SQUADRATINHO,
            );
            (z17_crossed.len(), n17, yg, ua)
        } else {
            (0, Vec::new(), 0, dataset.z17.uber.map_or(0, |u| u.size))
        };

    SquadratsRouteImpact {
        crossed_z14: z14_crossed.len(),
        new_z14,
        crossed_z17,
        new_z17,
        z14_yard_gain,
        z14_uber_before: dataset.z14.uber.map_or(0, |u| u.size),
        z14_uber_after,
        z17_yard_gain,
        z17_uber_before: dataset.z17.uber.map_or(0, |u| u.size),
        z17_uber_after,
    }
}

/// Extracts a Squadrats UID from either a raw UID string or a Squadrats URL
/// (e.g. `https://squadrats.com/map/<uid>`, `https://mainframe-api.squadrats.com/anonymous/squadrants/<uid>`,
/// or a signed trophies `.geojson` URL).
pub fn extract_squadrats_uid(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let is_valid_uid = |s: &str| {
        (8..=128).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };

    if !trimmed.contains('/') && !trimmed.contains(':') {
        return is_valid_uid(trimmed).then(|| trimmed.to_owned());
    }

    // Strip query string and fragment before inspecting path segments
    let without_query = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches('/');

    let segments: Vec<&str> = without_query.split('/').filter(|s| !s.is_empty()).collect();

    // Known path prefixes preceding UID: /squadrants/<uid>, /trophies/<uid>/..., /map/<uid>, /user/<uid>
    for pair in segments.windows(2) {
        if matches!(
            pair[0].to_ascii_lowercase().as_str(),
            "squadrants" | "squadrats" | "trophies" | "map" | "user" | "users" | "u"
        ) && is_valid_uid(pair[1])
        {
            return Some(pair[1].to_owned());
        }
    }

    // Fallback: last segment if it looks like a UID and isn't a hostname or file extension
    segments
        .last()
        .copied()
        .filter(|seg| !seg.contains('.') && is_valid_uid(seg))
        .map(ToOwned::to_owned)
}

#[inline]
fn parse_tile_entry(entry: &str, limit: u32) -> Option<TileCoord> {
    let (xs, ys) = entry.split_once('-')?;
    let x = xs.parse::<u32>().ok()?;
    let y = ys.parse::<u32>().ok()?;
    (x < limit && y < limit).then_some(TileCoord::new(x, y))
}

struct TimestampVisitor;

impl<'de> Visitor<'de> for TimestampVisitor {
    type Value = Option<u64>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("optional unix timestamp")
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Some(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok((v >= 0).then_some(v as u64))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
        Ok((v.is_finite() && v >= 0.0).then_some(v as u64))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct TimestampSeed;
impl<'de> DeserializeSeed<'de> for TimestampSeed {
    type Value = Option<u64>;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(TimestampVisitor)
    }
}

struct LockedEntryVisitor;
impl<'de> Visitor<'de> for LockedEntryVisitor {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("locked zoom entry")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(v == "17")
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(v == 17)
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(v == 17)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

struct LockedEntrySeed;
impl<'de> DeserializeSeed<'de> for LockedEntrySeed {
    type Value = bool;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(LockedEntryVisitor)
    }
}

struct LockedVisitor;
impl<'de> Visitor<'de> for LockedVisitor {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("locked zoom array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut locked = false;
        while let Some(is_17) = seq.next_element_seed(LockedEntrySeed)? {
            locked |= is_17;
        }
        Ok(locked)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

struct LockedSeed;
impl<'de> DeserializeSeed<'de> for LockedSeed {
    type Value = bool;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(LockedVisitor)
    }
}

struct TileEntryVisitor {
    limit: u32,
}

impl<'de> Visitor<'de> for TileEntryVisitor {
    type Value = Option<TileCoord>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("tile coordinate string")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(parse_tile_entry(v, self.limit))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct TileEntrySeed {
    limit: u32,
}

impl<'de> DeserializeSeed<'de> for TileEntrySeed {
    type Value = Option<TileCoord>;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(TileEntryVisitor { limit: self.limit })
    }
}

struct TileSetVisitor {
    limit: u32,
}

impl<'de> Visitor<'de> for TileSetVisitor {
    type Value = TileSet;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("array or object of tile coordinates")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = TileSet::with_capacity_and_hasher(
            seq.size_hint().unwrap_or(0),
            FastBuildHasher,
        );
        while let Some(coord) = seq.next_element_seed(TileEntrySeed { limit: self.limit })? {
            if let Some(c) = coord {
                out.insert(c);
            }
        }
        Ok(out)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = TileSet::with_capacity_and_hasher(
            map.size_hint().unwrap_or(0),
            FastBuildHasher,
        );
        while let Some(coord) = map.next_key_seed(TileEntrySeed { limit: self.limit })? {
            let _: IgnoredAny = map.next_value()?;
            if let Some(c) = coord {
                out.insert(c);
            }
        }
        Ok(out)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(TileSet::with_hasher(FastBuildHasher))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(TileSet::with_hasher(FastBuildHasher))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(TileSet::with_hasher(FastBuildHasher))
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(TileSet::with_hasher(FastBuildHasher))
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(TileSet::with_hasher(FastBuildHasher))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(TileSet::with_hasher(FastBuildHasher))
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(TileSet::with_hasher(FastBuildHasher))
    }
}

struct TileSetSeed {
    limit: u32,
}

impl<'de> DeserializeSeed<'de> for TileSetSeed {
    type Value = TileSet;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(TileSetVisitor { limit: self.limit })
    }
}

struct RawTilesVisitor {
    skip_z17: bool,
}

impl<'de> Visitor<'de> for RawTilesVisitor {
    type Value = (TileSet, TileSet);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("raw tile map")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut z14 = TileSet::with_hasher(FastBuildHasher);
        let mut z17 = TileSet::with_hasher(FastBuildHasher);
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "14" => {
                    z14 = map.next_value_seed(TileSetSeed {
                        limit: 1u32 << ZOOM_SQUADRAT,
                    })?;
                }
                "17" if !self.skip_z17 => {
                    z17 = map.next_value_seed(TileSetSeed {
                        limit: 1u32 << ZOOM_SQUADRATINHO,
                    })?;
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        Ok((z14, z17))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok((
            TileSet::with_hasher(FastBuildHasher),
            TileSet::with_hasher(FastBuildHasher),
        ))
    }
}

struct RawTilesSeed {
    skip_z17: bool,
}

impl<'de> DeserializeSeed<'de> for RawTilesSeed {
    type Value = (TileSet, TileSet);

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_any(RawTilesVisitor {
            skip_z17: self.skip_z17,
        })
    }
}

struct AnonymousPayload {
    timestamp: Option<u64>,
    z17_locked: bool,
    z14_tiles: TileSet,
    z17_tiles: TileSet,
}

struct AnonymousRootVisitor;

impl<'de> Visitor<'de> for AnonymousRootVisitor {
    type Value = AnonymousPayload;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut timestamp = None;
        let mut z17_locked = false;
        let mut z14_tiles = TileSet::with_hasher(FastBuildHasher);
        let mut z17_tiles = TileSet::with_hasher(FastBuildHasher);

        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "timestamp" => {
                    timestamp = map.next_value_seed(TimestampSeed)?;
                }
                "locked" => {
                    z17_locked = map.next_value_seed(LockedSeed)?;
                    if z17_locked && !z17_tiles.is_empty() {
                        z17_tiles = TileSet::with_hasher(FastBuildHasher);
                    }
                }
                "raw" => {
                    let (t14, t17) = map.next_value_seed(RawTilesSeed {
                        skip_z17: z17_locked,
                    })?;
                    z14_tiles = t14;
                    z17_tiles = t17;
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        if z17_locked {
            z17_tiles = TileSet::with_hasher(FastBuildHasher);
        }
        Ok(AnonymousPayload {
            timestamp,
            z17_locked,
            z14_tiles,
            z17_tiles,
        })
    }
}

struct AnonymousRootSeed;
impl<'de> DeserializeSeed<'de> for AnonymousRootSeed {
    type Value = AnonymousPayload;

    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_map(AnonymousRootVisitor)
    }
}

/// Parses the JSON payload from `GET /anonymous/squadrants/{uid}` via a streaming `serde` visitor
/// (zero intermediate `serde_json::Value` DOM allocations for 100k+ tiles).
pub fn parse_anonymous_response(uid: &str, json_text: &str) -> Result<SquadratsDataset, String> {
    let mut de = serde_json::Deserializer::from_str(json_text);
    let parsed = AnonymousRootSeed
        .deserialize(&mut de)
        .map_err(|e| format!("Invalid Squadrats response: {e}"))?;
    de.end()
        .map_err(|e| format!("Invalid Squadrats response: {e}"))?;

    if parsed.z14_tiles.is_empty() && parsed.z17_tiles.is_empty() {
        return Err("No visited tiles found for this Squadrats UID.".to_owned());
    }

    Ok(SquadratsDataset::from_tile_sets(
        SquadratsSource::AnonymousUid(uid.to_owned()),
        parsed.timestamp,
        parsed.z14_tiles,
        parsed.z17_tiles,
        parsed.z17_locked,
    ))
}

/// Fetches visited Squadrats & Squadratinhos directly from Squadrats's CORS-enabled endpoint.
pub async fn fetch_squadrats_anonymous(uid: &str) -> Result<SquadratsDataset, String> {
    let url = format!("https://mainframe-api.squadrats.com/anonymous/squadrants/{uid}");
    let resp = Request::get(&url)
        .send()
        .await
        .map_err(|e| format!("Could not reach Squadrats: {e}"))?;
    if resp.status() == 404 {
        return Err("Squadrats UID not found. Double-check your ID or share link.".to_owned());
    }
    if !resp.ok() {
        return Err(format!("Squadrats returned HTTP {}.", resp.status()));
    }
    let text = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading Squadrats response: {e}"))?;
    parse_anonymous_response(uid, &text)
}

/// Scanline-fills a rectilinear slippy-tile polygon (outer ring + optional hole rings) in integer tile coordinates.
/// Each ring is a sequence of `(lon, lat)` vertices snapped to the slippy-map grid at `zoom`.
fn rasterize_rectilinear_polygon(
    outer: &[(f64, f64)],
    holes: &[Vec<(f64, f64)>],
    zoom: u8,
    out: &mut TileSet,
) {
    let max_coord = 1i64 << zoom;
    let snap_ring = |ring: &[(f64, f64)]| -> Vec<(i64, i64)> {
        ring.iter()
            .map(|&(lon, lat)| {
                let (fx, fy) = lon_lat_to_tile_f64(lon, lat, zoom);
                (
                    (fx.round() as i64).clamp(0, max_coord),
                    (fy.round() as i64).clamp(0, max_coord),
                )
            })
            .collect()
    };

    // Collect vertical edges from outer ring and all holes (even-odd fill handles holes automatically!)
    let mut rings = Vec::with_capacity(1 + holes.len());
    rings.push(snap_ring(outer));
    for h in holes {
        rings.push(snap_ring(h));
    }

    let mut min_y = i64::MAX;
    let mut max_y = i64::MIN;
    let mut vertical_edges: Vec<(i64, i64, i64)> = Vec::new(); // (x, y_lo, y_hi)

    for ring in &rings {
        if ring.len() < 3 {
            continue;
        }
        for i in 0..ring.len() {
            let (x0, y0) = ring[i];
            let (x1, y1) = ring[(i + 1) % ring.len()];
            if x0 == x1 && y0 != y1 {
                let (lo, hi) = if y0 < y1 { (y0, y1) } else { (y1, y0) };
                min_y = min_y.min(lo);
                max_y = max_y.max(hi);
                vertical_edges.push((x0, lo, hi));
            }
        }
    }

    if vertical_edges.is_empty() || min_y >= max_y {
        return;
    }

    // Active-edge sweep: sort vertical edges by `lo` once so each row touches only active edges
    // instead of scanning all edges per row (prevents WASM UI freezes on large z17 exports).
    vertical_edges.sort_unstable_by_key(|&(_, lo, _)| lo);
    let limit = (1u32 << zoom) - 1;
    let start_y = min_y.max(0);
    let end_y = max_y.min(i64::from(limit) + 1);
    let mut active: Vec<(i64, i64)> = Vec::new(); // (x, y_hi)
    let mut edge_idx = 0usize;
    let mut xs = Vec::new();

    for y in start_y..end_y {
        while edge_idx < vertical_edges.len() && vertical_edges[edge_idx].1 <= y {
            let (x, _, hi) = vertical_edges[edge_idx];
            if hi > y {
                active.push((x, hi));
            }
            edge_idx += 1;
        }
        active.retain(|&(_, hi)| hi > y);
        if active.is_empty() {
            continue;
        }
        xs.clear();
        xs.extend(active.iter().map(|&(x, _)| x));
        xs.sort_unstable();
        for span in xs.as_chunks::<2>().0 {
            let x_start = span[0].max(0);
            let x_end = span[1].min(max_coord);
            for x in x_start..x_end {
                if x <= i64::from(limit) {
                    out.insert(TileCoord::new(x as u32, y as u32));
                }
            }
        }
    }
}

fn parse_geojson_ring(val: &serde_json::Value) -> Vec<(f64, f64)> {
    val.as_array()
        .map(|pts| {
            pts.iter()
                .filter_map(|p| {
                    let a = p.as_array()?;
                    let lon = a.first()?.as_f64()?;
                    let lat = a.get(1)?.as_f64()?;
                    (lon.is_finite() && lat.is_finite()).then_some((lon, lat))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Parses a Squadrats GeoJSON export (`FeatureCollection` with `squadrats` / `squadratinhos` layers).
pub fn parse_squadrats_geojson(filename: &str, text: &str) -> Result<SquadratsDataset, String> {
    let val: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("Invalid GeoJSON file: {e}"))?;
    let features = val
        .get("features")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "GeoJSON is missing a `features` array.".to_owned())?;

    let mut z14_tiles = TileSet::with_hasher(FastBuildHasher);
    let mut z17_tiles = TileSet::with_hasher(FastBuildHasher);

    for feat in features {
        let name = feat
            .get("properties")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let (zoom, target) = match name.as_str() {
            "squadrats" => (ZOOM_SQUADRAT, &mut z14_tiles),
            "squadratinhos" => (ZOOM_SQUADRATINHO, &mut z17_tiles),
            _ => continue,
        };
        let Some(geom) = feat.get("geometry") else {
            continue;
        };
        let gtype = geom.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let Some(coords) = geom.get("coordinates").and_then(|c| c.as_array()) else {
            continue;
        };
        match gtype {
            "Polygon" => {
                if let Some(outer_val) = coords.first() {
                    let outer = parse_geojson_ring(outer_val);
                    let holes: Vec<Vec<(f64, f64)>> =
                        coords[1..].iter().map(parse_geojson_ring).collect();
                    rasterize_rectilinear_polygon(&outer, &holes, zoom, target);
                }
            }
            "MultiPolygon" => {
                for poly in coords {
                    if let Some(rings) = poly.as_array()
                        && let Some(outer_val) = rings.first()
                    {
                        let outer = parse_geojson_ring(outer_val);
                        let holes: Vec<Vec<(f64, f64)>> =
                            rings[1..].iter().map(parse_geojson_ring).collect();
                        rasterize_rectilinear_polygon(&outer, &holes, zoom, target);
                    }
                }
            }
            _ => {}
        }
    }

    if z14_tiles.is_empty() && z17_tiles.is_empty() {
        return Err(
            "No `squadrats` or `squadratinhos` polygon layers found in this GeoJSON.".to_owned(),
        );
    }

    let z17_locked = z17_tiles.is_empty();
    Ok(SquadratsDataset::from_tile_sets(
        SquadratsSource::ImportedFile(filename.to_owned()),
        None,
        z14_tiles,
        z17_tiles,
        z17_locked,
    ))
}

/// Matches an XML tag name case-insensitively, ignoring any optional namespace prefix (e.g. `kml:Placemark`).
fn xml_tag_name_matches(found: &str, wanted: &str) -> bool {
    let local = found.rsplit_once(':').map_or(found, |(_, tail)| tail);
    local.eq_ignore_ascii_case(wanted)
}

/// Extracts inner bodies of matching XML elements while skipping self-closing tags (`<tag/>`),
/// preventing tag-prefix collisions (`<nameSpace>`), and handling namespaces/case/closing whitespace.
fn extract_xml_tag_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let bytes = xml.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < len {
        let Some(rel_lt) = xml[i..].find('<') else {
            break;
        };
        let open_start = i + rel_lt;
        if xml[open_start..].starts_with("<!--") {
            if let Some(end_c) = xml[open_start + 4..].find("-->") {
                i = open_start + 4 + end_c + 3;
                continue;
            }
            break;
        }
        if xml[open_start..].starts_with("<![CDATA[") {
            if let Some(end_c) = xml[open_start + 9..].find("]]>") {
                i = open_start + 9 + end_c + 3;
                continue;
            }
            break;
        }
        let Some(rel_gt) = xml[open_start + 1..].find('>') else {
            break;
        };
        let open_end = open_start + 1 + rel_gt;
        let inner = xml[open_start + 1..open_end].trim();
        i = open_end + 1;

        if inner.is_empty() || inner.starts_with('/') || inner.starts_with('?') || inner.starts_with('!') {
            continue;
        }
        let self_closing = inner.ends_with('/');
        let tag_header = inner.trim_end_matches('/').trim_end();
        let name_end = tag_header
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(tag_header.len());
        let found_name = &tag_header[..name_end];
        if !xml_tag_name_matches(found_name, tag) || self_closing {
            continue;
        }

        // Scan forward for the matching closing tag at depth 0
        let body_start = i;
        let mut depth = 1usize;
        let mut scan = i;
        let mut body_end = None;
        while scan < len {
            let Some(r_lt) = xml[scan..].find('<') else {
                break;
            };
            let pos = scan + r_lt;
            if xml[pos..].starts_with("<!--") {
                if let Some(end_c) = xml[pos + 4..].find("-->") {
                    scan = pos + 4 + end_c + 3;
                    continue;
                }
                break;
            }
            if xml[pos..].starts_with("<![CDATA[") {
                if let Some(end_c) = xml[pos + 9..].find("]]>") {
                    scan = pos + 9 + end_c + 3;
                    continue;
                }
                break;
            }
            let Some(r_gt) = xml[pos + 1..].find('>') else {
                break;
            };
            let end_gt = pos + 1 + r_gt;
            let raw_tag = xml[pos + 1..end_gt].trim();
            scan = end_gt + 1;

            if let Some(closing) = raw_tag.strip_prefix('/') {
                let cname = closing.trim();
                if xml_tag_name_matches(cname, tag) {
                    depth -= 1;
                    if depth == 0 {
                        body_end = Some(pos);
                        i = scan;
                        break;
                    }
                }
            } else if !raw_tag.ends_with('/')
                && !raw_tag.starts_with('?')
                && !raw_tag.starts_with('!')
            {
                let ne = raw_tag
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(raw_tag.len());
                if xml_tag_name_matches(&raw_tag[..ne], tag) {
                    depth += 1;
                }
            }
        }
        if let Some(end_pos) = body_end {
            out.push(&xml[body_start..end_pos]);
        }
    }
    out
}

fn strip_cdata(text: &str) -> &str {
    let trimmed = text.trim();
    trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .map_or(trimmed, str::trim)
}

fn parse_kml_coords(coord_text: &str) -> Vec<(f64, f64)> {
    coord_text
        .split_whitespace()
        .filter_map(|token| {
            let mut parts = token.split(',');
            let lon: f64 = parts.next()?.parse().ok()?;
            let lat: f64 = parts.next()?.parse().ok()?;
            (lon.is_finite() && lat.is_finite()).then_some((lon, lat))
        })
        .collect()
}

/// Parses a Squadrats KML export (downloaded from Squadrats's "Download KML" button).
pub fn parse_squadrats_kml(filename: &str, text: &str) -> Result<SquadratsDataset, String> {
    let mut z14_tiles = TileSet::with_hasher(FastBuildHasher);
    let mut z17_tiles = TileSet::with_hasher(FastBuildHasher);

    for placemark in extract_xml_tag_blocks(text, "Placemark") {
        let name = extract_xml_tag_blocks(placemark, "name")
            .first()
            .map(|s| strip_cdata(s).to_ascii_lowercase())
            .unwrap_or_default();
        let (zoom, target) = match name.as_str() {
            "squadrats" => (ZOOM_SQUADRAT, &mut z14_tiles),
            "squadratinhos" => (ZOOM_SQUADRATINHO, &mut z17_tiles),
            _ => continue,
        };
        for polygon in extract_xml_tag_blocks(placemark, "Polygon") {
            let outer_ring = extract_xml_tag_blocks(polygon, "outerBoundaryIs")
                .first()
                .and_then(|b| extract_xml_tag_blocks(b, "coordinates").first().copied())
                .map(parse_kml_coords)
                .unwrap_or_default();
            if outer_ring.len() < 3 {
                continue;
            }
            let holes: Vec<Vec<(f64, f64)>> = extract_xml_tag_blocks(polygon, "innerBoundaryIs")
                .into_iter()
                .filter_map(|b| extract_xml_tag_blocks(b, "coordinates").first().copied())
                .map(parse_kml_coords)
                .filter(|r| r.len() >= 3)
                .collect();
            rasterize_rectilinear_polygon(&outer_ring, &holes, zoom, target);
        }
    }

    if z14_tiles.is_empty() && z17_tiles.is_empty() {
        return Err(
            "No `squadrats` or `squadratinhos` polygons found in this KML file.".to_owned(),
        );
    }

    let z17_locked = z17_tiles.is_empty();
    Ok(SquadratsDataset::from_tile_sets(
        SquadratsSource::ImportedFile(filename.to_owned()),
        None,
        z14_tiles,
        z17_tiles,
        z17_locked,
    ))
}

/// Auto-detects and parses a Squadrats `.geojson`, `.json`, or `.kml` export file.
pub fn parse_squadrats_file(filename: &str, text: &str) -> Result<SquadratsDataset, String> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lower = filename.to_ascii_lowercase();
    let trimmed = clean.trim_start();
    if lower.ends_with(".kml") || trimmed.starts_with('<') {
        parse_squadrats_kml(filename, clean)
    } else if trimmed.starts_with('{') {
        // Support both GeoJSON FeatureCollection and raw `/anonymous/squadrants/{uid}` JSON snapshots
        if clean.contains("\"FeatureCollection\"") {
            parse_squadrats_geojson(filename, clean)
        } else {
            parse_anonymous_response(filename, clean).map(|mut ds| {
                ds.source = SquadratsSource::ImportedFile(filename.to_owned());
                ds
            })
        }
    } else {
        Err("Unsupported file format. Please select a Squadrats .geojson or .kml export.".to_owned())
    }
}

/// Returns `true` when a dropped/selected filename looks like a Squadrats export (`.geojson` or `.kml`).
pub fn is_squadrats_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".geojson") || lower.ends_with(".kml")
}

/// Loads Squadrats data for `raw_input` (raw UID or Squadrats URL):
/// 1. Validates & extracts the UID without clobbering a working saved UID until data loads.
/// 2. Immediately hydrates from IndexedDB cache (if `!force_refresh`) for instant startup / offline mode.
/// 3. Fetches fresh data from `GET /anonymous/squadrants/{uid}` and updates IndexedDB + UI if newer.
pub fn sync_squadrats_uid(state: UiState, raw_input: &str, force_refresh: bool) {
    let Some(uid) = extract_squadrats_uid(raw_input) else {
        state.squadrats_status.set(None);
        state.squadrats_error.set(Some(
            "Paste the full link from My achievements or enter your Squadrats UID.".to_owned(),
        ));
        return;
    };

    let prev_uid = state.squadrats_prefs.get_untracked().uid;
    let seq = state.squadrats_seq.get_untracked() + 1;
    state.squadrats_seq.set(seq);
    state.squadrats_error.set(None);
    state.squadrats_loading.set(true);
    state.squadrats_status.set(Some(if force_refresh {
        "Refreshing tiles from Squadrats…".to_owned()
    } else {
        "Loading Squadrats tiles…".to_owned()
    }));

    spawn_local(async move {
        let mut cached_ts: Option<u64> = None;
        let mut loaded_for_uid = false;
        let mut prev_cleared = false;

        let commit_uid = |state: UiState, uid: &str, prev_uid: &str, prev_cleared: &mut bool| {
            // Startup sync and Refresh respect an intentionally hidden layer; only reveal on a new UID.
            if state.squadrats_prefs.get_untracked().uid != uid {
                state.squadrats_prefs.update(|p| {
                    p.uid = uid.to_owned();
                    p.visible = true;
                });
            }
            if !*prev_cleared && !prev_uid.is_empty() && prev_uid != uid {
                *prev_cleared = true;
                let stale = prev_uid.to_owned();
                spawn_local(async move {
                    map_bridge::clear_squadrats_cache(&stale).await;
                });
            }
        };

        if !force_refresh
            && let Some(cached) = map_bridge::load_squadrats_cache(&uid).await
        {
            if state.squadrats_seq.get_untracked() != seq {
                return;
            }
            cached_ts = cached.timestamp_ms;
            loaded_for_uid = true;
            let ds = SquadratsDataset::from_tile_sets(
                SquadratsSource::AnonymousUid(uid.clone()),
                cached.timestamp_ms,
                cached.z14_tiles,
                cached.z17_tiles,
                cached.z17_locked,
            );
            state.squadrats_dataset.set(Some(ds));
            commit_uid(state, &uid, &prev_uid, &mut prev_cleared);
            state
                .squadrats_status
                .set(Some("Loaded from cache · checking for updates…".to_owned()));
        }

        match fetch_squadrats_anonymous(&uid).await {
            Ok(fresh) => {
                if state.squadrats_seq.get_untracked() != seq {
                    return;
                }
                let unchanged = loaded_for_uid && cached_ts.is_some() && fresh.timestamp_ms == cached_ts;
                let z14_n = fresh.z14.total;
                let z17_n = fresh.z17.total;
                let locked_note = if fresh.z17_locked {
                    " (Squadratinhos locked)"
                } else {
                    ""
                };
                if !unchanged {
                    map_bridge::save_squadrats_cache(&uid, &fresh).await;
                    if state.squadrats_seq.get_untracked() != seq {
                        return;
                    }
                    state.squadrats_dataset.set(Some(fresh));
                }
                commit_uid(state, &uid, &prev_uid, &mut prev_cleared);
                state.squadrats_loading.set(false);
                state.squadrats_error.set(None);
                state.squadrats_status.set(Some(if z17_n > 0 {
                    format!("Synced {z14_n} Squadrats · {z17_n} Squadratinhos{locked_note}")
                } else {
                    format!("Synced {z14_n} Squadrats{locked_note}")
                }));
            }
            Err(err) => {
                if state.squadrats_seq.get_untracked() != seq {
                    return;
                }
                state.squadrats_loading.set(false);
                let still_same_account = loaded_for_uid
                    || state.squadrats_dataset.with_untracked(|ds| {
                        matches!(ds.as_ref().map(|d| &d.source), Some(SquadratsSource::AnonymousUid(cur)) if cur == &uid)
                    });
                if still_same_account {
                    // Offline or transient failure while this UID's cache/data is already loaded
                    state
                        .squadrats_status
                        .set(Some("Offline cache active (sync failed)".to_owned()));
                    state.squadrats_error.set(Some(err));
                } else {
                    state.squadrats_status.set(None);
                    state.squadrats_error.set(Some(err));
                }
            }
        }
    });
}

/// Imports a local Squadrats `.geojson` or `.kml` file as a fallback data source.
pub fn import_squadrats_file(state: UiState, file: web_sys::File, reveal_panel: bool) {
    let filename = file.name();
    let seq = state.squadrats_seq.get_untracked() + 1;
    state.squadrats_seq.set(seq);
    state.squadrats_loading.set(true);
    state.squadrats_error.set(None);
    state
        .squadrats_status
        .set(Some(format!("Importing {filename}…")));

    spawn_local(async move {
        let report_err = |msg: String| {
            state.squadrats_status.set(None);
            state.squadrats_error.set(Some(msg.clone()));
            if reveal_panel {
                state.error.set(Some(msg));
            }
        };

        let Ok(val) = JsFuture::from(file.text()).await else {
            if state.squadrats_seq.get_untracked() == seq {
                state.squadrats_loading.set(false);
                report_err(format!("Could not read {filename}."));
            }
            return;
        };
        let Some(text) = val.as_string() else {
            if state.squadrats_seq.get_untracked() == seq {
                state.squadrats_loading.set(false);
                report_err(format!("File {filename} is not valid UTF-8 text."));
            }
            return;
        };
        if state.squadrats_seq.get_untracked() != seq {
            return;
        }
        state.squadrats_loading.set(false);
        match parse_squadrats_file(&filename, &text) {
            Ok(ds) => {
                let z14_n = ds.z14.total;
                let z17_n = ds.z17.total;
                let old_uid = state.squadrats_prefs.get_untracked().uid;
                state.squadrats_dataset.set(Some(ds));
                state.squadrats_prefs.update(|p| {
                    p.uid.clear();
                    p.visible = true;
                });
                if !old_uid.is_empty() {
                    spawn_local(async move {
                        map_bridge::clear_squadrats_cache(&old_uid).await;
                    });
                }
                state.squadrats_error.set(None);
                state.squadrats_status.set(Some(if z17_n > 0 {
                    format!("Imported {z14_n} Squadrats · {z17_n} Squadratinhos from {filename}")
                } else {
                    format!("Imported {z14_n} Squadrats from {filename}")
                }));
                if reveal_panel {
                    state.explore_section.set(ExploreSection::Squadrats);
                    state.sidebar_tab.set(SidebarTab::Explore);
                    state.sidebar_open.set(true);
                }
            }
            Err(err) => {
                report_err(err);
            }
        }
    });
}

/// Disconnects Squadrats, clears active overlay state, and removes cached tiles for the UID.
pub fn disconnect_squadrats(state: UiState) {
    let old_uid = state.squadrats_prefs.get_untracked().uid;
    let active_uid = state.squadrats_dataset.with_untracked(|ds| match &ds.as_ref()?.source {
        SquadratsSource::AnonymousUid(id) => Some(id.clone()),
        SquadratsSource::ImportedFile(_) => None,
    });
    state.squadrats_seq.update(|s| *s += 1);
    state.squadrats_loading.set(false);
    state.squadrats_error.set(None);
    state.squadrats_status.set(None);
    state.squadrats_dataset.set(None);
    state.squadrats_route_impact.set(None);
    state.squadrats_prefs.update(|p| {
        p.uid.clear();
        p.visible = false;
    });
    for id in [Some(old_uid), active_uid].into_iter().flatten() {
        if !id.is_empty() {
            spawn_local(async move {
                map_bridge::clear_squadrats_cache(&id).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_uid_accepts_raw_ids_and_squadrats_urls() {
        let uid = "imaIKVVuJmh2n7pv57YR0UAr1Il2";
        assert_eq!(extract_squadrats_uid(uid).as_deref(), Some(uid));
        assert_eq!(
            extract_squadrats_uid(&format!(
                "https://mainframe-api.squadrats.com/anonymous/squadrants/{uid}"
            ))
            .as_deref(),
            Some(uid)
        );
        assert_eq!(
            extract_squadrats_uid(&format!("https://squadrats.com/map/{uid}?z=14")).as_deref(),
            Some(uid)
        );
        assert_eq!(
            extract_squadrats_uid(&format!(
                "https://squadrats.org/s/abc/trophies/{uid}/1798307656074.geojson"
            ))
            .as_deref(),
            Some(uid)
        );
        assert_eq!(extract_squadrats_uid(""), None);
        assert_eq!(extract_squadrats_uid("short"), None);
    }

    #[test]
    fn slippy_tile_roundtrip_and_dda_corner_clip() {
        // Frankfurt coordinates should map to known z14 tile around (8587, 5547)
        let t = lon_lat_to_tile(8.682, 50.109, ZOOM_SQUADRAT);
        let (w, s, e, n) = tile_to_bounds(t.x, t.y, ZOOM_SQUADRAT);
        assert!(8.682 >= w && 8.682 <= e);
        assert!(50.109 >= s && 50.109 <= n);

        // Straight segment slicing diagonally across a tile whose interior has no vertex
        let (w0, s0, e0, n0) = tile_to_bounds(8587, 5547, ZOOM_SQUADRAT);
        let (_, _, e1, _) = tile_to_bounds(8588, 5547, ZOOM_SQUADRAT);
        let (_, s1, _, _) = tile_to_bounds(8587, 5548, ZOOM_SQUADRAT);
        // Starting 10% above the south edge crosses it first. Starting 20%
        // above it crosses the east edge first, clipping the opposite tile.
        let p1 = (e0 + (e1 - e0) * 0.8, s1 + (s0 - s1) * 0.5);
        for (height, middle) in [
            (0.1, TileCoord::new(8587, 5548)),
            (0.2, TileCoord::new(8588, 5547)),
        ] {
            let p0 = (w0 + (e0 - w0) * 0.8, s0 + (n0 - s0) * height);
            let crossed = tiles_crossed_by_coords(&[p0, p1], ZOOM_SQUADRAT);
            let expected: TileSet =
                [TileCoord::new(8587, 5547), middle, TileCoord::new(8588, 5548)]
                    .into_iter()
                    .collect();
            assert_eq!(crossed, expected);
        }
    }

    #[test]
    fn yard_ubersquadrat_targets_and_route_upgrade_match_rules() {
        // Build a 3x3 square at (100..=102, 200..=202) -> Yard = 1 (101, 201), Uber = 3x3
        let mut z14 = TileSet::default();
        for x in 100..=102 {
            for y in 200..=202 {
                z14.insert(TileCoord::new(x, y));
            }
        }
        // Add (103, 200) and (103, 202), leaving (103, 201) as a 1-tile Yard gap for frontier tile (102, 201)
        z14.insert(TileCoord::new(103, 200));
        z14.insert(TileCoord::new(103, 202));

        let ds = SquadratsDataset::from_tile_sets(
            SquadratsSource::AnonymousUid("testuser1234".into()),
            Some(1234),
            z14,
            TileSet::default(),
            true,
        );
        assert_eq!(ds.z14.total, 11);
        assert_eq!(ds.z14.yard_size, 1);
        assert_eq!(ds.z14.uber, Some(UberSquare { x: 100, y: 200, size: 3 }));
        assert!(ds.z14.yard_targets.contains(&TileCoord::new(103, 201)));

        // Route visiting (103, 201) + bottom row (100..=103, 203) upgrades Yard (+1+) and Uber 3->4!
        let mut pts = Vec::new();
        for (tx, ty) in [(103, 201), (103, 203), (100, 203)] {
            let (w, s, e, n) = tile_to_bounds(tx, ty, ZOOM_SQUADRAT);
            pts.push(((w + e) * 0.5, (s + n) * 0.5));
        }
        let impact = analyze_coords_impact(&ds, &pts);
        assert!(impact.new_z14.contains(&TileCoord::new(103, 201)));
        assert!(impact.z14_yard_gain >= 1);
        assert_eq!(impact.z14_uber_before, 3);
        assert_eq!(impact.z14_uber_after, 4);
    }

    #[test]
    fn geojson_and_kml_import_rasterize_rectilinear_polygons_with_holes() {
        // 3x3 square (10..13, 20..23) with a 1x1 hole at (11, 21) -> 8 tiles
        let (w_out, _, _, n_out) = tile_to_bounds(10, 20, ZOOM_SQUADRAT);
        let (_, s_out, e_out, _) = tile_to_bounds(12, 22, ZOOM_SQUADRAT);
        let (w_in, s_in, e_in, n_in) = tile_to_bounds(11, 21, ZOOM_SQUADRAT);

        let geojson = serde_json::json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": { "name": "squadrats", "size": 8 },
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [
                        [[w_out, n_out], [e_out, n_out], [e_out, s_out], [w_out, s_out], [w_out, n_out]],
                        [[w_in, n_in], [e_in, n_in], [e_in, s_in], [w_in, s_in], [w_in, n_in]]
                    ]
                }
            }]
        })
        .to_string();

        let ds = parse_squadrats_file("export.geojson", &geojson).unwrap();
        assert_eq!(ds.z14.total, 8);
        assert!(!ds.z14_tiles.contains(&TileCoord::new(11, 21)));
        assert!(ds.z14_tiles.contains(&TileCoord::new(10, 20)));
        assert!(ds.z14_tiles.contains(&TileCoord::new(12, 22)));

        let kml = format!(
            r#"<kml><Document><Placemark><name>squadrats</name><Polygon>
            <outerBoundaryIs><LinearRing><coordinates>{w_out},{n_out},0 {e_out},{n_out},0 {e_out},{s_out},0 {w_out},{s_out},0 {w_out},{n_out},0</coordinates></LinearRing></outerBoundaryIs>
            <innerBoundaryIs><LinearRing><coordinates>{w_in},{n_in},0 {e_in},{n_in},0 {e_in},{s_in},0 {w_in},{s_in},0 {w_in},{n_in},0</coordinates></LinearRing></innerBoundaryIs>
            </Polygon></Placemark></Document></kml>"#
        );
        let ds_kml = parse_squadrats_file("export.kml", &kml).unwrap();
        assert_eq!(ds_kml.z14_tiles, ds.z14_tiles);
    }

    #[test]
    fn parse_anonymous_response_handles_locked_z17() {
        let payload = r#"{
            "raw": { "14": ["8671-5389", "8671-5388"], "17": ["69374-43103"] },
            "timestamp": 1798307656074,
            "locked": ["17"]
        }"#;
        let ds = parse_anonymous_response("user12345678", payload).unwrap();
        assert_eq!(ds.z14.total, 2);
        assert!(ds.z17_locked);
        assert!(ds.z17_tiles.is_empty());
        assert_eq!(ds.timestamp_ms, Some(1798307656074));

        // Explicit JSON nulls and UTF-8 BOM must not break parsing
        let null_payload = "\u{feff}{\"raw\":{\"14\":[\"10-20\"],\"17\":null},\"timestamp\":null,\"locked\":null}";
        let ds2 = parse_squadrats_file("snapshot.json", null_payload).unwrap();
        assert_eq!(ds2.z14.total, 1);
        assert!(!ds2.z17_locked);
        assert!(ds2.z17_tiles.is_empty());
    }

    #[test]
    fn yard_targets_find_donut_holes_and_never_emit_out_of_bounds_border_tiles() {
        // 5x5 block at (100..=104, 200..=204) with a 1-tile donut hole at (102, 202)
        // Yard has the 8 tiles surrounding (102, 202) inside (101..=103, 201..=203) minus (102, 202)
        let mut tiles = TileSet::default();
        for x in 100..=104 {
            for y in 200..=204 {
                if (x, y) != (102, 202) {
                    tiles.insert(TileCoord::new(x, y));
                }
            }
        }
        let trophies = compute_layer_trophies(&tiles, ZOOM_SQUADRAT);
        assert!(trophies.yard_targets.contains(&TileCoord::new(102, 202)));

        // East/south world-border 3x3 block at (max-2..=max, max-2..=max) must never emit x == limit or y == limit
        let limit = 1u32 << ZOOM_SQUADRAT;
        let max_idx = limit - 1;
        let mut border = TileSet::default();
        for x in (max_idx - 2)..=max_idx {
            for y in (max_idx - 2)..=max_idx {
                border.insert(TileCoord::new(x, y));
            }
        }
        let border_trophies = compute_layer_trophies(&border, ZOOM_SQUADRAT);
        assert_eq!(border_trophies.yard_size, 1);
        assert!(
            border_trophies
                .yard_targets
                .iter()
                .all(|t| t.x < limit && t.y < limit)
        );
    }

    #[test]
    fn kml_parser_handles_self_closing_tags_prefixes_namespaces_and_cdata() {
        let (w, s, e, n) = tile_to_bounds(50, 60, ZOOM_SQUADRAT);
        let kml = format!(
            r#"<kml:kml xmlns:kml="http://www.opengis.net/kml/2.2">
            <kml:Document>
              <kml:Placemark id="1">
                <nameSpace>ignored</nameSpace>
                <kml:description/>
                <kml:name><![CDATA[Squadrats]]></kml:name>
                <kml:Polygon>
                  <kml:outerBoundaryIs><kml:LinearRing>
                    <kml:coordinates>{w},{n},0 {e},{n},0 {e},{s},0 {w},{s},0 {w},{n},0</kml:coordinates>
                  </kml:LinearRing></kml:outerBoundaryIs>
                  <kml:innerBoundaryIs/>
                </kml:Polygon>
              </kml:Placemark>
            </kml:Document></kml:kml>"#
        );
        let ds = parse_squadrats_file("export.kml", &kml).unwrap();
        assert_eq!(ds.z14.total, 1);
        assert!(ds.z14_tiles.contains(&TileCoord::new(50, 60)));
    }

    /// Brute-force reference Yard + Übersquadrat implementation for differential testing.
    fn ref_yard_and_uber(tiles: &TileSet, zoom: u8) -> (usize, Option<UberSquare>) {
        let limit = 1u32 << zoom;
        let mut yc = HashSet::new();
        for &t in tiles {
            if t.x > 0
                && t.y > 0
                && t.x + 1 < limit
                && t.y + 1 < limit
                && tiles.contains(&TileCoord::new(t.x - 1, t.y))
                && tiles.contains(&TileCoord::new(t.x + 1, t.y))
                && tiles.contains(&TileCoord::new(t.x, t.y - 1))
                && tiles.contains(&TileCoord::new(t.x, t.y + 1))
            {
                yc.insert(t);
            }
        }
        let mut seen = HashSet::new();
        let mut best_yard = 0usize;
        for &start in &yc {
            if !seen.insert(start) {
                continue;
            }
            let mut sz = 0usize;
            let mut q = VecDeque::from([start]);
            while let Some(c) = q.pop_front() {
                sz += 1;
                for nb in [
                    c.x.checked_sub(1).map(|nx| TileCoord::new(nx, c.y)),
                    (c.x + 1 < limit).then(|| TileCoord::new(c.x + 1, c.y)),
                    c.y.checked_sub(1).map(|ny| TileCoord::new(c.x, ny)),
                    (c.y + 1 < limit).then(|| TileCoord::new(c.x, c.y + 1)),
                ]
                .into_iter()
                .flatten()
                {
                    if yc.contains(&nb) && seen.insert(nb) {
                        q.push_back(nb);
                    }
                }
            }
            best_yard = best_yard.max(sz);
        }

        let mut sorted: Vec<TileCoord> = tiles.iter().copied().collect();
        sorted.sort_unstable();
        let mut dp: HashMap<TileCoord, u32> = HashMap::new();
        let mut best_size = 0u32;
        let mut best_br = TileCoord::new(0, 0);
        for t in sorted {
            let side = if t.x > 0 && t.y > 0 {
                let a = dp.get(&TileCoord::new(t.x - 1, t.y)).copied().unwrap_or(0);
                let b = dp.get(&TileCoord::new(t.x, t.y - 1)).copied().unwrap_or(0);
                let c = dp.get(&TileCoord::new(t.x - 1, t.y - 1)).copied().unwrap_or(0);
                1 + a.min(b).min(c)
            } else {
                1
            };
            dp.insert(t, side);
            if side > best_size {
                best_size = side;
                best_br = t;
            }
        }
        let uber = (best_size > 0).then(|| UberSquare {
            x: best_br.x - (best_size - 1),
            y: best_br.y - (best_size - 1),
            size: best_size,
        });
        (best_yard, uber)
    }

    #[test]
    fn incremental_yard_dsu_and_bounded_uber_match_bruteforce_on_random_and_adversarial_cases() {
        let mut seed: u64 = 0x5eed_cafe_1234_5678;
        let mut next_u32 = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };

        let check_case = |label: &str, base: &TileSet, new_tiles: &[TileCoord], zoom: u8| {
            let base_trophies = compute_layer_trophies(base, zoom);
            let (ref_base_yard, ref_base_uber) = ref_yard_and_uber(base, zoom);
            assert_eq!(base_trophies.yard_size, ref_base_yard, "{label}: base yard");
            assert_eq!(base_trophies.uber, ref_base_uber, "{label}: base uber");

            let (yard_gain, uber_after) =
                compute_projected_deltas(base, &base_trophies, new_tiles, zoom);

            let limit = 1u32 << zoom;
            let mut combined = base.clone();
            for &t in new_tiles {
                if t.x < limit && t.y < limit {
                    combined.insert(t);
                }
            }
            let (ref_after_yard, ref_after_uber) = ref_yard_and_uber(&combined, zoom);
            let ref_uber_size = ref_after_uber.map_or(0, |u| u.size);
            assert_eq!(
                yard_gain,
                ref_after_yard.saturating_sub(ref_base_yard),
                "{label}: yard_gain mismatch"
            );
            assert_eq!(uber_after, ref_uber_size, "{label}: uber_after mismatch");
        };

        // Adversarial 1: Two disjoint newly_surrounded tiles bridging through the SAME base component C1 to C2
        {
            let mut base = TileSet::default();
            // Main Yard: 5x5 block at (100..=104, 100..=104) -> yard_size = 9
            for x in 100..=104 {
                for y in 100..=104 {
                    base.insert(TileCoord::new(x, y));
                }
            }
            // Backyard C1: 4x5 block at (120..=123, 100..=104) -> 2x3 = 6 yard tiles
            for x in 120..=123 {
                for y in 100..=104 {
                    base.insert(TileCoord::new(x, y));
                }
            }
            // Backyard C2: 4x5 block at (125..=128, 100..=104) -> 2x3 = 6 yard tiles
            for x in 125..=128 {
                for y in 100..=104 {
                    base.insert(TileCoord::new(x, y));
                }
            }
            // Route fills column 124 (bridging C1 and C2) AND touches opposite side of C1 at x=119
            // Combined C1(6) + C2(6) + bridge beats Main Yard(9)!
            let new_tiles: Vec<TileCoord> = (100..=104)
                .map(|y| TileCoord::new(124, y))
                .chain((100..=104).map(|y| TileCoord::new(119, y)))
                .collect();
            check_case("bridge_backyards_beats_main_yard", &base, &new_tiles, ZOOM_SQUADRAT);
        }

        // Adversarial 2: Existing backyard tile in candidates_to_check (must not double-count!)
        {
            let mut base = TileSet::default();
            for x in 10..=13 {
                for y in 10..=13 {
                    base.insert(TileCoord::new(x, y)); // 2x2 yard = 4
                }
            }
            for x in 20..=22 {
                for y in 10..=12 {
                    base.insert(TileCoord::new(x, y)); // 1x1 backyard at (21,11)
                }
            }
            // New tile adjacent to (22, 11) puts backyard (21, 11) or frontier (22, 11) in check set
            check_case(
                "backyard_no_double_count",
                &base,
                &[TileCoord::new(23, 11), TileCoord::new(22, 13)],
                ZOOM_SQUADRAT,
            );
        }

        // Adversarial 3: World borders (x=0, y=0, x=limit-1, y=limit-1) at both z14 and z17
        for zoom in [ZOOM_SQUADRAT, ZOOM_SQUADRATINHO] {
            let max_idx = (1u32 << zoom) - 1;
            let mut base = TileSet::default();
            for x in 0..=2 {
                for y in 0..=2 {
                    if (x, y) != (2, 1) {
                        base.insert(TileCoord::new(x, y));
                    }
                }
            }
            for x in (max_idx - 2)..=max_idx {
                for y in (max_idx - 2)..=max_idx {
                    if (x, y) != (max_idx - 2, max_idx - 1) {
                        base.insert(TileCoord::new(x, y));
                    }
                }
            }
            check_case(
                "world_borders",
                &base,
                &[
                    TileCoord::new(2, 1),
                    TileCoord::new(max_idx - 2, max_idx - 1),
                ],
                zoom,
            );
        }

        // Adversarial 4: Empty base (base_uber == 0, yard_size == 0) + unsorted/duplicate new_tiles
        {
            let base = TileSet::default();
            let mut new_tiles = Vec::new();
            for x in (50..=53).rev() {
                for y in (60..=63).rev() {
                    new_tiles.push(TileCoord::new(x, y));
                }
            }
            new_tiles.push(TileCoord::new(51, 61)); // duplicate
            check_case("empty_base_unsorted", &base, &new_tiles, ZOOM_SQUADRAT);
        }

        // 200 randomized differential trials across z14 and z17 (sparse, dense, archipelagos, exact margin)
        for trial in 0..200 {
            let zoom = if trial % 2 == 0 {
                ZOOM_SQUADRAT
            } else {
                ZOOM_SQUADRATINHO
            };
            let grid_w = 6 + (next_u32() % 18);
            let grid_h = 6 + (next_u32() % 18);
            let ox = if trial % 10 == 0 {
                0
            } else if trial % 10 == 1 {
                (1u32 << zoom) - grid_w
            } else {
                500 + (next_u32() % 200)
            };
            let oy = if trial % 10 == 0 {
                0
            } else if trial % 10 == 1 {
                (1u32 << zoom) - grid_h
            } else {
                500 + (next_u32() % 200)
            };
            let fill_pct = 20 + (next_u32() % 70);
            let mut base = TileSet::default();
            for dx in 0..grid_w {
                for dy in 0..grid_h {
                    if (next_u32() % 100) < fill_pct {
                        base.insert(TileCoord::new(ox + dx, oy + dy));
                    }
                }
            }
            let n_new = 1 + (next_u32() % 25) as usize;
            let mut new_tiles = Vec::with_capacity(n_new);
            for _ in 0..n_new {
                let t = TileCoord::new(ox + (next_u32() % grid_w), oy + (next_u32() % grid_h));
                if !base.contains(&t) {
                    new_tiles.push(t);
                }
            }
            if trial % 3 == 0 {
                new_tiles.sort_unstable();
                new_tiles.dedup();
            }
            check_case(&format!("random_trial_{trial}"), &base, &new_tiles, zoom);
        }
    }

    #[test]
    fn streaming_anonymous_parser_handles_object_maps_key_order_and_edge_cases() {
        // Object-map format + locked BEFORE raw + float timestamp + unknown fields + escaped key
        let payload = r#"{
            "extra": {"nested": [1, 2, 3]},
            "locked": [17],
            "timestamp": 1798307656074.5,
            "raw": {
                "14": {"8671-5389": 1, "8671\u002d5388": true, "bad": 0, "99999-1": 1},
                "17": {"69374-43103": 1}
            }
        }"#;
        let ds = parse_anonymous_response("user12345678", payload).unwrap();
        assert_eq!(ds.z14.total, 2);
        assert!(ds.z17_locked);
        assert!(ds.z17_tiles.is_empty());
        assert_eq!(ds.timestamp_ms, Some(1798307656074));

        // Mixed array/object + unlocked z17
        let payload2 = r#"{
            "raw": {
                "14": ["10-20", 123, null, "10-21"],
                "17": {"80-160": {}, "80-161": []}
            },
            "locked": []
        }"#;
        let ds2 = parse_anonymous_response("user12345678", payload2).unwrap();
        assert_eq!(ds2.z14.total, 2);
        assert_eq!(ds2.z17.total, 2);
        assert!(!ds2.z17_locked);

        // Trailing garbage and non-object root rejected
        assert!(parse_anonymous_response("u12345678", r#"{"raw":{"14":["1-1"]}} trailing"#).is_err());
        assert!(parse_anonymous_response("u12345678", r#"[1, 2, 3]"#).is_err());
        assert!(parse_anonymous_response("u12345678", r#"{"raw":{"14":[]}}"#).is_err());
    }

    #[test]
    #[ignore = "micro-benchmark: run with --release -- --ignored --nocapture"]
    fn bench_squadrats_100k_tiles() {
        use std::hint::black_box;
        use std::time::Instant;

        // Deterministic synthetic 100k z17 + 5k z14 dataset with dense core, backyards, and corridors
        let mut z17_vec = Vec::with_capacity(100_000);
        // Core 200x200 = 40,000 tiles at (68000..68200, 44000..44200)
        for x in 68_000..68_200 {
            for y in 44_000..44_200 {
                z17_vec.push(TileCoord::new(x, y));
            }
        }
        // 10 backyard islands of 40x40 = 16,000 tiles
        for island in 0..10u32 {
            let bx = 68_300 + island * 60;
            let by = 44_000 + (island % 3) * 60;
            for x in bx..bx + 40 {
                for y in by..by + 40 {
                    z17_vec.push(TileCoord::new(x, y));
                }
            }
        }
        // Corridors & scattered tiles to reach 100,000
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };
        let mut z17_set: HashSet<TileCoord> = z17_vec.into_iter().collect();
        while z17_set.len() < 100_000 {
            let x = 67_000 + (next_u32() % 4_000);
            let y = 43_000 + (next_u32() % 4_000);
            z17_set.insert(TileCoord::new(x, y));
        }
        let mut z14_set = HashSet::with_capacity(5_000);
        for t in &z17_set {
            z14_set.insert(TileCoord::new(t.x >> 3, t.y >> 3));
        }
        while z14_set.len() < 5_000 {
            let x = 8_400 + (next_u32() % 500);
            let y = 5_400 + (next_u32() % 500);
            z14_set.insert(TileCoord::new(x, y));
        }

        // Build JSON payload (array format) for parse_anonymous_response benchmark
        let mut json = String::with_capacity(1_500_000);
        json.push_str(r#"{"timestamp":1798307656074,"locked":[],"raw":{"14":["#);
        for (i, t) in z14_set.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            use std::fmt::Write;
            let _ = write!(json, r#""{}-{}""#, t.x, t.y);
        }
        json.push_str(r#"],"17":["#);
        for (i, t) in z17_set.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            use std::fmt::Write;
            let _ = write!(json, r#""{}-{}""#, t.x, t.y);
        }
        json.push_str(r#"]}}"#);

        // 1. parse_anonymous_response (includes compute_layer_trophies)
        let t0 = Instant::now();
        let ds = parse_anonymous_response("benchuid123", black_box(&json)).unwrap();
        let parse_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // 2. compute_layer_trophies (100k z17)
        let mut trophy_times = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            let tr = compute_layer_trophies(black_box(&ds.z17_tiles), ZOOM_SQUADRATINHO);
            black_box(tr);
            trophy_times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        trophy_times.sort_by(f64::total_cmp);

        // 3. 10,000-pt route grazing the core edge (creates newly surrounded tiles)
        let (w0, s0, _, _) = tile_to_bounds(68_199, 44_050, ZOOM_SQUADRATINHO);
        let (_, _, e1, n1) = tile_to_bounds(68_202, 44_150, ZOOM_SQUADRATINHO);
        let route_pts: Vec<RoutePoint> = (0..10_000)
            .map(|i| {
                let frac = i as f64 / 9999.0;
                RoutePoint {
                    lon: w0 + (e1 - w0) * frac,
                    lat: s0 + (n1 - s0) * frac,
                    ele: Some(100.0),
                    cum_dist_m: frac * 20_000.0,
                    grade_pct: 0.0,
                }
            })
            .collect();

        let mut impact_times = Vec::new();
        let mut last_impact = SquadratsRouteImpact::default();
        for _ in 0..10 {
            let t = Instant::now();
            last_impact = analyze_route_impact(black_box(&ds), black_box(&route_pts));
            black_box(&last_impact);
            impact_times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        impact_times.sort_by(f64::total_cmp);

        // 4. Short 100-pt route touching a backyard edge
        let (bw, bs, _, _) = tile_to_bounds(68_339, 44_005, ZOOM_SQUADRATINHO);
        let (_, _, be, bn) = tile_to_bounds(68_341, 44_035, ZOOM_SQUADRATINHO);
        let short_pts: Vec<RoutePoint> = (0..100)
            .map(|i| {
                let frac = i as f64 / 99.0;
                RoutePoint {
                    lon: bw + (be - bw) * frac,
                    lat: bs + (bn - bs) * frac,
                    ele: Some(100.0),
                    cum_dist_m: frac * 2_000.0,
                    grade_pct: 0.0,
                }
            })
            .collect();
        let mut short_times = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            let imp = analyze_route_impact(black_box(&ds), black_box(&short_pts));
            black_box(imp);
            short_times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        short_times.sort_by(f64::total_cmp);

        println!(
            "SQUADRATS_BENCH parse_anon_ms={:.2} trophies_100k_med_ms={:.2} impact_10k_med_ms={:.2} impact_100pt_med_ms={:.2} new_z17={} z17_yard_gain={} z17_uber={}->{}",
            parse_ms,
            trophy_times[trophy_times.len() / 2],
            impact_times[impact_times.len() / 2],
            short_times[short_times.len() / 2],
            last_impact.new_z17.len(),
            last_impact.z17_yard_gain,
            last_impact.z17_uber_before,
            last_impact.z17_uber_after,
        );
    }
}

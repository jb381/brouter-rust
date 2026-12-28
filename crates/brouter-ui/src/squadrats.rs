//! Pure-Rust Squadrats tile math, exact route-to-tile intersection (2D DDA),
//! Yard & Übersquadrat trophy computation, anonymous API client, GeoJSON/KML fallback import,
//! and localStorage preference persistence.

use std::collections::{HashMap, HashSet, VecDeque};
use std::f64::consts::PI;

use gloo_net::http::Request;
use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::api::RoutePoint;
use crate::map_bridge;
use crate::state::{ExploreSection, SidebarTab, UiState};

/// Zoom level for Squadrats (~1.5–2.4 km per tile depending on latitude).
pub const ZOOM_SQUADRAT: u8 = 14;
/// Zoom level for Squadratinhos (1/8th linear size of a Squadrat, 64 per Squadrat).
pub const ZOOM_SQUADRATINHO: u8 = 17;

/// Maximum latitude representable in Web Mercator slippy-map tiles.
const MAX_MERCATOR_LAT: f64 = 85.051_128_78;

/// An OSM slippy-map tile coordinate `(x, y)` at a known zoom level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TileCoord {
    pub x: u32,
    pub y: u32,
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
    pub yard_tiles: HashSet<TileCoord>,
    pub yard_size: usize,
    pub backyard_count: usize,
    pub uber: Option<UberSquare>,
    /// Unvisited tiles that are 1 tile away from directly extending the Yard.
    pub yard_targets: Vec<TileCoord>,
}

/// Full loaded Squadrats dataset (visited tiles + precomputed trophies).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquadratsDataset {
    pub source: SquadratsSource,
    pub timestamp_ms: Option<u64>,
    pub z14_tiles: HashSet<TileCoord>,
    pub z17_tiles: HashSet<TileCoord>,
    pub z17_locked: bool,
    pub z14: LayerTrophies,
    pub z17: LayerTrophies,
}

impl SquadratsDataset {
    pub fn from_tile_sets(
        source: SquadratsSource,
        timestamp_ms: Option<u64>,
        z14_tiles: HashSet<TileCoord>,
        z17_tiles: HashSet<TileCoord>,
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

/// Unpacks flat `[x0, y0, x1, y1, ...]` pairs back into a `HashSet<TileCoord>`.
pub fn unpack_tile_pairs(flat: &[u32], zoom: u8) -> HashSet<TileCoord> {
    let limit = 1u32 << zoom;
    let mut out = HashSet::with_capacity(flat.len() / 2);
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
fn traverse_segment_dda(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    max_idx: u32,
    out: &mut HashSet<TileCoord>,
) {
    let mut ix = (x0.floor() as i64).clamp(0, i64::from(max_idx));
    let mut iy = (y0.floor() as i64).clamp(0, i64::from(max_idx));
    let tx = (x1.floor() as i64).clamp(0, i64::from(max_idx));
    let ty = (y1.floor() as i64).clamp(0, i64::from(max_idx));

    out.insert(TileCoord::new(ix as u32, iy as u32));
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
        out.insert(TileCoord::new(ix as u32, iy as u32));
    }
    out.insert(TileCoord::new(tx as u32, ty as u32));
}

/// Computes the exact set of slippy-map tiles at `zoom` intersected by a polyline of `(lon, lat)` coordinates.
pub fn tiles_crossed_by_coords(coords: &[(f64, f64)], zoom: u8) -> HashSet<TileCoord> {
    let mut out = HashSet::new();
    if coords.is_empty() {
        return out;
    }
    if let &[(lon, lat)] = coords {
        out.insert(lon_lat_to_tile(lon, lat, zoom));
        return out;
    }
    let n = f64::from(1u32 << zoom);
    let max_idx = (1u32 << zoom) - 1;

    let mut prev = lon_lat_to_tile_f64(coords[0].0, coords[0].1, zoom);
    out.insert(TileCoord::new(
        (prev.0.floor() as u32).min(max_idx),
        (prev.1.floor() as u32).min(max_idx),
    ));

    for &(lon, lat) in &coords[1..] {
        let cur = lon_lat_to_tile_f64(lon, lat, zoom);
        // Skip antimeridian wrap jumps instead of traversing the whole globe
        if (cur.0 - prev.0).abs() > n * 0.5 {
            out.insert(TileCoord::new(
                (cur.0.floor() as u32).min(max_idx),
                (cur.1.floor() as u32).min(max_idx),
            ));
        } else {
            traverse_segment_dda(prev.0, prev.1, cur.0, cur.1, max_idx, &mut out);
        }
        prev = cur;
    }
    out
}

#[inline]
fn has_all_four_neighbors(tiles: &HashSet<TileCoord>, t: TileCoord) -> bool {
    let Some(left) = t.x.checked_sub(1) else {
        return false;
    };
    let Some(up) = t.y.checked_sub(1) else {
        return false;
    };
    tiles.contains(&TileCoord::new(left, t.y))
        && tiles.contains(&TileCoord::new(t.x + 1, t.y))
        && tiles.contains(&TileCoord::new(t.x, up))
        && tiles.contains(&TileCoord::new(t.x, t.y + 1))
}

/// Computes Yard (largest 4-connected surrounded tile cluster), Backyards, Übersquadrat (max N×N square),
/// and 1-tile Yard-expansion target candidates for a tile set at `zoom`.
pub fn compute_layer_trophies(tiles: &HashSet<TileCoord>, zoom: u8) -> LayerTrophies {
    let total = tiles.len();
    if total == 0 {
        return LayerTrophies::default();
    }
    let limit = 1u32 << zoom;

    // 1. Yard candidates: visited tiles whose 4 orthogonal neighbors are all visited
    let mut yard_candidates = HashSet::new();
    for &t in tiles {
        if has_all_four_neighbors(tiles, t) {
            yard_candidates.insert(t);
        }
    }

    // 2. 4-connected components of yard_candidates -> largest is Yard (deterministic tie-break by min coord)
    let mut visited_bfs = HashSet::with_capacity(yard_candidates.len());
    let mut best_yard: HashSet<TileCoord> = HashSet::new();
    let mut best_min: Option<TileCoord> = None;
    let mut comp_count = 0usize;

    for &start in &yard_candidates {
        if !visited_bfs.insert(start) {
            continue;
        }
        comp_count += 1;
        let mut comp = HashSet::new();
        let mut comp_min = start;
        let mut queue = VecDeque::new();
        queue.push_back(start);
        comp.insert(start);

        while let Some(cur) = queue.pop_front() {
            if cur < comp_min {
                comp_min = cur;
            }
            let neighbors = [
                cur.x.checked_sub(1).map(|nx| TileCoord::new(nx, cur.y)),
                (cur.x + 1 < limit).then(|| TileCoord::new(cur.x + 1, cur.y)),
                cur.y.checked_sub(1).map(|ny| TileCoord::new(cur.x, ny)),
                (cur.y + 1 < limit).then(|| TileCoord::new(cur.x, cur.y + 1)),
            ];
            for nb in neighbors.into_iter().flatten() {
                if yard_candidates.contains(&nb) && visited_bfs.insert(nb) {
                    comp.insert(nb);
                    queue.push_back(nb);
                }
            }
        }
        let better = comp.len() > best_yard.len()
            || (comp.len() == best_yard.len() && best_min.is_none_or(|m| comp_min < m));
        if better {
            best_yard = comp;
            best_min = Some(comp_min);
        }
    }

    let yard_size = best_yard.len();
    let backyard_count = comp_count.saturating_sub(1);

    // 3. Übersquadrat: largest N x N filled square via O(K log K) 2D dynamic programming
    let uber = compute_uber_square(tiles);

    // 4. 1-tile Yard targets: unvisited in-bounds tiles whose collection immediately grows the Yard
    //    either by completing a Yard-adjacent frontier tile's 4th neighbor OR by filling a 1-tile
    //    donut hole adjacent to the Yard (where all 4 orthogonal neighbors are already visited).
    let mut target_set = HashSet::new();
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
                if has_all_four_neighbors(tiles, f) {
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
    }
}

/// Computes the largest solid `N x N` square in `tiles`.
fn compute_uber_square(tiles: &HashSet<TileCoord>) -> Option<UberSquare> {
    if tiles.is_empty() {
        return None;
    }
    let mut sorted: Vec<TileCoord> = tiles.iter().copied().collect();
    sorted.sort_unstable();

    let mut dp: HashMap<TileCoord, u32> = HashMap::with_capacity(sorted.len());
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

    (best_size > 0).then(|| UberSquare {
        x: best_br.x + 1 - best_size,
        y: best_br.y + 1 - best_size,
        size: best_size,
    })
}

/// Fast exact trophy delta when adding `new_tiles` to `base_tiles`.
/// Only runs full recomputation if `new_tiles` is non-empty, and uses a bounded local window
/// for Übersquadrat when `base_tiles` is large.
fn compute_projected_deltas(
    base_tiles: &HashSet<TileCoord>,
    base_trophies: &LayerTrophies,
    new_tiles: &[TileCoord],
) -> (usize, u32) {
    let base_uber = base_trophies.uber.map_or(0, |u| u.size);
    if new_tiles.is_empty() {
        return (0, base_uber);
    }

    // Build combined tile set for Yard & Uber check
    // Fast check: compute newly eligible yard candidates without scanning all 100k tiles
    let mut newly_surrounded = Vec::new();
    let new_set: HashSet<TileCoord> = new_tiles.iter().copied().collect();
    let mut candidates_to_check = HashSet::with_capacity(new_tiles.len() * 5);
    for &t in new_tiles {
        candidates_to_check.insert(t);
        if let Some(lx) = t.x.checked_sub(1) {
            candidates_to_check.insert(TileCoord::new(lx, t.y));
        }
        candidates_to_check.insert(TileCoord::new(t.x + 1, t.y));
        if let Some(uy) = t.y.checked_sub(1) {
            candidates_to_check.insert(TileCoord::new(t.x, uy));
        }
        candidates_to_check.insert(TileCoord::new(t.x, t.y + 1));
    }

    let is_present = |c: TileCoord| base_tiles.contains(&c) || new_set.contains(&c);
    for c in candidates_to_check {
        if !is_present(c) {
            continue;
        }
        let Some(lx) = c.x.checked_sub(1) else {
            continue;
        };
        let Some(uy) = c.y.checked_sub(1) else {
            continue;
        };
        if is_present(TileCoord::new(lx, c.y))
            && is_present(TileCoord::new(c.x + 1, c.y))
            && is_present(TileCoord::new(c.x, uy))
            && is_present(TileCoord::new(c.x, c.y + 1))
            && !base_trophies.yard_tiles.contains(&c)
        {
            newly_surrounded.push(c);
        }
    }

    // Only recompute Yard cluster if any new yard tile appeared
    let new_yard_size = if newly_surrounded.is_empty() {
        base_trophies.yard_size
    } else {
        // Re-run BFS over the much smaller set of all yard candidates (typically < 3% of tiles)
        let mut all_yc = HashSet::with_capacity(base_trophies.yard_size + newly_surrounded.len() * 2);
        for &t in base_tiles {
            if has_all_four_neighbors(base_tiles, t) {
                all_yc.insert(t);
            }
        }
        for c in newly_surrounded {
            all_yc.insert(c);
        }
        let mut seen = HashSet::with_capacity(all_yc.len());
        let mut max_comp = base_trophies.yard_size;
        for &start in &all_yc {
            if !seen.insert(start) {
                continue;
            }
            let mut size = 0usize;
            let mut q = VecDeque::new();
            q.push_back(start);
            while let Some(cur) = q.pop_front() {
                size += 1;
                let nbs = [
                    cur.x.checked_sub(1).map(|nx| TileCoord::new(nx, cur.y)),
                    Some(TileCoord::new(cur.x + 1, cur.y)),
                    cur.y.checked_sub(1).map(|ny| TileCoord::new(cur.x, ny)),
                    Some(TileCoord::new(cur.x, cur.y + 1)),
                ];
                for nb in nbs.into_iter().flatten() {
                    if all_yc.contains(&nb) && seen.insert(nb) {
                        q.push_back(nb);
                    }
                }
            }
            max_comp = max_comp.max(size);
        }
        max_comp
    };

    // Bounded local DP for Übersquadrat: any new square larger than `base_uber` must contain
    // at least one tile in `new_tiles` and cannot extend more than `base_uber` tiles beyond
    // `[min_x..=max_x] × [min_y..=max_y]` (otherwise the overhanging side would already contain
    // a `(base_uber + 1)` square inside `base_tiles`).
    let (mut min_x, mut max_x, mut min_y, mut max_y) = (u32::MAX, 0u32, u32::MAX, 0u32);
    for &t in new_tiles {
        min_x = min_x.min(t.x);
        max_x = max_x.max(t.x);
        min_y = min_y.min(t.y);
        max_y = max_y.max(t.y);
    }
    let margin = base_uber.saturating_add(2);
    let win_min_x = min_x.saturating_sub(margin);
    let win_max_x = max_x.saturating_add(margin);
    let win_min_y = min_y.saturating_sub(margin);
    let win_max_y = max_y.saturating_add(margin);

    let mut local_tiles: Vec<TileCoord> = base_tiles
        .iter()
        .copied()
        .filter(|t| t.x >= win_min_x && t.x <= win_max_x && t.y >= win_min_y && t.y <= win_max_y)
        .collect();
    local_tiles.extend(new_tiles.iter().copied());
    local_tiles.sort_unstable();
    local_tiles.dedup();

    let mut dp: HashMap<TileCoord, u32> = HashMap::with_capacity(local_tiles.len());
    let mut new_uber = base_uber;
    for t in local_tiles {
        let side = if t.x > 0 && t.y > 0 {
            let a = dp.get(&TileCoord::new(t.x - 1, t.y)).copied().unwrap_or(0);
            let b = dp.get(&TileCoord::new(t.x, t.y - 1)).copied().unwrap_or(0);
            let c = dp.get(&TileCoord::new(t.x - 1, t.y - 1)).copied().unwrap_or(0);
            1 + a.min(b).min(c)
        } else {
            1
        };
        dp.insert(t, side);
        if side > new_uber {
            new_uber = side;
        }
    }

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
    let coords: Vec<(f64, f64)> = points.iter().map(|p| (p.lon, p.lat)).collect();
    analyze_coords_impact(dataset, &coords)
}

/// Evaluates Squadrats impact for an arbitrary polyline of `(lon, lat)` pairs (used for routes or parcours).
pub fn analyze_coords_impact(
    dataset: &SquadratsDataset,
    coords: &[(f64, f64)],
) -> SquadratsRouteImpact {
    if coords.len() < 2 {
        return SquadratsRouteImpact::default();
    }

    let z14_crossed = tiles_crossed_by_coords(coords, ZOOM_SQUADRAT);
    let mut new_z14: Vec<TileCoord> = z14_crossed
        .iter()
        .copied()
        .filter(|t| !dataset.z14_tiles.contains(t))
        .collect();
    new_z14.sort_unstable();

    let (z14_yard_gain, z14_uber_after) =
        compute_projected_deltas(&dataset.z14_tiles, &dataset.z14, &new_z14);

    let (crossed_z17, new_z17, z17_yard_gain, z17_uber_after) =
        if dataset.z17_locked || dataset.z17_tiles.is_empty() {
            (0, Vec::new(), 0, dataset.z17.uber.map_or(0, |u| u.size))
        } else {
            let z17_crossed = tiles_crossed_by_coords(coords, ZOOM_SQUADRATINHO);
            let mut n17: Vec<TileCoord> = z17_crossed
                .iter()
                .copied()
                .filter(|t| !dataset.z17_tiles.contains(t))
                .collect();
            n17.sort_unstable();
            let (yg, ua) = compute_projected_deltas(&dataset.z17_tiles, &dataset.z17, &n17);
            (z17_crossed.len(), n17, yg, ua)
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

fn parse_raw_tile_value(val: &serde_json::Value, zoom: u8) -> HashSet<TileCoord> {
    let limit = 1u32 << zoom;
    let parse_entry = |entry: &str| {
        let (xs, ys) = entry.split_once('-')?;
        let x = xs.parse::<u32>().ok()?;
        let y = ys.parse::<u32>().ok()?;
        (x < limit && y < limit).then_some(TileCoord::new(x, y))
    };
    let mut out = HashSet::new();
    if let Some(arr) = val.as_array() {
        out.reserve(arr.len());
        for item in arr {
            if let Some(coord) = item.as_str().and_then(parse_entry) {
                out.insert(coord);
            }
        }
    } else if let Some(obj) = val.as_object() {
        out.reserve(obj.len());
        for k in obj.keys() {
            if let Some(coord) = parse_entry(k) {
                out.insert(coord);
            }
        }
    }
    out
}

/// Parses the JSON payload from `GET /anonymous/squadrants/{uid}`.
pub fn parse_anonymous_response(uid: &str, json_text: &str) -> Result<SquadratsDataset, String> {
    let root: serde_json::Value = serde_json::from_str(json_text)
        .map_err(|e| format!("Invalid Squadrats response: {e}"))?;
    let Some(obj) = root.as_object() else {
        return Err("Invalid Squadrats response: expected JSON object.".to_owned());
    };

    let timestamp = obj.get("timestamp").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
    });

    let z17_locked = obj
        .get("locked")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("17") || v.as_u64() == Some(17)));

    let raw_obj = obj.get("raw").and_then(|v| v.as_object());
    let z14_tiles = raw_obj
        .and_then(|raw| raw.get("14"))
        .map(|v| parse_raw_tile_value(v, ZOOM_SQUADRAT))
        .unwrap_or_default();
    let z17_tiles = if z17_locked {
        HashSet::new()
    } else {
        raw_obj
            .and_then(|raw| raw.get("17"))
            .map(|v| parse_raw_tile_value(v, ZOOM_SQUADRATINHO))
            .unwrap_or_default()
    };

    if z14_tiles.is_empty() && z17_tiles.is_empty() {
        return Err("No visited tiles found for this Squadrats UID.".to_owned());
    }

    Ok(SquadratsDataset::from_tile_sets(
        SquadratsSource::AnonymousUid(uid.to_owned()),
        timestamp,
        z14_tiles,
        z17_tiles,
        z17_locked,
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
    out: &mut HashSet<TileCoord>,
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

    let mut z14_tiles = HashSet::new();
    let mut z17_tiles = HashSet::new();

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
    let mut z14_tiles = HashSet::new();
    let mut z17_tiles = HashSet::new();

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
            assert_eq!(
                crossed,
                HashSet::from([TileCoord::new(8587, 5547), middle, TileCoord::new(8588, 5548)])
            );
        }
    }

    #[test]
    fn yard_ubersquadrat_targets_and_route_upgrade_match_rules() {
        // Build a 3x3 square at (100..=102, 200..=202) -> Yard = 1 (101, 201), Uber = 3x3
        let mut z14 = HashSet::new();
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
            HashSet::new(),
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
        let mut tiles = HashSet::new();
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
        let mut border = HashSet::new();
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
}

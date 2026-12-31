//! Routing configuration, request parameters, and runtime `RoutingContext`.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use brouter_expressions::CompiledProfile;
use brouter_mapaccess::{MatchedWaypoint, WaypointType};
use brouter_util::{
    RawCoord, SegmentGeo, difference, distance, lon_lat_to_meter_scales, midpoint, whole_meters,
};

use crate::error::{Result, RoutingError};
use crate::nogo::{
    BBoxI64, CircleBBox, NogoArea, SHORT_SEG_MAX_LAT_SPAN, circle_bbox_short,
    eval_soft_circle_geo, segment_hits_circle,
};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[repr(u8)]
pub enum EngineMode {
    #[default]
    Routing = 0,
    Seed = 1,
    GetElev = 2,
    GetInfo = 3,
    Roundtrip = 4,
}

impl EngineMode {
    pub fn from_code(code: i32) -> Self {
        match code {
            1 => Self::Seed,
            2 => Self::GetElev,
            3 => Self::GetInfo,
            4 => Self::Roundtrip,
            _ => Self::Routing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum OutputFormat {
    #[default]
    Gpx,
    GeoJson,
    Kml,
    Csv,
}

impl OutputFormat {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "geojson" | "json" => Self::GeoJson,
            "kml" => Self::Kml,
            "csv" => Self::Csv,
            _ => Self::Gpx,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Gpx => "gpx",
            Self::GeoJson => "geojson",
            Self::Kml => "kml",
            Self::Csv => "csv",
        }
    }

    pub fn mime_type(self, rfc_geojson: bool) -> &'static str {
        match self {
            Self::Gpx => "application/gpx+xml",
            Self::GeoJson if rfc_geojson => "application/geo+json",
            Self::GeoJson => "application/vnd.geo+json",
            Self::Kml => "application/vnd.google-earth.kml+xml",
            Self::Csv => "text/tab-separated-values",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[repr(u8)]
pub enum TurnInstructionMode {
    #[default]
    None = 0,
    AutoChoose = 1,
    LocusStyle = 2,
    OsmAndStyle = 3,
    CommentStyle = 4,
    GpsiesStyle = 5,
    OruxStyle = 6,
    LocusOldStyle = 7,
    CruiserStyle = 8,
    CommentStyle2 = 9,
}

impl TurnInstructionMode {
    pub fn from_code(code: i32) -> Self {
        match code {
            1 => Self::AutoChoose,
            2 => Self::LocusStyle,
            3 => Self::OsmAndStyle,
            4 => Self::CommentStyle,
            5 => Self::GpsiesStyle,
            6 => Self::OruxStyle,
            7 => Self::LocusOldStyle,
            8 => Self::CruiserStyle,
            9 => Self::CommentStyle2,
            _ => Self::None,
        }
    }

    /// Whether this mode represents turn cues as individual GPX waypoints.
    pub fn writes_gpx_waypoints(self) -> bool {
        matches!(
            self,
            Self::AutoChoose | Self::LocusStyle | Self::OsmAndStyle | Self::GpsiesStyle | Self::OruxStyle
        )
    }

    pub fn code(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct WaypointInput {
    pub name: String,
    pub coord: RawCoord,
    pub is_direct: bool,
    pub is_meeting: bool,
}

impl WaypointInput {
    pub fn from_lon_lat(name: impl Into<String>, lon: f64, lat: f64) -> Self {
        Self {
            name: name.into(),
            coord: RawCoord::from_lon_lat(lon, lat),
            is_direct: false,
            is_meeting: false,
        }
    }

    pub fn from_coord(name: impl Into<String>, coord: RawCoord) -> Self {
        Self {
            name: name.into(),
            coord,
            is_direct: false,
            is_meeting: false,
        }
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Poi {
    pub name: String,
    pub coord: RawCoord,
    pub selev: i16,
}

/// Complete high-level routing request.
#[derive(Debug, Clone)]
pub struct RoutingRequest {
    pub waypoints: Vec<WaypointInput>,
    pub nogos: Vec<NogoArea>,
    pub pois: Vec<Poi>,
    pub alternative_idx: u8,
    pub format: OutputFormat,
    /// When `true`, skip serializing track output into `RouteOutput::formatted`
    /// (leaving it empty while still returning `RouteOutput::track` and metadata).
    pub skip_format: bool,
    pub track_name: Option<String>,
    pub export_waypoints: bool,
    pub export_corrected_waypoints: bool,
    pub turn_instruction_mode: Option<TurnInstructionMode>,
    pub heading: Option<i32>,
    pub engine_mode: EngineMode,
    pub roundtrip_distance_m: Option<f64>,
    pub roundtrip_direction_deg: Option<f64>,
    pub roundtrip_points: Option<usize>,
    pub allow_same_way_back: bool,
    pub timeout_ms: Option<u64>,
}

impl RoutingRequest {
    pub fn new(waypoints: Vec<WaypointInput>) -> Self {
        Self {
            waypoints,
            nogos: Vec::new(),
            pois: Vec::new(),
            alternative_idx: 0,
            format: OutputFormat::Gpx,
            skip_format: false,
            track_name: None,
            export_waypoints: false,
            export_corrected_waypoints: false,
            turn_instruction_mode: None,
            heading: None,
            engine_mode: EngineMode::Routing,
            roundtrip_distance_m: None,
            roundtrip_direction_deg: None,
            roundtrip_points: None,
            allow_same_way_back: false,
            timeout_ms: Some(60_000),
        }
    }
}

/// Immutable profile-derived routing configuration matching `RoutingContext.readGlobalConfig`.
#[derive(Debug, Clone)]
pub struct RoutingConfig {
    pub car_mode: bool,
    pub bike_mode: bool,
    pub foot_mode: bool,
    pub consider_turn_restrictions: bool,
    pub pass1_coefficient: f64,
    pub pass2_coefficient: f64,
    pub elevation_penalty_buffer: i32,
    pub elevation_max_buffer: i32,
    pub elevation_buffer_reduce: i32,
    pub waypoint_catching_range: f64,
    /// Leave out the way to a via point and back if it is shorter than the distance below, in
    /// meters (0 for any length).
    pub correct_misplaced_via_points: bool,
    pub correct_misplaced_via_points_distance: f64,
    pub use_dynamic_distance: bool,
    pub show_speed_profile: bool,
    pub inverse_routing: bool,
    pub show_time: bool,
    pub turn_instruction_mode: TurnInstructionMode,
    pub turn_instruction_catching_range: f64,
    pub turn_instruction_roundabouts: bool,
    pub total_mass: f64,
    pub max_speed: f64,
    pub s_c_x: f64,
    pub default_c_r: f64,
    pub biker_power: f64,
    // Crossing penalties
    pub consider_crossing: bool,
    pub crossing_prio_h: i32,
    pub crossing_prio_l: i32,
    pub cost_to_left_from_h: [i32; 6],
    pub cost_to_right_from_h: [i32; 6],
    pub timeout_ms: Option<u64>,
}

/// Variables of a profile that the engine reads itself. A request can set them for every
/// profile, also for those that do not mention them.
const ENGINE_VARIABLES: [&str; 38] = [
    "bikerPower",
    "C_r",
    "consider_crossing",
    "considerTurnRestrictions",
    "correctMisplacedViaPoints",
    "correctMisplacedViaPointsDistance",
    "crossing_Prio_H",
    "crossing_Prio_L",
    "elevationbufferreduce",
    "elevationmaxbuffer",
    "elevationpenaltybuffer",
    "f_air",
    "f_recup",
    "f_roll",
    "inverseRouting",
    "leftWaySpeed",
    "maxSpeed",
    "outside_temp",
    "p_standby",
    "pass1coefficient",
    "pass2coefficient",
    "recup_efficiency",
    "rightWaySpeed",
    "S_C_x",
    "showSpeedProfile",
    "showtime",
    "totalMass",
    "totalweight",
    "turnAngleDecayTime",
    "turnInstructionCatchingRange",
    "turnInstructionMode",
    "turnInstructionRoundabouts",
    "use_dynamic_range",
    "validForBikes",
    "validForCars",
    "validForFoot",
    "vmax",
    "waypointCatchingRange",
];

/// Whether the engine reads this variable of a profile itself.
pub fn is_engine_variable(name: &str) -> bool {
    let numbered = ["cost_ToLeft_from_H_class", "cost_ToRight_from_H_class"];
    ENGINE_VARIABLES.contains(&name)
        || numbered
            .iter()
            .filter_map(|prefix| name.strip_prefix(prefix))
            .any(|class| matches!(class, "1" | "2" | "3" | "4" | "5" | "6"))
}

impl RoutingConfig {
    pub fn from_profile(profile: &CompiledProfile, req: &RoutingRequest) -> Self {
        let car_mode = profile.global_bool("validForCars", false);
        let bike_mode = profile.global_bool("validForBikes", false);
        let foot_mode = profile.global_bool("validForFoot", false);

        let profile_ti = profile.global_var("turnInstructionMode", 0.0) as i32;
        let turn_instruction_mode = match req.turn_instruction_mode {
            Some(TurnInstructionMode::AutoChoose) => TurnInstructionMode::OsmAndStyle,
            Some(explicit) => explicit,
            None => {
                if profile_ti == 1 {
                    TurnInstructionMode::OsmAndStyle
                } else {
                    TurnInstructionMode::from_code(profile_ti)
                }
            }
        };

        let max_speed_kmh = if foot_mode {
            f64::from(profile.global_var("maxSpeed", 6.0))
        } else {
            f64::from(profile.global_var("maxSpeed", 45.0))
        };

        Self {
            car_mode,
            bike_mode,
            foot_mode,
            consider_turn_restrictions: profile.global_bool("considerTurnRestrictions", !foot_mode),
            pass1_coefficient: f64::from(profile.global_var("pass1coefficient", 1.5)),
            pass2_coefficient: f64::from(profile.global_var("pass2coefficient", 0.0)),
            elevation_penalty_buffer: (profile.global_var("elevationpenaltybuffer", 5.0) * 1_000_000.0) as i32,
            elevation_max_buffer: (profile.global_var("elevationmaxbuffer", 10.0) * 1_000_000.0) as i32,
            elevation_buffer_reduce: (profile.global_var("elevationbufferreduce", 0.0) * 10_000.0) as i32,
            waypoint_catching_range: f64::from(profile.global_var("waypointCatchingRange", 250.0)),
            correct_misplaced_via_points: profile.global_bool("correctMisplacedViaPoints", false),
            correct_misplaced_via_points_distance: f64::from(
                profile.global_var("correctMisplacedViaPointsDistance", 400.0),
            ),
            use_dynamic_distance: profile.global_var("use_dynamic_range", 1.0) == 1.0,
            show_speed_profile: profile.global_bool("showSpeedProfile", false),
            inverse_routing: profile.global_bool("inverseRouting", false),
            show_time: profile.global_bool("showtime", false),
            turn_instruction_mode,
            turn_instruction_catching_range: f64::from(
                profile.global_var("turnInstructionCatchingRange", 40.0),
            ),
            turn_instruction_roundabouts: profile.global_bool("turnInstructionRoundabouts", !foot_mode),
            total_mass: f64::from(profile.global_var("totalMass", 90.0)),
            max_speed: max_speed_kmh / 3.6,
            s_c_x: f64::from(profile.global_var("S_C_x", 0.5 * 0.45)),
            default_c_r: f64::from(profile.global_var("C_r", 0.01)),
            biker_power: f64::from(profile.global_var("bikerPower", 100.0)),
            consider_crossing: profile.global_bool("consider_crossing", false),
            crossing_prio_h: profile.global_var("crossing_Prio_H", 0.0) as i32,
            crossing_prio_l: profile.global_var("crossing_Prio_L", 0.0) as i32,
            cost_to_left_from_h: std::array::from_fn(|i| {
                profile.global_var(&format!("cost_ToLeft_from_H_class{}", i + 1), 0.0) as i32
            }),
            cost_to_right_from_h: std::array::from_fn(|i| {
                profile.global_var(&format!("cost_ToRight_from_H_class{}", i + 1), 0.0) as i32
            }),
            timeout_ms: req.timeout_ms,
        }
    }
}

/// Active waypoint/nogo probe state for `calc_distance` during link traversal.
#[derive(Debug, Clone)]
pub struct SegmentTarget {
    pub coord: RawCoord,
    pub radius: f64,
}

/// Per-segment distance + nogo evaluation result.
#[derive(Debug, Clone, Copy)]
pub struct SegmentEval {
    pub dist_m: i32,
    pub nogo_cost: f64,
    pub shortest_match: bool,
    pub way_fraction: f64,
    pub shortest_coord: RawCoord,
}

const GRID_THRESHOLD: usize = 8;
const MAX_GRID_CELLS: usize = 4096;
const MAX_GRID_DIM: usize = 128;
const MIN_CELL_SIZE_UNITS: i64 = 1_000;
const MAX_CELLS_PER_NOGO: usize = 24;
const MAX_SEG_CELLS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum NogoKind {
    Circle = 0,
    Polyline = 1,
    ClosedPolygon = 2,
}

#[derive(Debug, Clone, Copy)]
struct NogoEntry {
    bbox: BBoxI64,
    radius: f64,
    weight: f64,
    center: RawCoord,
    kind: NogoKind,
    is_hard: bool,
    is_empty: bool,
    is_unbounded: bool,
}

#[derive(Debug)]
struct UniformNogoGrid {
    bbox: BBoxI64,
    cell_w: i64,
    cell_h: i64,
    cols: usize,
    rows: usize,
    /// CSR offsets of length `cols * rows + 1`.
    offsets: Vec<u32>,
    /// Flat nogo indices; each cell's slice is sorted ascending.
    items: Vec<u32>,
    /// Active/potential nogo indices not stored in grid cells (oversized, polar, or unbounded).
    overflow: Vec<u32>,
}

impl UniformNogoGrid {
    fn build(entries: &[NogoEntry]) -> Option<Self> {
        let mut grid_candidates: Vec<u32> = Vec::with_capacity(entries.len());
        let mut overflow: Vec<u32> = Vec::new();

        for (i, e) in entries.iter().enumerate() {
            if e.is_empty {
                continue;
            }
            if e.is_unbounded || e.bbox.width() > 180_000_000 || e.bbox.height() > 90_000_000 {
                overflow.push(i as u32);
            } else {
                grid_candidates.push(i as u32);
            }
        }

        if grid_candidates.len() <= GRID_THRESHOLD {
            return None;
        }

        // Up to 2 outlier-stripping passes so a single giant nogo does not blow up cell size
        // for a dense cluster of small nogos.
        for _ in 0..2 {
            let mut extent = entries[grid_candidates[0] as usize].bbox;
            for &idx in &grid_candidates[1..] {
                extent = extent.union(entries[idx as usize].bbox);
            }
            let ew = extent.width();
            let eh = extent.height();
            let mut kept = Vec::with_capacity(grid_candidates.len());
            let mut moved = Vec::new();
            for &idx in &grid_candidates {
                let b = entries[idx as usize].bbox;
                let too_wide = ew > 0 && b.width().saturating_mul(3) > ew;
                let too_tall = eh > 0 && b.height().saturating_mul(3) > eh;
                if too_wide || too_tall {
                    moved.push(idx);
                } else {
                    kept.push(idx);
                }
            }
            if moved.is_empty() || kept.len() <= GRID_THRESHOLD {
                break;
            }
            overflow.extend(moved);
            grid_candidates = kept;
        }

        let mut extent = entries[grid_candidates[0] as usize].bbox;
        let mut widths = Vec::with_capacity(grid_candidates.len());
        let mut heights = Vec::with_capacity(grid_candidates.len());
        for &idx in &grid_candidates {
            let b = entries[idx as usize].bbox;
            extent = extent.union(b);
            widths.push(b.width());
            heights.push(b.height());
        }
        widths.sort_unstable();
        heights.sort_unstable();
        let med_w = widths[widths.len() / 2];
        let med_h = heights[heights.len() / 2];
        let min_cw = (med_w.saturating_add(med_w / 2)).max(MIN_CELL_SIZE_UNITS);
        let min_ch = (med_h.saturating_add(med_h / 2)).max(MIN_CELL_SIZE_UNITS);

        let target = (grid_candidates.len() * 16).clamp(64, MAX_GRID_CELLS);
        let ew = extent.width();
        let eh = extent.height();
        let (target_cols, target_rows) = if ew == 0 && eh == 0 {
            (1, 1)
        } else if ew == 0 {
            (1, target.min(MAX_GRID_DIM))
        } else if eh == 0 {
            (target.min(MAX_GRID_DIM), 1)
        } else {
            let aspect = ew as f64 / eh as f64;
            let cols = ((target as f64 * aspect).sqrt().round() as usize).clamp(1, MAX_GRID_DIM);
            let rows = (target / cols).clamp(1, MAX_GRID_DIM);
            let cols = cols.min(MAX_GRID_CELLS / rows).max(1);
            (cols, rows)
        };

        let cell_w = ((ew / target_cols as i64) + 1).max(min_cw);
        let cell_h = ((eh / target_rows as i64) + 1).max(min_ch);
        let cols = (ew / cell_w) as usize + 1;
        let rows = (eh / cell_h) as usize + 1;

        if cols * rows <= 4 {
            return None;
        }

        let num_cells = cols * rows;
        let mut counts = vec![0u32; num_cells];
        let mut placed: Vec<(u32, usize, usize, usize, usize)> =
            Vec::with_capacity(grid_candidates.len());

        for &idx in &grid_candidates {
            let b = entries[idx as usize].bbox;
            let cx0 = (((b.min_lon - extent.min_lon) / cell_w) as usize).min(cols - 1);
            let cx1 = (((b.max_lon - extent.min_lon) / cell_w) as usize).min(cols - 1);
            let cy0 = (((b.min_lat - extent.min_lat) / cell_h) as usize).min(rows - 1);
            let cy1 = (((b.max_lat - extent.min_lat) / cell_h) as usize).min(rows - 1);
            let span_cells = (cx1 - cx0 + 1) * (cy1 - cy0 + 1);
            if span_cells > MAX_CELLS_PER_NOGO {
                overflow.push(idx);
            } else {
                for cy in cy0..=cy1 {
                    let row_off = cy * cols;
                    for cx in cx0..=cx1 {
                        counts[row_off + cx] += 1;
                    }
                }
                placed.push((idx, cx0, cx1, cy0, cy1));
            }
        }

        if placed.is_empty() {
            return None;
        }

        overflow.sort_unstable();

        let mut offsets = vec![0u32; num_cells + 1];
        let mut total = 0u32;
        for (cell_idx, &c) in counts.iter().enumerate() {
            offsets[cell_idx] = total;
            total += c;
        }
        offsets[num_cells] = total;

        let mut items = vec![0u32; total as usize];
        let mut cursor = offsets[..num_cells].to_vec();
        for (idx, cx0, cx1, cy0, cy1) in placed {
            for cy in cy0..=cy1 {
                let row_off = cy * cols;
                for cx in cx0..=cx1 {
                    let cell = row_off + cx;
                    let pos = cursor[cell] as usize;
                    items[pos] = idx;
                    cursor[cell] += 1;
                }
            }
        }

        Some(Self {
            bbox: extent,
            cell_w,
            cell_h,
            cols,
            rows,
            offsets,
            items,
            overflow,
        })
    }

    #[inline]
    fn cell_items(&self, cx: usize, cy: usize) -> &[u32] {
        let cell = cy * self.cols + cx;
        let start = self.offsets[cell] as usize;
        let end = self.offsets[cell + 1] as usize;
        &self.items[start..end]
    }

    #[inline]
    fn cell_range(&self, seg_bbox: BBoxI64) -> (usize, usize, usize, usize) {
        let min_lon = seg_bbox.min_lon.max(self.bbox.min_lon);
        let max_lon = seg_bbox.max_lon.min(self.bbox.max_lon);
        let min_lat = seg_bbox.min_lat.max(self.bbox.min_lat);
        let max_lat = seg_bbox.max_lat.min(self.bbox.max_lat);
        let cx0 = (((min_lon - self.bbox.min_lon) / self.cell_w) as usize).min(self.cols - 1);
        let cx1 = (((max_lon - self.bbox.min_lon) / self.cell_w) as usize).min(self.cols - 1);
        let cy0 = (((min_lat - self.bbox.min_lat) / self.cell_h) as usize).min(self.rows - 1);
        let cy1 = (((max_lat - self.bbox.min_lat) / self.cell_h) as usize).min(self.rows - 1);
        (cx0, cx1, cy0, cy1)
    }
}

/// Precomputed integer-AABB + uniform-grid spatial index and zero-clone active set for nogos.
#[derive(Debug)]
pub(crate) struct NogoSpatialIndex {
    entries: Vec<NogoEntry>,
    all_bbox: Option<BBoxI64>,
    grid: Option<UniformNogoGrid>,
    active_bits: Vec<u64>,
    active_indices: Vec<u32>,
    active_bbox: Option<BBoxI64>,
    all_active: bool,
    query_epoch: u32,
    seen_epoch: Vec<u32>,
    soft_hits_scratch: Vec<(u32, f64)>,
    splits_scratch: Vec<(i128, i128)>,
}

impl NogoSpatialIndex {
    fn new(nogos: &[NogoArea]) -> Self {
        if nogos.is_empty() {
            return Self {
                entries: Vec::new(),
                all_bbox: None,
                grid: None,
                active_bits: Vec::new(),
                active_indices: Vec::new(),
                active_bbox: None,
                all_active: true,
                query_epoch: 0,
                seen_epoch: Vec::new(),
                soft_hits_scratch: Vec::new(),
                splits_scratch: Vec::new(),
            };
        }

        let mut entries = Vec::with_capacity(nogos.len());
        let mut active_indices = Vec::with_capacity(nogos.len());
        let words = nogos.len().div_ceil(64);
        let mut active_bits = vec![0u64; words];
        let mut all_bbox: Option<BBoxI64> = None;

        for (i, nogo) in nogos.iter().enumerate() {
            let (kind, bbox, is_empty, is_unbounded) = match &nogo.polygon {
                None => match circle_bbox_short(nogo.center, nogo.radius) {
                    CircleBBox::Empty => (NogoKind::Circle, BBoxI64::UNBOUNDED, true, false),
                    CircleBBox::Unbounded => (NogoKind::Circle, BBoxI64::UNBOUNDED, false, true),
                    CircleBBox::Bounded(b) => (NogoKind::Circle, b, false, false),
                },
                Some(poly) => {
                    let kind = if poly.closed {
                        NogoKind::ClosedPolygon
                    } else {
                        NogoKind::Polyline
                    };
                    match poly.vertex_bbox() {
                        None => (kind, BBoxI64::UNBOUNDED, true, false),
                        Some(b) => (kind, b, false, false),
                    }
                }
            };

            let (is_hard, weight) = match nogo.weight {
                None => (true, 0.0),
                Some(w) => (false, w),
            };

            entries.push(NogoEntry {
                bbox,
                radius: nogo.radius,
                weight,
                center: nogo.center,
                kind,
                is_hard,
                is_empty,
                is_unbounded,
            });

            if !is_empty {
                active_indices.push(i as u32);
                active_bits[i >> 6] |= 1u64 << (i & 63);
                all_bbox = Some(match all_bbox {
                    None => bbox,
                    Some(acc) => acc.union(bbox),
                });
            }
        }

        let grid = UniformNogoGrid::build(&entries);
        let seen_epoch = if grid.is_some() {
            vec![0u32; entries.len()]
        } else {
            Vec::new()
        };

        Self {
            entries,
            all_bbox,
            grid,
            active_bits,
            active_indices,
            active_bbox: all_bbox,
            all_active: true,
            query_epoch: 0,
            seen_epoch,
            soft_hits_scratch: Vec::new(),
            splits_scratch: Vec::new(),
        }
    }

    #[inline]
    fn is_active(&self, idx: usize) -> bool {
        (self.active_bits[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    fn clean(&mut self, all_nogos: &[NogoArea], waypoints: &[RawCoord]) {
        if self.entries.is_empty() {
            return;
        }
        self.active_indices.clear();
        self.active_bits.fill(0);
        let mut bbox: Option<BBoxI64> = None;
        let mut all_kept = true;

        for (i, (nogo, entry)) in all_nogos.iter().zip(&self.entries).enumerate() {
            if entry.is_empty {
                continue;
            }
            if waypoints.iter().any(|&wp| nogo.contains_point(wp)) {
                all_kept = false;
            } else {
                self.active_indices.push(i as u32);
                self.active_bits[i >> 6] |= 1u64 << (i & 63);
                bbox = Some(match bbox {
                    None => entry.bbox,
                    Some(acc) => acc.union(entry.bbox),
                });
            }
        }
        self.active_bbox = bbox;
        self.all_active = all_kept;
    }

    fn restore(&mut self) {
        if self.all_active || self.entries.is_empty() {
            return;
        }
        self.active_indices.clear();
        self.active_bits.fill(0);
        for (i, entry) in self.entries.iter().enumerate() {
            if !entry.is_empty {
                self.active_indices.push(i as u32);
                self.active_bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        self.active_bbox = self.all_bbox;
        self.all_active = true;
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn eval_one(
        entries: &[NogoEntry],
        all_nogos: &[NogoArea],
        all_active: bool,
        active_bits: &[u64],
        seg_bbox: BBoxI64,
        lon1: i32,
        lat1: i32,
        lon2: i32,
        lat2: i32,
        seg: &SegmentGeo,
        shortest_match: bool,
        use_circle_lon_bbox: bool,
        can_add_soft: bool,
        idx: u32,
        splits_scratch: &mut Vec<(i128, i128)>,
    ) -> ControlFlow<f64, Option<f64>> {
        let i = idx as usize;
        if !all_active && (active_bits[i >> 6] & (1u64 << (i & 63))) == 0 {
            return ControlFlow::Continue(None);
        }
        let e = &entries[i];
        if !e.is_hard && !can_add_soft {
            return ControlFlow::Continue(None);
        }
        if !e.is_unbounded {
            if use_circle_lon_bbox || e.kind != NogoKind::Circle {
                if !seg_bbox.overlaps(e.bbox) {
                    return ControlFlow::Continue(None);
                }
            } else if seg_bbox.min_lat > e.bbox.max_lat || seg_bbox.max_lat < e.bbox.min_lat {
                return ControlFlow::Continue(None);
            }
        }

        let area = &all_nogos[i];
        match e.kind {
            NogoKind::Circle => {
                if e.is_hard {
                    if segment_hits_circle(seg, e.center, e.radius) {
                        return ControlFlow::Break(-1.0);
                    }
                    return ControlFlow::Continue(None);
                }
                if !shortest_match {
                    match eval_soft_circle_geo(seg, e.center, e.radius) {
                        Some(d_inside) => ControlFlow::Continue(Some(d_inside * e.weight)),
                        None => ControlFlow::Continue(None),
                    }
                } else if segment_hits_circle(seg, e.center, e.radius) {
                    ControlFlow::Continue(Some(
                        area.distance_within_circle(lon1, lat1, lon2, lat2, seg.d()) * e.weight,
                    ))
                } else {
                    ControlFlow::Continue(None)
                }
            }
            NogoKind::Polyline => {
                if !segment_hits_circle(seg, e.center, e.radius) {
                    return ControlFlow::Continue(None);
                }
                let poly = area.polygon.as_ref().expect("polyline nogo has polygon");
                if !poly.intersects(lon1, lat1, lon2, lat2) {
                    return ControlFlow::Continue(None);
                }
                if e.is_hard {
                    return ControlFlow::Break(-1.0);
                }
                ControlFlow::Continue(Some(e.weight))
            }
            NogoKind::ClosedPolygon => {
                if !segment_hits_circle(seg, e.center, e.radius) {
                    return ControlFlow::Continue(None);
                }
                let poly = area.polygon.as_ref().expect("polygon nogo has polygon");
                if e.is_hard {
                    if poly.intersects(lon1, lat1, lon2, lat2)
                        || poly.is_within(i64::from(lon1), i64::from(lat1))
                    {
                        return ControlFlow::Break(-1.0);
                    }
                    return ControlFlow::Continue(None);
                }
                let total_dist = if shortest_match {
                    distance(lon1, lat1, lon2, lat2)
                } else {
                    seg.d()
                };
                match poly.eval_closed_soft_with_scratch(
                    lon1,
                    lat1,
                    lon2,
                    lat2,
                    total_dist,
                    splits_scratch,
                ) {
                    Some(d_inside) => ControlFlow::Continue(Some(d_inside * e.weight)),
                    None => ControlFlow::Continue(None),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_segment(
        &mut self,
        all_nogos: &[NogoArea],
        lon1: i32,
        lat1: i32,
        lon2: i32,
        lat2: i32,
        seg: &SegmentGeo,
        shortest_match: bool,
        mut nogo_cost: f64,
    ) -> f64 {
        let Some(active_bbox) = self.active_bbox else {
            return nogo_cost;
        };

        let seg_bbox = BBoxI64::from_segment(lon1, lat1, lon2, lat2);
        let short_wgs84 = seg_bbox.min_lat >= 0
            && seg_bbox.max_lat <= 180_000_000
            && seg_bbox.height() <= SHORT_SEG_MAX_LAT_SPAN;
        // When waypoint snapping truncated the segment, `seg` retains the pre-snap
        // meter scales, which need not match the post-snap midpoint. Circle AABB lon
        // padding and grid placement assume matching scales, so fall back to the
        // latitude-only AABB and linear scan for exact parity in that case.
        let trust_short_bbox = short_wgs84 && !shortest_match;
        if trust_short_bbox && !seg_bbox.overlaps(active_bbox) {
            return nogo_cost;
        }

        let can_add_soft = nogo_cost >= 0.0;

        let use_grid = trust_short_bbox
            && self.active_indices.len() > GRID_THRESHOLD
            && self.grid.is_some();

        if use_grid {
            let grid = self.grid.as_ref().unwrap();
            let in_grid = seg_bbox.overlaps(grid.bbox);
            if in_grid {
                let (cx0, cx1, cy0, cy1) = grid.cell_range(seg_bbox);
                let num_cells = (cx1 - cx0 + 1) * (cy1 - cy0 + 1);
                if num_cells == 1 && grid.overflow.is_empty() {
                    // Single cell with no overflow: items are strictly ascending in `idx`,
                    // so we can accumulate directly with zero dedup or sort overhead.
                    for &idx in grid.cell_items(cx0, cy0) {
                        match Self::eval_one(
                            &self.entries,
                            all_nogos,
                            self.all_active,
                            &self.active_bits,
                            seg_bbox,
                            lon1,
                            lat1,
                            lon2,
                            lat2,
                            seg,
                            shortest_match,
                            true,
                            can_add_soft,
                            idx,
                            &mut self.splits_scratch,
                        ) {
                            ControlFlow::Break(hard) => return hard,
                            ControlFlow::Continue(Some(p)) => {
                                if nogo_cost >= 0.0 {
                                    nogo_cost += p;
                                }
                            }
                            ControlFlow::Continue(None) => {}
                        }
                    }
                    return nogo_cost;
                }

                if num_cells <= MAX_SEG_CELLS {
                    let mut first_soft: Option<(u32, f64)> = None;
                    self.soft_hits_scratch.clear();
                    let record_soft = |idx: u32,
                                       penalty: f64,
                                       first: &mut Option<(u32, f64)>,
                                       buf: &mut Vec<(u32, f64)>| {
                        if let Some(prev) = *first {
                            if buf.is_empty() {
                                buf.push(prev);
                            }
                            buf.push((idx, penalty));
                        } else {
                            *first = Some((idx, penalty));
                        }
                    };

                    if num_cells == 1 {
                        for &idx in grid.cell_items(cx0, cy0) {
                            match Self::eval_one(
                                &self.entries,
                                all_nogos,
                                self.all_active,
                                &self.active_bits,
                                seg_bbox,
                                lon1,
                                lat1,
                                lon2,
                                lat2,
                                seg,
                                shortest_match,
                                true,
                                can_add_soft,
                                idx,
                                &mut self.splits_scratch,
                            ) {
                                ControlFlow::Break(hard) => return hard,
                                ControlFlow::Continue(Some(p)) => {
                                    record_soft(idx, p, &mut first_soft, &mut self.soft_hits_scratch);
                                }
                                ControlFlow::Continue(None) => {}
                            }
                        }
                    } else {
                        if self.query_epoch == u32::MAX {
                            self.seen_epoch.fill(0);
                            self.query_epoch = 1;
                        } else {
                            self.query_epoch += 1;
                        }
                        let epoch = self.query_epoch;
                        for cy in cy0..=cy1 {
                            for cx in cx0..=cx1 {
                                for &idx in grid.cell_items(cx, cy) {
                                    let slot = &mut self.seen_epoch[idx as usize];
                                    if *slot == epoch {
                                        continue;
                                    }
                                    *slot = epoch;
                                    match Self::eval_one(
                                        &self.entries,
                                        all_nogos,
                                        self.all_active,
                                        &self.active_bits,
                                        seg_bbox,
                                        lon1,
                                        lat1,
                                        lon2,
                                        lat2,
                                        seg,
                                        shortest_match,
                                        true,
                                        can_add_soft,
                                        idx,
                                        &mut self.splits_scratch,
                                    ) {
                                        ControlFlow::Break(hard) => return hard,
                                        ControlFlow::Continue(Some(p)) => {
                                            record_soft(
                                                idx,
                                                p,
                                                &mut first_soft,
                                                &mut self.soft_hits_scratch,
                                            );
                                        }
                                        ControlFlow::Continue(None) => {}
                                    }
                                }
                            }
                        }
                    }

                    for &idx in &grid.overflow {
                        match Self::eval_one(
                            &self.entries,
                            all_nogos,
                            self.all_active,
                            &self.active_bits,
                            seg_bbox,
                            lon1,
                            lat1,
                            lon2,
                            lat2,
                            seg,
                            shortest_match,
                            true,
                            can_add_soft,
                            idx,
                            &mut self.splits_scratch,
                        ) {
                            ControlFlow::Break(hard) => return hard,
                            ControlFlow::Continue(Some(p)) => {
                                record_soft(idx, p, &mut first_soft, &mut self.soft_hits_scratch);
                            }
                            ControlFlow::Continue(None) => {}
                        }
                    }

                    if !self.soft_hits_scratch.is_empty() {
                        self.soft_hits_scratch.sort_unstable_by_key(|&(idx, _)| idx);
                        for &(_, penalty) in &self.soft_hits_scratch {
                            if nogo_cost >= 0.0 {
                                nogo_cost += penalty;
                            }
                        }
                    } else if let Some((_, penalty)) = first_soft
                        && nogo_cost >= 0.0
                    {
                        nogo_cost += penalty;
                    }
                    return nogo_cost;
                }
            } else {
                // Outside grid bbox: only overflow nogos can overlap (and overflow is sorted ascending).
                for &idx in &grid.overflow {
                    match Self::eval_one(
                        &self.entries,
                        all_nogos,
                        self.all_active,
                        &self.active_bits,
                        seg_bbox,
                        lon1,
                        lat1,
                        lon2,
                        lat2,
                        seg,
                        shortest_match,
                        true,
                        can_add_soft,
                        idx,
                        &mut self.splits_scratch,
                    ) {
                        ControlFlow::Break(hard) => return hard,
                        ControlFlow::Continue(Some(p)) => {
                            if nogo_cost >= 0.0 {
                                nogo_cost += p;
                            }
                        }
                        ControlFlow::Continue(None) => {}
                    }
                }
                return nogo_cost;
            }
        }

        // Linear scan in strictly ascending `idx` order: accumulate directly with zero scratch/sort.
        for &idx in &self.active_indices {
            match Self::eval_one(
                &self.entries,
                all_nogos,
                true,
                &self.active_bits,
                seg_bbox,
                lon1,
                lat1,
                lon2,
                lat2,
                seg,
                shortest_match,
                trust_short_bbox,
                can_add_soft,
                idx,
                &mut self.splits_scratch,
            ) {
                ControlFlow::Break(hard) => return hard,
                ControlFlow::Continue(Some(p)) => {
                    if nogo_cost >= 0.0 {
                        nogo_cost += p;
                    }
                }
                ControlFlow::Continue(None) => {}
            }
        }
        nogo_cost
    }
}

/// Mutable search context holding active nogos, waypoint endpoint snap state, and direction flag.
#[derive(Debug)]
pub struct SearchContext {
    pub profile: Arc<CompiledProfile>,
    pub config: RoutingConfig,
    // Bounds, indices and geometry must always describe the same list.
    all_nogos: Vec<NogoArea>,
    pub(crate) nogo_index: NogoSpatialIndex,
    pub inverse_direction: bool,
    pub start_direction: Option<i32>,
    pub start_direction_valid: bool,
    pub active_target: Option<SegmentTarget>,
    pub pending_endpoint: Option<SegmentTarget>,
    pub is_endpoint: bool,
    pub start_matched: bool,
    pub start_match_radius: f64,
    /// The first failed leg so far and this search's own leg, while legs run in parallel.
    pub(crate) earlier_failure: Option<(Arc<AtomicUsize>, usize)>,
}

impl SearchContext {
    /// Whether an earlier leg failed, which makes this search's result useless.
    pub(crate) fn earlier_leg_failed(&self) -> bool {
        self.earlier_failure
            .as_ref()
            .is_some_and(|(failed, leg)| failed.load(Ordering::Relaxed) < *leg)
    }

    pub fn new(
        profile: Arc<CompiledProfile>,
        config: RoutingConfig,
        nogos: Vec<NogoArea>,
        heading: Option<i32>,
    ) -> Self {
        let nogo_index = NogoSpatialIndex::new(&nogos);
        Self {
            profile,
            config,
            all_nogos: nogos,
            nogo_index,
            inverse_direction: false,
            start_direction: heading,
            start_direction_valid: false,
            active_target: None,
            pending_endpoint: None,
            is_endpoint: false,
            start_matched: false,
            start_match_radius: f64::INFINITY,
            earlier_failure: None,
        }
    }

    /// All nogos, including those disabled for the current leg.
    pub fn all_nogos(&self) -> &[NogoArea] {
        &self.all_nogos
    }

    /// Replace the restrictions between legs and reset the active set.
    /// Call `clean_nogo_list` to apply the next leg's waypoint exclusions.
    pub fn replace_nogos(&mut self, nogos: Vec<NogoArea>) {
        self.nogo_index = NogoSpatialIndex::new(&nogos);
        self.all_nogos = nogos;
    }

    /// Returns the number of currently active nogos for this leg.
    pub fn active_nogo_count(&self) -> usize {
        self.nogo_index.active_indices.len()
    }

    /// Returns `true` if the nogo at `idx` in `all_nogos` is currently active.
    pub fn is_nogo_active(&self, idx: usize) -> bool {
        idx < self.nogo_index.entries.len() && self.nogo_index.is_active(idx)
    }

    /// Disables nogos containing any of the given waypoints for the current leg without cloning.
    pub fn clean_nogo_list(&mut self, waypoints: &[RawCoord]) {
        self.nogo_index.clean(&self.all_nogos, waypoints);
    }

    pub fn restore_nogo_list(&mut self) {
        self.nogo_index.restore();
    }

    pub fn check_matched_waypoints_against_nogos(&self, matched: &mut Vec<MatchedWaypoint>) -> Result<()> {
        if self.all_nogos.is_empty() || matched.len() < 2 {
            return Ok(());
        }
        let len = matched.len();
        let mut kept = Vec::with_capacity(len);
        let mut prev_was_inside = false;

        for i in 0..len {
            let mwp = &matched[i];
            let inside = mwp.crosspoint.is_some_and(|cp| {
                self.all_nogos
                    .iter()
                    .any(|n| n.is_hard() && n.contains_point(cp))
            });
            if inside {
                let prev_direct = i > 0 && matched[i - 1].wpt_type == WaypointType::Direct;
                let use_anyway =
                    i == 0 || mwp.wpt_type == WaypointType::Direct || prev_direct || prev_was_inside;
                if use_anyway {
                    prev_was_inside = true;
                    kept.push(mwp.clone());
                } else if i == len - 1 {
                    return Err(RoutingError::WaypointInNogo("last waypoint in restricted area".into()));
                } else {
                    prev_was_inside = false;
                }
            } else {
                prev_was_inside = false;
                kept.push(mwp.clone());
            }
        }
        if kept.len() < 2 {
            return Err(RoutingError::WaypointInNogo("waypoint in restricted area".into()));
        }
        *matched = kept;
        Ok(())
    }

    pub fn set_waypoint(
        &mut self,
        target: SegmentTarget,
        pending: Option<SegmentTarget>,
        is_endpoint: bool,
    ) {
        self.active_target = Some(target);
        self.pending_endpoint = pending;
        self.is_endpoint = is_endpoint;
        self.start_matched = false;
        self.start_match_radius = f64::INFINITY;
    }

    pub fn check_pending_endpoint(&mut self) -> bool {
        if let Some(ep) = self.pending_endpoint.take() {
            self.active_target = Some(ep);
            self.is_endpoint = true;
            true
        } else {
            false
        }
    }

    pub fn unset_waypoint(&mut self) {
        self.active_target = None;
        self.pending_endpoint = None;
        self.is_endpoint = false;
        self.start_matched = false;
        self.start_match_radius = f64::INFINITY;
    }

    /// Computes distance in meters, shortest-waypoint snap, and nogo penalty for one sub-section
    /// (exact port of `RoutingContext.calcDistance`).
    pub fn calc_distance(
        &mut self,
        mut lon1: i32,
        mut lat1: i32,
        mut lon2: i32,
        mut lat2: i32,
        accumulated_nogo_cost: f64,
    ) -> SegmentEval {
        let [dlon2m, dlat2m] = lon_lat_to_meter_scales(midpoint(lat1, lat2));
        if self.active_target.is_none() && self.active_nogo_count() == 0 {
            let dx = difference(lon2, lon1) * dlon2m;
            let dy = difference(lat2, lat1) * dlat2m;
            let d = (dy * dy + dx * dx).sqrt();
            return SegmentEval {
                dist_m: whole_meters(d),
                nogo_cost: accumulated_nogo_cost,
                shortest_match: false,
                way_fraction: 0.0,
                shortest_coord: RawCoord::new(lon1, lat1),
            };
        }

        let mut seg = SegmentGeo::new(
            RawCoord::new(lon1, lat1),
            RawCoord::new(lon2, lat2),
            dlon2m,
            dlat2m,
        );

        let mut shortest_match = false;
        let mut way_fraction = 0.0;
        let mut shortest_coord = RawCoord::new(lon1, lat1);
        let mut nogo_cost = accumulated_nogo_cost;

        // 1. Check active start/end waypoint snap target first (supports zero-length segments
        //    so coincident start/end snaps on exact vertices are never skipped).
        if let Some(target) = self.active_target.as_mut()
            && let Some(proj) = seg.project_point(target.coord, target.radius, false)
        {
            shortest_match = true;
            target.radius = proj.radius;
            way_fraction = proj.way_fraction;
            shortest_coord = proj.point;

            if self.is_endpoint {
                way_fraction = 1.0 - way_fraction;
                lon2 = shortest_coord.ilon;
                lat2 = shortest_coord.ilat;
            } else {
                self.start_matched = true;
                self.start_match_radius = proj.radius;
                nogo_cost = 0.0;
                lon1 = shortest_coord.ilon;
                lat1 = shortest_coord.ilat;
            }
            seg = SegmentGeo::new(
                RawCoord::new(lon1, lat1),
                RawCoord::new(lon2, lat2),
                dlon2m,
                dlat2m,
            );
        }

        // 2. Check nogo areas against the (possibly truncated) segment
        let seg_d = seg.d();
        if seg.d2 > 0.0 {
            nogo_cost = self.nogo_index.eval_segment(
                &self.all_nogos,
                lon1,
                lat1,
                lon2,
                lat2,
                &seg,
                shortest_match,
                nogo_cost,
            );
        }

        SegmentEval {
            dist_m: whole_meters(seg_d),
            nogo_cost,
            shortest_match,
            way_fraction,
            shortest_coord,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_can_set_everything_the_engine_reads() {
        let sources = [include_str!("config.rs"), include_str!("model.rs")];
        let call = ["profile", ".global_"].concat(); // Not in one piece, or it finds itself.
        let mut count = 0;
        for call in sources.iter().flat_map(|s| s.split(&call).skip(1)) {
            let name = call.split('"').nth(1).expect("a name in quotes");
            assert!(is_engine_variable(&name.replace("{}", "3")), "{name} is missing in the list");
            count += 1;
        }
        assert!(count > ENGINE_VARIABLES.len(), "found only {count}");
        assert!(!is_engine_variable("cost_ToLeft_from_H_class7"));
        assert!(!is_engine_variable("unknown"));
    }
}

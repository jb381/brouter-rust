//! Routing configuration, request parameters, and runtime `RoutingContext`.

use std::collections::HashMap;
use std::sync::Arc;

use brouter_expressions::CompiledProfile;
use brouter_mapaccess::{MatchedWaypoint, WaypointType};
use brouter_util::{LonLat, RawCoord, distance, lon_lat_to_meter_scales};

use crate::error::{Result, RoutingError};
use crate::nogo::NogoArea;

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
#[serde(rename_all = "lowercase")]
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
    pub track_name: Option<String>,
    pub export_waypoints: bool,
    pub export_corrected_waypoints: bool,
    pub turn_instruction_mode: Option<TurnInstructionMode>,
    pub heading: Option<i32>,
    pub engine_mode: EngineMode,
    pub profile_params: HashMap<String, String>,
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
            track_name: None,
            export_waypoints: false,
            export_corrected_waypoints: false,
            turn_instruction_mode: None,
            heading: None,
            engine_mode: EngineMode::Routing,
            profile_params: HashMap::new(),
            roundtrip_distance_m: None,
            roundtrip_direction_deg: None,
            roundtrip_points: None,
            allow_same_way_back: false,
            timeout_ms: Some(60_000),
        }
    }

    pub fn from_lon_lats(points: &[LonLat]) -> Self {
        let waypoints = points
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let name = if i == 0 {
                    "from".to_owned()
                } else if i + 1 == points.len() {
                    "to".to_owned()
                } else {
                    format!("via{i}")
                };
                WaypointInput::from_lon_lat(name, p.lon, p.lat)
            })
            .collect();
        Self::new(waypoints)
    }
}

/// Immutable profile-derived routing configuration matching `RoutingContext.readGlobalConfig`.
#[derive(Debug, Clone)]
pub struct RoutingConfig {
    pub car_mode: bool,
    pub bike_mode: bool,
    pub foot_mode: bool,
    pub consider_turn_restrictions: bool,
    pub process_unused_tags: bool,
    pub pass1_coefficient: f64,
    pub pass2_coefficient: f64,
    pub elevation_penalty_buffer: i32,
    pub elevation_max_buffer: i32,
    pub elevation_buffer_reduce: i32,
    pub waypoint_catching_range: f64,
    pub correct_misplaced_via_points: bool,
    pub correct_misplaced_via_points_distance: f64,
    pub continue_straight: bool,
    pub use_dynamic_distance: bool,
    pub build_beeline_on_range: bool,
    pub show_speed: bool,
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

impl RoutingConfig {
    pub fn from_profile(profile: &CompiledProfile, req: &RoutingRequest) -> Self {
        let car_mode = profile.global_bool("validForCars", false);
        let bike_mode = profile.global_bool("validForBikes", false);
        let foot_mode = profile.global_bool("validForFoot", false);

        let profile_ti = profile.global_var("turnInstructionMode", 0.0) as i32;
        let turn_instruction_mode = match req.turn_instruction_mode {
            Some(TurnInstructionMode::AutoChoose) | None => {
                if profile_ti == 1 {
                    TurnInstructionMode::OsmAndStyle
                } else {
                    TurnInstructionMode::from_code(profile_ti)
                }
            }
            Some(explicit) => explicit,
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
            process_unused_tags: profile.global_bool("processUnusedTags", false),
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
            continue_straight: profile.global_bool("continueStraight", false),
            use_dynamic_distance: profile.global_var("use_dynamic_range", 1.0) == 1.0,
            build_beeline_on_range: profile.global_var("add_beeline", 0.0) == 1.0,
            show_speed: profile.global_bool("showspeed", false),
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
            cost_to_left_from_h: [
                profile.global_var("cost_ToLeft_from_H_class1", 0.0) as i32,
                profile.global_var("cost_ToLeft_from_H_class2", 0.0) as i32,
                profile.global_var("cost_ToLeft_from_H_class3", 0.0) as i32,
                profile.global_var("cost_ToLeft_from_H_class4", 0.0) as i32,
                profile.global_var("cost_ToLeft_from_H_class5", 0.0) as i32,
                profile.global_var("cost_ToLeft_from_H_class6", 0.0) as i32,
            ],
            cost_to_right_from_h: [
                profile.global_var("cost_ToRight_from_H_class1", 0.0) as i32,
                profile.global_var("cost_ToRight_from_H_class2", 0.0) as i32,
                profile.global_var("cost_ToRight_from_H_class3", 0.0) as i32,
                profile.global_var("cost_ToRight_from_H_class4", 0.0) as i32,
                profile.global_var("cost_ToRight_from_H_class5", 0.0) as i32,
                profile.global_var("cost_ToRight_from_H_class6", 0.0) as i32,
            ],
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

/// Mutable search context holding active nogos, waypoint endpoint snap state, and direction flag.
#[derive(Debug)]
pub struct SearchContext {
    pub profile: Arc<CompiledProfile>,
    pub config: RoutingConfig,
    pub all_nogos: Vec<NogoArea>,
    pub active_nogos: Vec<NogoArea>,
    pub inverse_direction: bool,
    pub start_direction: Option<i32>,
    pub start_direction_valid: bool,
    pub active_target: Option<SegmentTarget>,
    pub pending_endpoint: Option<SegmentTarget>,
    pub is_endpoint: bool,
}

impl SearchContext {
    pub fn new(profile: Arc<CompiledProfile>, config: RoutingConfig, nogos: Vec<NogoArea>, heading: Option<i32>) -> Self {
        Self {
            profile,
            config,
            active_nogos: nogos.clone(),
            all_nogos: nogos,
            inverse_direction: false,
            start_direction: heading,
            start_direction_valid: false,
            active_target: None,
            pending_endpoint: None,
            is_endpoint: false,
        }
    }

    /// Removes nogos containing any of the given waypoints for the current leg.
    pub fn clean_nogo_list(&mut self, waypoints: &[RawCoord]) {
        self.active_nogos = self
            .all_nogos
            .iter()
            .filter(|nogo| !waypoints.iter().any(|&wp| nogo.contains_point(wp)))
            .cloned()
            .collect();
    }

    pub fn restore_nogo_list(&mut self) {
        self.active_nogos = self.all_nogos.clone();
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
        let [dlon2m, dlat2m] = lon_lat_to_meter_scales((lat1 + lat2) >> 1);
        let mut dx = f64::from(lon2 - lon1) * dlon2m;
        let mut dy = f64::from(lat2 - lat1) * dlat2m;
        let mut d = (dy * dy + dx * dx).sqrt();

        let mut shortest_match = false;
        let mut way_fraction = 0.0;
        let mut shortest_coord = RawCoord::new(lon1, lat1);
        let mut nogo_cost = accumulated_nogo_cost;

        if d > 0.0 {
            // 1. Check active start/end waypoint snap target first (matches index 0 in Java's nogopoints)
            if let Some(target) = self.active_target.as_mut() {
                let x1 = f64::from(lon1 - target.coord.ilon) * dlon2m;
                let y1 = f64::from(lat1 - target.coord.ilat) * dlat2m;
                let x2 = f64::from(lon2 - target.coord.ilon) * dlon2m;
                let y2 = f64::from(lat2 - target.coord.ilat) * dlat2m;
                let r12 = x1 * x1 + y1 * y1;
                let r22 = x2 * x2 + y2 * y2;
                let mut radius = if r12 < r22 {
                    (y1 * dx - x1 * dy).abs() / d
                } else {
                    (y2 * dx - x2 * dy).abs() / d
                };
                if radius < target.radius {
                    let mut s1 = x1 * dx + y1 * dy;
                    let mut s2 = x2 * dx + y2 * dy;
                    if s1 < 0.0 {
                        s1 = -s1;
                        s2 = -s2;
                    }
                    let within = if s2 > 0.0 {
                        radius = (if s1 < s2 { r12 } else { r22 }).sqrt();
                        radius <= target.radius
                    } else {
                        true
                    };
                    if within {
                        shortest_match = true;
                        target.radius = radius;
                        if s2 < 0.0 {
                            way_fraction = -s2 / (d * d);
                            let xm = x2 - way_fraction * dx;
                            let ym = y2 - way_fraction * dy;
                            shortest_coord = RawCoord::new(
                                (xm / dlon2m + f64::from(target.coord.ilon)) as i32,
                                (ym / dlat2m + f64::from(target.coord.ilat)) as i32,
                            );
                        } else if s1 > s2 {
                            way_fraction = 0.0;
                            shortest_coord = RawCoord::new(lon2, lat2);
                        } else {
                            way_fraction = 1.0;
                            shortest_coord = RawCoord::new(lon1, lat1);
                        }

                        if self.is_endpoint {
                            way_fraction = 1.0 - way_fraction;
                            lon2 = shortest_coord.ilon;
                            lat2 = shortest_coord.ilat;
                        } else {
                            nogo_cost = 0.0;
                            lon1 = shortest_coord.ilon;
                            lat1 = shortest_coord.ilat;
                        }
                        dx = f64::from(lon2 - lon1) * dlon2m;
                        dy = f64::from(lat2 - lat1) * dlat2m;
                        d = (dy * dy + dx * dx).sqrt();
                    }
                }
            }

            // 2. Check nogo areas against the (possibly truncated) segment
            if d > 0.0 {
                for nogo in &self.active_nogos {
                    let x1 = f64::from(lon1 - nogo.center.ilon) * dlon2m;
                    let y1 = f64::from(lat1 - nogo.center.ilat) * dlat2m;
                    let x2 = f64::from(lon2 - nogo.center.ilon) * dlon2m;
                    let y2 = f64::from(lat2 - nogo.center.ilat) * dlat2m;
                    let r12 = x1 * x1 + y1 * y1;
                    let r22 = x2 * x2 + y2 * y2;
                    let mut radius = if r12 < r22 {
                        (y1 * dx - x1 * dy).abs() / d
                    } else {
                        (y2 * dx - x2 * dy).abs() / d
                    };
                    if radius >= nogo.radius {
                        continue;
                    }
                    let mut s1 = x1 * dx + y1 * dy;
                    let mut s2 = x2 * dx + y2 * dy;
                    if s1 < 0.0 {
                        s1 = -s1;
                        s2 = -s2;
                    }
                    if s2 > 0.0 {
                        radius = (if s1 < s2 { r12 } else { r22 }).sqrt();
                        if radius > nogo.radius {
                            continue;
                        }
                    }

                    match &nogo.polygon {
                        None => match nogo.weight {
                            None => nogo_cost = -1.0,
                            Some(w) => {
                                if nogo_cost >= 0.0 {
                                    nogo_cost +=
                                        nogo.distance_within_circle(lon1, lat1, lon2, lat2, d) * w;
                                }
                            }
                        },
                        Some(poly) => {
                            let hit = poly.intersects(lon1, lat1, lon2, lat2)
                                || (poly.closed
                                    && (poly.is_within(i64::from(lon1), i64::from(lat1))
                                        || poly.is_within(i64::from(lon2), i64::from(lat2))));
                            if hit {
                                match nogo.weight {
                                    None => nogo_cost = -1.0,
                                    Some(w) => {
                                        if nogo_cost >= 0.0 {
                                            nogo_cost += if poly.closed {
                                                poly.distance_within_polygon(
                                                    lon1, lat1, lon2, lat2,
                                                ) * w
                                            } else {
                                                w
                                            };
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let _ = distance; // keep import clean
        SegmentEval {
            dist_m: d.round().max(1.0) as i32,
            nogo_cost,
            shortest_match,
            way_fraction,
            shortest_coord,
        }
    }
}

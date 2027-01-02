//! Strongly typed MCP tool request/response schemas and route summarization helpers.

use std::collections::HashMap;
use std::fmt;

use brouter_core::climbs::{Category as ClimbCategory, detect_climbs};
use brouter_core::{OsmTrack, OutputFormat, RouteOutput, format_track};
use brouter_expressions::{ParamType, ProfileParamMeta};
use brouter_mapaccess::SegmentBounds;
use brouter_service::ProfileSummary;
use brouter_util::RawCoord;
pub use brouter_util::is_valid_lon_lat;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Geographic coordinate in WGS84 decimal degrees.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Coordinate {
    /// Longitude in degrees (`-180.0..=180.0`, East positive).
    #[schemars(range(min = -180.0, max = 180.0))]
    pub lon: f64,
    /// Latitude in degrees (`-90.0..=90.0`, North positive).
    #[schemars(range(min = -90.0, max = 90.0))]
    pub lat: f64,
    /// Optional label for this waypoint (e.g. `"Start"`, `"Cafe"`, `"Destination"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// When `true`, connect directly (beeline) from this waypoint to the next.
    #[serde(default)]
    pub direct: bool,
}

/// Zero-allocation display helper for indexed request fields (e.g. `waypoints[0]`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct IndexedField<'a>(pub(crate) &'a str, pub(crate) usize);

impl fmt::Display for IndexedField<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}[{}]", self.0, self.1)
    }
}

struct SubIndexedField<'a, D>(&'a D, &'a str, usize);

impl<D: fmt::Display> fmt::Display for SubIndexedField<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}[{}]", self.0, self.1, self.2)
    }
}

impl Coordinate {
    pub fn validate(&self, field: impl fmt::Display) -> Result<(), String> {
        if !is_valid_lon_lat(self.lon, self.lat) {
            return Err(format!(
                "invalid {field} coordinate ({}, {}): lon must be in [-180, 180] and lat in [-90, 90]",
                self.lon, self.lat
            ));
        }
        Ok(())
    }
}

/// Circular no-go zone to avoid or penalize during routing.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NogoCircleInput {
    /// Center longitude in degrees (`-180.0..=180.0`).
    #[schemars(range(min = -180.0, max = 180.0))]
    pub lon: f64,
    /// Center latitude in degrees (`-90.0..=90.0`).
    #[schemars(range(min = -90.0, max = 90.0))]
    pub lat: f64,
    /// Radius in meters (`>= 1` and `<= 100000`).
    #[schemars(range(min = 1.0, max = 100_000.0))]
    pub radius_m: f64,
    /// Optional penalty weight (`>= 0`). Omit for a strict hard-avoid no-go area.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0.0))]
    pub weight: Option<f64>,
}

impl NogoCircleInput {
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_lon_lat(self.lon, self.lat) {
            return Err(format!("invalid nogo center ({}, {})", self.lon, self.lat));
        }
        if !self.radius_m.is_finite() || !(1.0..=100_000.0).contains(&self.radius_m) {
            return Err(format!(
                "invalid nogo radius_m {}: must be in [1, 100000]",
                self.radius_m
            ));
        }
        if let Some(w) = self.weight
            && (!w.is_finite() || w < 0.0)
        {
            return Err(format!("invalid nogo weight {w}: must be finite and >= 0"));
        }
        Ok(())
    }
}

/// Polygonal or polyline no-go zone to avoid or penalize during routing.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NogoShapeInput {
    /// Ordered vertices (`2..=200` for polylines, `3..=200` for closed polygons).
    #[schemars(length(min = 2, max = 200))]
    pub points: Vec<Coordinate>,
    /// Optional penalty weight (`>= 0`). Omit for a strict hard-avoid no-go area.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0.0))]
    pub weight: Option<f64>,
}

impl NogoShapeInput {
    pub fn validate(&self, closed: bool, field: impl fmt::Display) -> Result<(), String> {
        let min_pts = if closed { 3 } else { 2 };
        if self.points.len() < min_pts || self.points.len() > 200 {
            return Err(format!(
                "{field} must contain between {min_pts} and 200 coordinates"
            ));
        }
        for (i, pt) in self.points.iter().enumerate() {
            pt.validate(SubIndexedField(&field, "points", i))?;
        }
        if let Some(w) = self.weight
            && (!w.is_finite() || w < 0.0)
        {
            return Err(format!(
                "invalid {field} weight {w}: must be finite and >= 0"
            ));
        }
        Ok(())
    }

    pub fn to_nogo_area(&self, name: impl Into<String>, closed: bool) -> brouter_core::NogoArea {
        let coords: Vec<RawCoord> = self
            .points
            .iter()
            .map(|p| RawCoord::from_lon_lat(p.lon, p.lat))
            .collect();
        brouter_core::NogoArea::polygon(name, coords, closed, self.weight)
    }
}

/// Public profile summary exposed via MCP tools and resources.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProfileInfo {
    /// Profile identifier without `.brf` extension (e.g. `trekking`, `gravel`, `car-vario`).
    pub name: String,
    /// Cost model class (`StdModel`, `KinematicModel`, or `KinematicNoCostModel`).
    pub model: String,
    /// Whether the profile sets `validForBikes`.
    pub valid_for_bikes: bool,
    /// Whether the profile sets `validForCars`.
    pub valid_for_cars: bool,
    /// Whether the profile sets `validForFoot`.
    pub valid_for_foot: bool,
    /// Tunable `%param%` variables parsed from `.brf` comments.
    pub params: Vec<ProfileParamInfo>,
}

/// Tunable parameter metadata extracted from a `.brf` profile.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProfileParamInfo {
    pub name: String,
    pub description: String,
    pub default_value: f32,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<ProfileChoiceOption>>,
}

/// One labeled choice option for a `choice`-typed `.brf` parameter.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProfileChoiceOption {
    pub value: String,
    pub label: String,
}

impl From<&ProfileSummary> for ProfileInfo {
    fn from(summary: &ProfileSummary) -> Self {
        Self {
            name: summary.name.clone(),
            model: summary.model.clone(),
            valid_for_bikes: summary.valid_for_bikes,
            valid_for_cars: summary.valid_for_cars,
            valid_for_foot: summary.valid_for_foot,
            params: summary.params.iter().map(Into::into).collect(),
        }
    }
}

impl From<&ProfileParamMeta> for ProfileParamInfo {
    fn from(meta: &ProfileParamMeta) -> Self {
        let (kind, choices) = match &meta.param_type {
            ParamType::Boolean => ("boolean", None),
            ParamType::Number => ("number", None),
            ParamType::Choice { options } => (
                "choice",
                Some(
                    options
                        .iter()
                        .map(|(v, l)| ProfileChoiceOption {
                            value: v.clone(),
                            label: l.clone(),
                        })
                        .collect(),
                ),
            ),
        };
        Self {
            name: meta.name.clone(),
            description: meta.description.clone(),
            default_value: meta.default_value,
            kind: kind.to_owned(),
            choices,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct ListProfilesRequest {
    /// Optional transport mode filter: `"bike"`, `"car"`, or `"foot"`.
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ListProfilesResponse {
    pub count: usize,
    pub profiles: Vec<ProfileInfo>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GetProfileSourceRequest {
    /// Profile name without `.brf` extension (e.g. `"trekking"`, `"gravel"`, `"fastbike"`).
    #[schemars(length(min = 1, max = 128))]
    pub name: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GetProfileSourceResponse {
    pub name: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SegmentTileInfo {
    pub name: String,
    pub min_lon: i32,
    pub min_lat: i32,
    pub max_lon: i32,
    pub max_lat: i32,
    pub size_bytes: u64,
}

impl From<SegmentBounds> for SegmentTileInfo {
    fn from(b: SegmentBounds) -> Self {
        Self {
            name: b.name,
            min_lon: b.lon_min,
            min_lat: b.lat_min,
            max_lon: b.lon_max,
            max_lat: b.lat_max,
            size_bytes: b.size_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ListSegmentsResponse {
    pub count: usize,
    pub segments: Vec<SegmentTileInfo>,
}

fn default_profile() -> String {
    "trekking".to_owned()
}

fn default_max_turns() -> usize {
    30
}

/// Shared point-to-point routing parameters embedded in [`PlanRouteRequest`] and
/// [`ExportRouteGpxRequest`] via `#[serde(flatten)]`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RouteRequestParams {
    /// Ordered list of 2..=50 waypoints (`[start, ...vias, destination]`).
    #[schemars(length(min = 2, max = 50))]
    pub waypoints: Vec<Coordinate>,
    /// Routing profile name (default `"trekking"`). Call `list_profiles` to see available profiles.
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Alternative route index: `0` = primary route, `1..=3` = alternatives.
    #[serde(default)]
    #[schemars(range(min = 0, max = 3))]
    pub alternative_idx: u8,
    /// Optional circular no-go areas to avoid or penalize (max 50 total across circles/polylines/polygons).
    #[serde(default)]
    #[schemars(length(max = 50))]
    pub nogos: Vec<NogoCircleInput>,
    /// Optional polyline no-go barriers (each with 2..=200 vertices).
    #[serde(default)]
    #[schemars(length(max = 50))]
    pub nogo_polylines: Vec<NogoShapeInput>,
    /// Optional closed polygon no-go zones (each with 3..=200 vertices).
    #[serde(default)]
    #[schemars(length(max = 50))]
    pub nogo_polygons: Vec<NogoShapeInput>,
    /// Optional `.brf` `%param%` overrides (e.g. `{"avoid_unsafe": "1"}`).
    #[serde(default)]
    pub profile_overrides: HashMap<String, String>,
    /// Optional turn instruction mode (`0..=9`, default `3`).
    #[serde(default)]
    #[schemars(range(min = 0, max = 9))]
    pub turn_instruction_mode: Option<i32>,
    /// Optional initial travel heading in degrees (`-360.0..=360.0`, rounded to integer degrees).
    #[serde(default)]
    #[schemars(range(min = -360.0, max = 360.0))]
    pub heading_deg: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PlanRouteRequest {
    #[serde(flatten)]
    pub route: RouteRequestParams,
    /// Maximum turn instructions returned in the summary (default `30`, set `0` to omit).
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    /// Include full GPX XML payload in the response (default `false` to keep responses concise).
    #[serde(default)]
    pub include_gpx: bool,
    /// Include full GeoJSON payload in the response (default `false`).
    #[serde(default)]
    pub include_geojson: bool,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PlanRoundtripRequest {
    /// Start and end coordinate for the circular loop.
    pub start: Coordinate,
    /// Approximate loop radius / excursion distance in kilometers (default `5.0`, max `100.0`).
    #[serde(default)]
    #[schemars(range(min = 0.1, max = 100.0))]
    pub radius_km: Option<f64>,
    /// Initial compass bearing in degrees (`-360.0..=360.0`; `0` = North, `90` = East).
    #[serde(default)]
    #[schemars(range(min = -360.0, max = 360.0))]
    pub direction_deg: Option<f64>,
    /// Number of loop shaping vertices (`3..=12`, default `5`).
    #[serde(default)]
    #[schemars(range(min = 3, max = 12))]
    pub loop_points: Option<usize>,
    /// Allow out-and-back along the same roads instead of a loop (default `false`).
    #[serde(default)]
    pub allow_same_way_back: bool,
    /// Routing profile name (default `"trekking"`).
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Alternative route index (`0..=3`, default `0`).
    #[serde(default)]
    #[schemars(range(min = 0, max = 3))]
    pub alternative_idx: u8,
    /// Optional circular no-go areas (max 50 total across circles/polylines/polygons).
    #[serde(default)]
    #[schemars(length(max = 50))]
    pub nogos: Vec<NogoCircleInput>,
    /// Optional polyline no-go barriers (each with 2..=200 vertices).
    #[serde(default)]
    #[schemars(length(max = 50))]
    pub nogo_polylines: Vec<NogoShapeInput>,
    /// Optional closed polygon no-go zones (each with 3..=200 vertices).
    #[serde(default)]
    #[schemars(length(max = 50))]
    pub nogo_polygons: Vec<NogoShapeInput>,
    /// Optional `.brf` `%param%` overrides.
    #[serde(default)]
    pub profile_overrides: HashMap<String, String>,
    /// Maximum turn instructions returned (default `30`).
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    /// Include full GPX XML payload (default `false`).
    #[serde(default)]
    pub include_gpx: bool,
    /// Include full GeoJSON payload (default `false`).
    #[serde(default)]
    pub include_geojson: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BoundingBox {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TurnInstruction {
    pub instruction: String,
    pub distance_m: i32,
    pub angle_deg: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lon: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lat: Option<f64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TagDistanceShare {
    pub value: String,
    pub distance_m: i32,
    /// Percentage of total route `distance_m`.
    pub percent: f64,
}

/// A classified sustained ascent along the route, in riding order.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ClimbSummary {
    /// Start distance from the route beginning in kilometers.
    pub start_km: f64,
    /// Summit distance from the route beginning in kilometers.
    pub end_km: f64,
    /// Climb length in meters.
    pub length_m: i32,
    /// Net elevation gain in meters.
    pub rise_m: i32,
    /// Average grade in percent (rounded to 0.1%).
    pub avg_grade_pct: f64,
    /// Climb category (`"Cat 4"`, `"Cat 3"`, `"Cat 2"`, `"Cat 1"`, or `"HC"`).
    pub category: String,
}

fn climb_category_label(category: ClimbCategory) -> &'static str {
    match category {
        ClimbCategory::Four => "Cat 4",
        ClimbCategory::Three => "Cat 3",
        ClimbCategory::Two => "Cat 2",
        ClimbCategory::One => "Cat 1",
        ClimbCategory::HorsCategorie => "HC",
    }
}

const MAX_CLIMBS: usize = 20;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RouteSummaryResponse {
    pub profile: String,
    pub alternative_idx: u8,
    pub distance_m: i32,
    pub distance_km: f64,
    pub filtered_ascend_m: i32,
    /// Net elevation change (end minus start) in meters.
    pub plain_ascend_m: i32,
    pub total_time_s: i32,
    pub total_energy_j: i32,
    pub cost: i32,
    pub track_point_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elevation_min_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elevation_max_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<BoundingBox>,
    /// Total number of classified climbs detected along the route.
    pub climb_count: usize,
    /// Classified climbs in riding order (capped at 20). Omitted when there are no climbs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub climbs: Vec<ClimbSummary>,
    /// Distance breakdown by OSM `highway` tag as a percentage of `distance_m`.
    pub highway_breakdown: Vec<TagDistanceShare>,
    /// Distance breakdown by OSM `surface` tag as a percentage of `distance_m`.
    pub surface_breakdown: Vec<TagDistanceShare>,
    /// Distance breakdown by OSM `tracktype` tag; omitted when 100% `"unspecified"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tracktype_breakdown: Vec<TagDistanceShare>,
    /// Distance breakdown by OSM `smoothness` tag; omitted when 100% `"unspecified"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub smoothness_breakdown: Vec<TagDistanceShare>,
    /// Distance breakdown by OSM `sac_scale` tag; omitted when 100% `"unspecified"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sac_scale_breakdown: Vec<TagDistanceShare>,
    /// Largest distance in meters between an input waypoint and its snapped graph edge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_waypoint_snap_m: Option<f64>,
    pub total_turns: usize,
    pub turns: Vec<TurnInstruction>,
    /// Ready-to-open web UI permalink if `--ui-url` is configured and the route parameters
    /// can be faithfully represented in the web UI URL hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_permalink: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpx: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geojson: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GetPointInfoRequest {
    /// One or more coordinates to query for elevation and snapped OSM road metadata (`1..=50`).
    #[schemars(length(min = 1, max = 50))]
    pub points: Vec<Coordinate>,
    /// Routing profile used for snapping to routable ways (default `"trekking"`).
    #[serde(default = "default_profile")]
    pub profile: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PointInfoItem {
    pub input_lon: f64,
    pub input_lat: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapped_lon: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapped_lat: Option<f64>,
    /// Distance in meters from the input coordinate to the snapped graph edge (rounded to 0.1 m).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snap_distance_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elevation_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub way_tags: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GetPointInfoResponse {
    pub profile: String,
    pub results: Vec<PointInfoItem>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ValidateProfileRequest {
    /// Complete `.brf` profile text to validate against `lookups.dat`.
    #[schemars(length(min = 1))]
    pub source: String,
    /// When `true`, save the validated profile as a custom profile (may overwrite `existing_id`).
    #[serde(default)]
    pub save: bool,
    /// Optional existing `custom_<id>` to overwrite when `save` is `true`.
    #[serde(default)]
    #[schemars(length(min = 1, max = 128))]
    pub existing_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ValidateProfileResponse {
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_profile_id: Option<String>,
    pub profile: ProfileInfo,
}

fn default_geocode_limit() -> usize {
    5
}

/// Request to resolve a place name or address to WGS84 coordinates.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GeocodeRequest {
    /// Free-text place name, address, or landmark (e.g. `"Frankfurt Hauptbahnhof"`).
    #[schemars(length(min = 1, max = 200))]
    pub query: String,
    /// Maximum number of candidate places to return (`1..=10`, default `5`).
    #[serde(default = "default_geocode_limit")]
    #[schemars(range(min = 1, max = 10))]
    pub limit: usize,
    /// Optional location-bias longitude in degrees (`-180..=180`); requires `bias_lat`.
    #[serde(default)]
    #[schemars(range(min = -180.0, max = 180.0))]
    pub bias_lon: Option<f64>,
    /// Optional location-bias latitude in degrees (`-90..=90`); requires `bias_lon`.
    #[serde(default)]
    #[schemars(range(min = -90.0, max = 90.0))]
    pub bias_lat: Option<f64>,
    /// Optional preferred response language tag (e.g. `"en"`, `"de"`, `"fr"`).
    #[serde(default)]
    #[schemars(length(min = 2, max = 16))]
    pub lang: Option<String>,
}

/// A single geocoded location candidate.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GeocodeHit {
    pub name: String,
    pub lon: f64,
    pub lat: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub district: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osm_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osm_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osm_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<BoundingBox>,
    /// Whether this candidate falls within an installed `.rd5` segment tile (when tile listing succeeds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_installed_segments: Option<bool>,
    /// Distance in kilometers from `(bias_lon, bias_lat)` when location bias was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_from_bias_km: Option<f64>,
}

/// Structured geocoding response.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GeocodeResponse {
    pub query: String,
    pub provider: String,
    pub attribution: String,
    pub results: Vec<GeocodeHit>,
}

/// Request to compute a route and save its GPX directly to the server's configured `--export-dir`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExportRouteGpxRequest {
    #[serde(flatten)]
    pub route: RouteRequestParams,
    /// Output filename inside `--export-dir` (e.g. `"frankfurt-mainz.gpx"`; ASCII `[A-Za-z0-9._-]`, must end with `.gpx`).
    #[schemars(length(min = 5, max = 120))]
    pub filename: String,
    /// Allow overwriting an existing file with the same name in `--export-dir` (default `false`).
    #[serde(default)]
    pub overwrite: bool,
    /// Optional track name embedded inside the GPX `<name>` tag.
    #[serde(default)]
    #[schemars(length(min = 1, max = 120))]
    pub track_name: Option<String>,
}

/// Summary returned after writing a GPX file to `--export-dir`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ExportRouteGpxResponse {
    pub path: String,
    pub filename: String,
    pub bytes_written: usize,
    pub profile: String,
    pub alternative_idx: u8,
    pub distance_m: i32,
    pub distance_km: f64,
    pub filtered_ascend_m: i32,
    pub total_time_s: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_permalink: Option<String>,
}

/// Validates a GPX export filename to strictly block directory traversal, hidden files, and unsafe characters.
pub fn validate_export_filename(name: &str) -> Result<(), String> {
    if name.len() < 5 || name.len() > 120 {
        return Err("filename must be between 5 and 120 characters and end with .gpx".to_owned());
    }
    if !name.ends_with(".gpx") {
        return Err("filename must end with .gpx".to_owned());
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return Err("filename must not contain path separators or '..'".to_owned());
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err("filename must start with an ASCII letter or digit".to_owned());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("filename may only contain ASCII letters, digits, '.', '_', and '-'".to_owned());
    }
    Ok(())
}

/// Builds a `brouter-ui` permalink URL if `ui_base_url` is configured and every active routing
/// parameter can be faithfully reproduced by the web UI hash decoder.
#[allow(clippy::too_many_arguments)]
pub fn build_ui_permalink(
    ui_base_url: Option<&str>,
    waypoints: &[Coordinate],
    nogos: &[NogoCircleInput],
    nogo_polygons: &[NogoShapeInput],
    profile: &str,
    profile_overrides: &HashMap<String, String>,
    alternative_idx: u8,
    has_heading: bool,
    has_polylines: bool,
    bbox: Option<&BoundingBox>,
) -> Option<String> {
    let base = ui_base_url?.trim().trim_end_matches('/');
    if base.is_empty() || waypoints.len() < 2 {
        return None;
    }
    // Omit permalink when the route uses options the UI URL hash cannot represent faithfully
    if has_heading
        || has_polylines
        || nogos
            .iter()
            .any(|n| n.weight.is_some() || n.radius_m < 10.0 || n.radius_m > 50_000.0)
        || nogo_polygons
            .iter()
            .any(|p| p.weight.is_some() || p.points.len() < 3)
    {
        return None;
    }

    let mut parts = Vec::new();
    if let Some(bb) = bbox {
        let mid_lat = (bb.min_lat + bb.max_lat) * 0.5;
        let mid_lon = (bb.min_lon + bb.max_lon) * 0.5;
        let span = (bb.max_lat - bb.min_lat).max(bb.max_lon - bb.min_lon);
        let zoom: u8 = if span < 0.02 {
            14
        } else if span < 0.08 {
            12
        } else if span < 0.3 {
            10
        } else if span < 1.2 {
            8
        } else {
            6
        };
        parts.push(format!("map={zoom}/{mid_lat:.4}/{mid_lon:.4}"));
    }
    let last_idx = waypoints.len().saturating_sub(1);
    let lonlats: Vec<String> = waypoints
        .iter()
        .enumerate()
        .map(|(i, w)| {
            if w.direct && i < last_idx {
                format!("{:.6},{:.6},d", w.lon, w.lat)
            } else {
                format!("{:.6},{:.6}", w.lon, w.lat)
            }
        })
        .collect();
    parts.push(format!("lonlats={}", lonlats.join(";")));
    if !nogos.is_empty() {
        let ns: Vec<String> = nogos
            .iter()
            .map(|n| format!("{:.6},{:.6},{:.0}", n.lon, n.lat, n.radius_m))
            .collect();
        parts.push(format!("nogos={}", ns.join(";")));
    }
    if !nogo_polygons.is_empty() {
        let ps: Vec<String> = nogo_polygons
            .iter()
            .map(|p| {
                p.points
                    .iter()
                    .map(|c| format!("{:.6},{:.6}", c.lon, c.lat))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect();
        parts.push(format!("polygons={}", ps.join(";")));
    }
    parts.push(format!("profile={}", percent_encode(profile)));
    let mut ov_keys: Vec<&String> = profile_overrides.keys().collect();
    ov_keys.sort();
    for k in ov_keys {
        if let Some(v) = profile_overrides.get(k)
            && !v.is_empty()
        {
            parts.push(format!(
                "profile:{}={}",
                percent_encode(k),
                percent_encode(v)
            ));
        }
    }
    if alternative_idx > 0 {
        parts.push(format!("alt={alternative_idx}"));
    }
    Some(format!("{base}/#{}", parts.join("&")))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Finalizes a borrowed-key tag distance map into top-`limit` percentage shares,
/// using `track_distance.max(covered_dist)` as the consistent denominator and placing
/// uncovered distance into `"unspecified"`.
fn finish_tag_breakdown(
    mut totals: HashMap<&str, i32>,
    covered_dist: i32,
    track_distance: i32,
    limit: usize,
) -> Vec<TagDistanceShare> {
    let denom = track_distance.max(covered_dist);
    if denom <= 0 {
        return Vec::new();
    }
    let uncovered = denom.saturating_sub(covered_dist);
    if uncovered > 0 {
        let entry = totals.entry("unspecified").or_insert(0);
        *entry = entry.saturating_add(uncovered);
    }

    let mut items: Vec<(&str, i32)> = totals.into_iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    items
        .into_iter()
        .take(limit)
        .map(|(value, distance_m)| TagDistanceShare {
            value: value.to_owned(),
            distance_m,
            percent: ((f64::from(distance_m) / f64::from(denom)) * 1000.0).round() / 10.0,
        })
        .collect()
}

/// Returns `finish_tag_breakdown` unless 100% of distance is `"unspecified"`.
fn finish_optional_tag_breakdown(
    totals: HashMap<&str, i32>,
    covered_dist: i32,
    track_distance: i32,
    limit: usize,
) -> Vec<TagDistanceShare> {
    if totals.keys().all(|&k| k == "unspecified") {
        return Vec::new();
    }
    finish_tag_breakdown(totals, covered_dist, track_distance, limit)
}

struct TrackSummaryStats {
    bbox: Option<BoundingBox>,
    elevation_min_m: Option<f64>,
    elevation_max_m: Option<f64>,
    climb_count: usize,
    climbs: Vec<ClimbSummary>,
    highway_breakdown: Vec<TagDistanceShare>,
    surface_breakdown: Vec<TagDistanceShare>,
    tracktype_breakdown: Vec<TagDistanceShare>,
    smoothness_breakdown: Vec<TagDistanceShare>,
    sac_scale_breakdown: Vec<TagDistanceShare>,
}

/// Computes bounding box, elevation min/max, classified climbs, and road/surface/quality
/// breakdowns in a single pass over `track.nodes` without per-node tag heap allocations.
fn track_summary_stats(track: &OsmTrack, breakdown_limit: usize) -> TrackSummaryStats {
    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut ele_min = f64::INFINITY;
    let mut ele_max = f64::NEG_INFINITY;
    let mut highway_totals: HashMap<&str, i32> = HashMap::new();
    let mut surface_totals: HashMap<&str, i32> = HashMap::new();
    let mut tracktype_totals: HashMap<&str, i32> = HashMap::new();
    let mut smoothness_totals: HashMap<&str, i32> = HashMap::new();
    let mut sac_scale_totals: HashMap<&str, i32> = HashMap::new();
    let mut covered_dist = 0i32;
    let mut cum_dist_m = 0.0f64;
    let mut prev_coord: Option<RawCoord> = None;
    let mut elevation_profile: Vec<(f64, Option<f64>)> = Vec::with_capacity(track.nodes.len());

    for node in &track.nodes {
        if let Some(prev) = prev_coord {
            cum_dist_m += brouter_util::geo::distance(
                prev.ilon,
                prev.ilat,
                node.coord.ilon,
                node.coord.ilat,
            );
        }
        prev_coord = Some(node.coord);

        let ll = node.coord.to_lon_lat();
        min_lon = min_lon.min(ll.lon);
        min_lat = min_lat.min(ll.lat);
        max_lon = max_lon.max(ll.lon);
        max_lat = max_lat.max(ll.lat);
        let ele = if node.selev != i16::MIN {
            let e = f64::from(node.selev) / 4.0;
            ele_min = ele_min.min(e);
            ele_max = ele_max.max(e);
            Some(e)
        } else {
            None
        };
        elevation_profile.push((cum_dist_m, ele));

        let Some(msg) = &node.message else {
            continue;
        };
        if msg.linkdist <= 0 {
            continue;
        }
        covered_dist = covered_dist.saturating_add(msg.linkdist);
        let mut highway: Option<&str> = None;
        let mut surface: Option<&str> = None;
        let mut tracktype: Option<&str> = None;
        let mut smoothness: Option<&str> = None;
        let mut sac_scale: Option<&str> = None;
        if let Some(tags) = msg.way_key_values.as_deref() {
            for tok in tags.split_whitespace() {
                if highway.is_none()
                    && let Some(val) = tok.strip_prefix("highway=")
                {
                    highway = Some(val);
                } else if surface.is_none()
                    && let Some(val) = tok.strip_prefix("surface=")
                {
                    surface = Some(val);
                } else if tracktype.is_none()
                    && let Some(val) = tok.strip_prefix("tracktype=")
                {
                    tracktype = Some(val);
                } else if smoothness.is_none()
                    && let Some(val) = tok.strip_prefix("smoothness=")
                {
                    smoothness = Some(val);
                } else if sac_scale.is_none()
                    && let Some(val) = tok.strip_prefix("sac_scale=")
                {
                    sac_scale = Some(val);
                }
                if highway.is_some()
                    && surface.is_some()
                    && tracktype.is_some()
                    && smoothness.is_some()
                    && sac_scale.is_some()
                {
                    break;
                }
            }
        }
        let hw_entry = highway_totals
            .entry(highway.unwrap_or("unspecified"))
            .or_insert(0);
        *hw_entry = hw_entry.saturating_add(msg.linkdist);
        let surf_entry = surface_totals
            .entry(surface.unwrap_or("unspecified"))
            .or_insert(0);
        *surf_entry = surf_entry.saturating_add(msg.linkdist);
        let tt_entry = tracktype_totals
            .entry(tracktype.unwrap_or("unspecified"))
            .or_insert(0);
        *tt_entry = tt_entry.saturating_add(msg.linkdist);
        let sm_entry = smoothness_totals
            .entry(smoothness.unwrap_or("unspecified"))
            .or_insert(0);
        *sm_entry = sm_entry.saturating_add(msg.linkdist);
        let sac_entry = sac_scale_totals
            .entry(sac_scale.unwrap_or("unspecified"))
            .or_insert(0);
        *sac_entry = sac_entry.saturating_add(msg.linkdist);
    }

    let bbox = (!track.nodes.is_empty()).then_some(BoundingBox {
        min_lon,
        min_lat,
        max_lon,
        max_lat,
    });
    let elevation_min_m = ele_min.is_finite().then_some((ele_min * 10.0).round() / 10.0);
    let elevation_max_m = ele_max.is_finite().then_some((ele_max * 10.0).round() / 10.0);
    let detected = detect_climbs(elevation_profile);
    let climb_count = detected.len();
    let climbs = detected
        .into_iter()
        .take(MAX_CLIMBS)
        .map(|c| ClimbSummary {
            start_km: (c.start_m / 10.0).round() / 100.0,
            end_km: (c.end_m / 10.0).round() / 100.0,
            length_m: c.length_m().round() as i32,
            rise_m: c.rise_m.round() as i32,
            avg_grade_pct: (c.grade_pct() * 10.0).round() / 10.0,
            category: climb_category_label(c.category).to_owned(),
        })
        .collect();
    let highway_breakdown =
        finish_tag_breakdown(highway_totals, covered_dist, track.distance, breakdown_limit);
    let surface_breakdown =
        finish_tag_breakdown(surface_totals, covered_dist, track.distance, breakdown_limit);
    let tracktype_breakdown = finish_optional_tag_breakdown(
        tracktype_totals,
        covered_dist,
        track.distance,
        breakdown_limit,
    );
    let smoothness_breakdown = finish_optional_tag_breakdown(
        smoothness_totals,
        covered_dist,
        track.distance,
        breakdown_limit,
    );
    let sac_scale_breakdown = finish_optional_tag_breakdown(
        sac_scale_totals,
        covered_dist,
        track.distance,
        breakdown_limit,
    );

    TrackSummaryStats {
        bbox,
        elevation_min_m,
        elevation_max_m,
        climb_count,
        climbs,
        highway_breakdown,
        surface_breakdown,
        tracktype_breakdown,
        smoothness_breakdown,
        sac_scale_breakdown,
    }
}

/// Computes the WGS84 bounding box over a track in one pass.
pub fn track_bbox(track: &OsmTrack) -> Option<BoundingBox> {
    if track.nodes.is_empty() {
        return None;
    }
    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;

    for node in &track.nodes {
        let ll = node.coord.to_lon_lat();
        min_lon = min_lon.min(ll.lon);
        min_lat = min_lat.min(ll.lat);
        max_lon = max_lon.max(ll.lon);
        max_lat = max_lat.max(ll.lat);
    }

    Some(BoundingBox {
        min_lon,
        min_lat,
        max_lon,
        max_lat,
    })
}

/// Converts integer distance in meters to kilometers rounded to 2 decimal places.
pub fn round_distance_km(distance_m: i32) -> f64 {
    (f64::from(distance_m) / 10.0).round() / 100.0
}

/// Converts a computed `RouteOutput` into a concise, structured `RouteSummaryResponse`,
/// moving `output.formatted` without cloning when its format matches a requested payload.
#[allow(clippy::too_many_arguments)]
pub fn summarize_route(
    output: RouteOutput,
    profile: &str,
    alternative_idx: u8,
    waypoints: &[Coordinate],
    nogos: &[NogoCircleInput],
    nogo_polygons: &[NogoShapeInput],
    profile_overrides: &HashMap<String, String>,
    has_heading: bool,
    has_polylines: bool,
    max_turns: usize,
    include_gpx: bool,
    include_geojson: bool,
    ui_base_url: Option<&str>,
) -> Result<RouteSummaryResponse, String> {
    let RouteOutput {
        track,
        formatted,
        mime_type,
        ..
    } = output;
    let track = track.ok_or_else(|| "routing engine returned no track".to_owned())?;

    let TrackSummaryStats {
        bbox,
        elevation_min_m,
        elevation_max_m,
        climb_count,
        climbs,
        highway_breakdown,
        surface_breakdown,
        tracktype_breakdown,
        smoothness_breakdown,
        sac_scale_breakdown,
    } = track_summary_stats(&track, 8);

    let n = if waypoints.len() >= 2 { usize::MAX } else { 1 };
    let max_waypoint_snap_m = track
        .matched_waypoints
        .iter()
        .take(n)
        .filter_map(|m| {
            let s = m.crosspoint?;
            Some(brouter_util::geo::distance(
                m.waypoint.ilon,
                m.waypoint.ilat,
                s.ilon,
                s.ilat,
            ))
        })
        .reduce(f64::max)
        .map(|d| (d * 10.0).round() / 10.0);

    let mut turns = Vec::new();
    let total_turns = track.voice_hints.as_ref().map_or(0, |vh| vh.list.len());
    if max_turns > 0
        && let Some(vh_list) = &track.voice_hints
    {
        turns.reserve(max_turns.min(vh_list.list.len()));
        for vh in vh_list.list.iter().take(max_turns) {
            let pos = vh.coord.to_lon_lat();
            turns.push(TurnInstruction {
                instruction: vh.cmd.human_label(vh.roundabout_exit),
                distance_m: vh.distance_to_next.round() as i32,
                angle_deg: vh.angle.round() as i32,
                lon: Some(pos.lon),
                lat: Some(pos.lat),
            });
        }
    }

    let mut preformatted = (!formatted.is_empty()).then_some(formatted);
    let gpx = if include_gpx {
        let reused = if mime_type == OutputFormat::Gpx.mime_type(false) {
            preformatted.take()
        } else {
            None
        };
        Some(reused.unwrap_or_else(|| format_track(&track, OutputFormat::Gpx)))
    } else {
        None
    };
    let geojson = if include_geojson {
        let reused = if mime_type == OutputFormat::GeoJson.mime_type(false) {
            preformatted.take()
        } else {
            None
        };
        Some(reused.unwrap_or_else(|| format_track(&track, OutputFormat::GeoJson)))
    } else {
        None
    };

    // For roundtrips where only 1 input start waypoint was provided, reconstruct the loop
    // waypoints from `track.matched_waypoints` so the UI permalink reopens the actual loop.
    let ui_permalink = if ui_base_url.is_some() {
        let reconstructed_wpts: Vec<Coordinate>;
        let permalink_wpts: &[Coordinate] = if waypoints.len() >= 2 {
            waypoints
        } else if track.matched_waypoints.len() >= 2 {
            reconstructed_wpts = track
                .matched_waypoints
                .iter()
                .map(|m| {
                    let ll = m.waypoint.to_lon_lat();
                    Coordinate {
                        lon: ll.lon,
                        lat: ll.lat,
                        name: Some(m.name.clone()),
                        direct: false,
                    }
                })
                .collect();
            &reconstructed_wpts
        } else {
            waypoints
        };

        build_ui_permalink(
            ui_base_url,
            permalink_wpts,
            nogos,
            nogo_polygons,
            profile,
            profile_overrides,
            alternative_idx,
            has_heading,
            has_polylines,
            bbox.as_ref(),
        )
    } else {
        None
    };

    Ok(RouteSummaryResponse {
        profile: profile.to_owned(),
        alternative_idx,
        distance_m: track.distance,
        distance_km: round_distance_km(track.distance),
        filtered_ascend_m: track.ascend,
        plain_ascend_m: track.plain_ascend,
        total_time_s: track.total_seconds(),
        total_energy_j: track.energy,
        cost: track.cost,
        track_point_count: track.nodes.len(),
        elevation_min_m,
        elevation_max_m,
        bbox,
        climb_count,
        climbs,
        highway_breakdown,
        surface_breakdown,
        tracktype_breakdown,
        smoothness_breakdown,
        sac_scale_breakdown,
        max_waypoint_snap_m,
        total_turns,
        turns,
        ui_permalink,
        gpx,
        geojson,
    })
}

/// Converts a `Coordinate` into a `brouter_core::WaypointInput`.
pub fn to_waypoint_input(coord: &Coordinate, default_name: String) -> brouter_core::WaypointInput {
    let mut wp = brouter_core::WaypointInput::from_coord(
        coord.name.clone().unwrap_or(default_name),
        RawCoord::from_lon_lat(coord.lon, coord.lat),
    );
    wp.is_direct = coord.direct;
    wp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_and_nogo_validation() {
        let ok = Coordinate {
            lon: 8.68,
            lat: 50.11,
            name: None,
            direct: false,
        };
        assert!(ok.validate("start").is_ok());

        let bad_lon = Coordinate {
            lon: 181.0,
            lat: 50.0,
            name: None,
            direct: false,
        };
        assert!(bad_lon.validate("start").is_err());

        let bad_nogo = NogoCircleInput {
            lon: 8.68,
            lat: 50.11,
            radius_m: 0.5,
            weight: None,
        };
        assert!(bad_nogo.validate().is_err());

        let bad_weight = NogoCircleInput {
            lon: 8.68,
            lat: 50.11,
            radius_m: 100.0,
            weight: Some(-1.0),
        };
        assert!(bad_weight.validate().is_err());
    }

    #[test]
    fn ui_permalink_encodes_and_omits_unrepresentable_routes() {
        let wpts = vec![
            Coordinate {
                lon: 8.6821,
                lat: 50.1109,
                name: None,
                direct: false,
            },
            Coordinate {
                lon: 8.2473,
                lat: 50.0782,
                name: None,
                direct: false,
            },
        ];
        let nogos = vec![NogoCircleInput {
            lon: 8.5,
            lat: 50.1,
            radius_m: 200.0,
            weight: None,
        }];
        let bbox = BoundingBox {
            min_lon: 8.2473,
            min_lat: 50.0782,
            max_lon: 8.6821,
            max_lat: 50.1109,
        };
        let mut overrides = HashMap::new();
        overrides.insert("avoid_unsafe".to_owned(), "1".to_owned());
        let polys = vec![NogoShapeInput {
            points: vec![
                Coordinate { lon: 8.4, lat: 50.0, name: None, direct: false },
                Coordinate { lon: 8.45, lat: 50.0, name: None, direct: false },
                Coordinate { lon: 8.45, lat: 50.05, name: None, direct: false },
            ],
            weight: None,
        }];
        let url = build_ui_permalink(
            Some("http://127.0.0.1:17777/"),
            &wpts,
            &nogos,
            &polys,
            "fastbike-verylowtraffic",
            &overrides,
            2,
            false,
            false,
            Some(&bbox),
        )
        .expect("permalink generated");
        assert!(url.starts_with("http://127.0.0.1:17777/#map="));
        assert!(url.contains("lonlats=8.682100,50.110900;8.247300,50.078200"));
        assert!(url.contains("nogos=8.500000,50.100000,200"));
        assert!(url.contains("polygons=8.400000,50.000000,8.450000,50.000000,8.450000,50.050000"));
        assert!(url.contains("profile=fastbike-verylowtraffic"));
        assert!(url.contains("profile:avoid_unsafe=1"));
        assert!(url.contains("alt=2"));

        // Single waypoint or unrepresentable heading/polylines omit permalink
        let empty_ov = HashMap::new();
        assert!(
            build_ui_permalink(
                Some("http://127.0.0.1:17777"),
                &wpts[..1],
                &[],
                &[],
                "trekking",
                &empty_ov,
                0,
                false,
                false,
                None,
            )
            .is_none()
        );
        assert!(
            build_ui_permalink(
                Some("http://127.0.0.1:17777"),
                &wpts,
                &[],
                &[],
                "trekking",
                &empty_ov,
                0,
                true,
                false,
                None,
            )
            .is_none()
        );
        assert!(
            build_ui_permalink(
                Some("http://127.0.0.1:17777"),
                &wpts,
                &[],
                &[],
                "trekking",
                &empty_ov,
                0,
                false,
                true,
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn export_filename_validation_blocks_traversal() {
        assert!(validate_export_filename("frankfurt-mainz_01.gpx").is_ok());
        assert!(validate_export_filename("../escape.gpx").is_err());
        assert!(validate_export_filename("sub/dir.gpx").is_err());
        assert!(validate_export_filename(".hidden.gpx").is_err());
        assert!(validate_export_filename("route.txt").is_err());
        assert!(validate_export_filename("a..b.gpx").is_err());
        assert!(validate_export_filename("bad name.gpx").is_err());
    }

    #[test]
    fn flattened_route_request_schemas_preserve_flat_wire_format() {
        let plan_schema = serde_json::to_value(schemars::schema_for!(PlanRouteRequest)).unwrap();
        let plan_props = plan_schema["properties"].as_object().unwrap();
        assert!(!plan_props.contains_key("route"));
        for key in [
            "waypoints",
            "profile",
            "alternative_idx",
            "nogos",
            "nogo_polylines",
            "nogo_polygons",
            "profile_overrides",
            "turn_instruction_mode",
            "heading_deg",
            "max_turns",
            "include_gpx",
            "include_geojson",
        ] {
            assert!(plan_props.contains_key(key), "PlanRouteRequest schema missing `{key}`");
        }

        let export_schema =
            serde_json::to_value(schemars::schema_for!(ExportRouteGpxRequest)).unwrap();
        let export_props = export_schema["properties"].as_object().unwrap();
        assert!(!export_props.contains_key("route"));
        for key in [
            "waypoints",
            "filename",
            "overwrite",
            "profile",
            "alternative_idx",
            "nogos",
            "nogo_polylines",
            "nogo_polygons",
            "profile_overrides",
            "turn_instruction_mode",
            "heading_deg",
            "track_name",
        ] {
            assert!(
                export_props.contains_key(key),
                "ExportRouteGpxRequest schema missing `{key}`"
            );
        }
    }

    #[test]
    fn summarize_route_format_matrix_and_zero_clone_reuse() {
        use brouter_core::{MessageData, PathElement};

        let mut track = OsmTrack::new("matrix");
        let msg1 = MessageData {
            linkdist: 60,
            way_key_values: Some("highway=cycleway surface=asphalt".into()),
            ..Default::default()
        };
        track.nodes.push(PathElement::new(
            RawCoord::from_lon_lat(8.68, 50.11),
            400,
            100,
            Some(msg1),
        ));
        let msg2 = MessageData {
            linkdist: 40,
            way_key_values: Some("highway=track surface=gravel".into()),
            ..Default::default()
        };
        track.nodes.push(PathElement::new(
            RawCoord::from_lon_lat(8.69, 50.12),
            440,
            200,
            Some(msg2),
        ));
        track.distance = 100;

        let wpts = vec![
            Coordinate { lon: 8.68, lat: 50.11, name: None, direct: false },
            Coordinate { lon: 8.69, lat: 50.12, name: None, direct: false },
        ];
        let overrides = HashMap::new();

        // (false, false) with skip_format (empty formatted) -> neither payload produced
        let s = summarize_route(
            RouteOutput {
                track: Some(track.clone()),
                formatted: String::new(),
                mime_type: OutputFormat::GeoJson.mime_type(false),
                file_name: "r.geojson".into(),
            },
            "trekking",
            0,
            &wpts,
            &[],
            &[],
            &overrides,
            false,
            false,
            10,
            false,
            false,
            None,
        )
        .unwrap();
        assert!(s.gpx.is_none());
        assert!(s.geojson.is_none());

        // (true, false) with preformatted GPX -> reuses moved GPX buffer verbatim
        let sentinel_gpx = "<?xml version=\"1.0\"?><gpx><!--reused--></gpx>".to_owned();
        let s = summarize_route(
            RouteOutput {
                track: Some(track.clone()),
                formatted: sentinel_gpx.clone(),
                mime_type: OutputFormat::Gpx.mime_type(false),
                file_name: "r.gpx".into(),
            },
            "trekking",
            0,
            &wpts,
            &[],
            &[],
            &overrides,
            false,
            false,
            10,
            true,
            false,
            None,
        )
        .unwrap();
        assert_eq!(s.gpx.as_deref(), Some(sentinel_gpx.as_str()));
        assert!(s.geojson.is_none());

        // (false, true) with preformatted GeoJSON -> reuses moved GeoJSON buffer verbatim
        let sentinel_gj = "{\"type\":\"FeatureCollection\",\"features\":[]}".to_owned();
        let s = summarize_route(
            RouteOutput {
                track: Some(track.clone()),
                formatted: sentinel_gj.clone(),
                mime_type: OutputFormat::GeoJson.mime_type(false),
                file_name: "r.geojson".into(),
            },
            "trekking",
            0,
            &wpts,
            &[],
            &[],
            &overrides,
            false,
            false,
            10,
            false,
            true,
            None,
        )
        .unwrap();
        assert!(s.gpx.is_none());
        assert_eq!(s.geojson.as_deref(), Some(sentinel_gj.as_str()));

        // (true, true) with empty formatted (skip_format=true) -> formats both cleanly
        let s = summarize_route(
            RouteOutput {
                track: Some(track),
                formatted: String::new(),
                mime_type: OutputFormat::GeoJson.mime_type(false),
                file_name: "r.geojson".into(),
            },
            "trekking",
            0,
            &wpts,
            &[],
            &[],
            &overrides,
            false,
            false,
            10,
            true,
            true,
            None,
        )
        .unwrap();
        assert!(s.gpx.as_deref().is_some_and(|g| g.contains("<gpx")));
        let parsed: serde_json::Value =
            serde_json::from_str(s.geojson.as_deref().unwrap()).unwrap();
        assert_eq!(parsed["type"], "FeatureCollection");
    }

    #[test]
    fn track_summary_stats_single_pass_edge_cases() {
        use brouter_core::{MessageData, PathElement};

        // 1. Empty nodes with positive distance -> None bbox/ele, 100% unspecified breakdown
        let mut empty_track = OsmTrack::new("empty");
        empty_track.distance = 250;
        let TrackSummaryStats {
            bbox,
            elevation_min_m: emin,
            elevation_max_m: emax,
            climb_count,
            climbs,
            highway_breakdown: hw,
            surface_breakdown: surf,
            tracktype_breakdown: tt,
            smoothness_breakdown: sm,
            sac_scale_breakdown: sac,
        } = track_summary_stats(&empty_track, 8);
        assert!(bbox.is_none());
        assert!(emin.is_none());
        assert!(emax.is_none());
        assert_eq!(climb_count, 0);
        assert!(climbs.is_empty());
        assert!(tt.is_empty());
        assert!(sm.is_empty());
        assert!(sac.is_empty());
        assert_eq!(hw.len(), 1);
        assert_eq!(hw[0].value, "unspecified");
        assert_eq!(hw[0].distance_m, 250);
        assert_eq!(hw[0].percent, 100.0);
        assert_eq!(surf[0].value, "unspecified");

        // 2. Mixed messages: missing message contributes to bbox/ele; repeated tag first-wins;
        //    empty tag value yields ""; explicit "unspecified" merges with uncovered; tie sort asc.
        let mut track = OsmTrack::new("mixed");
        // Node without message still expands bbox & min elevation (100.25m -> 100.3m)
        track.nodes.push(PathElement::new(
            RawCoord::from_lon_lat(8.50, 50.00),
            401,
            0,
            None,
        ));
        // Sentinel elevation node with linkdist=0 still expands bbox
        let zero_msg = MessageData::default();
        track.nodes.push(PathElement::new(
            RawCoord::from_lon_lat(8.90, 50.50),
            i16::MIN,
            0,
            Some(zero_msg),
        ));
        // Repeated highway tags -> first ("track") wins; explicit surface=unspecified
        let m1 = MessageData {
            linkdist: 100,
            way_key_values: Some("highway=track highway=path surface=unspecified".into()),
            ..Default::default()
        };
        track.nodes.push(PathElement::new(
            RawCoord::from_lon_lat(8.60, 50.10),
            801, // 200.25m -> 200.3m
            100,
            Some(m1),
        ));
        // Tie distance (100m) with "cycleway" (< "track" lexicographically), empty "surface="
        let m2 = MessageData {
            linkdist: 100,
            way_key_values: Some("highway=cycleway surface=".into()),
            ..Default::default()
        };
        track.nodes.push(PathElement::new(
            RawCoord::from_lon_lat(8.70, 50.20),
            600,
            200,
            Some(m2),
        ));
        track.distance = 250; // 50m uncovered -> merges into "unspecified"

        let TrackSummaryStats {
            bbox,
            elevation_min_m: emin,
            elevation_max_m: emax,
            climb_count,
            climbs,
            highway_breakdown: hw,
            surface_breakdown: surf,
            tracktype_breakdown: tt,
            smoothness_breakdown: sm,
            sac_scale_breakdown: sac,
        } = track_summary_stats(&track, 8);
        assert_eq!(climb_count, 0);
        assert!(climbs.is_empty());
        assert!(tt.is_empty());
        assert!(sm.is_empty());
        assert!(sac.is_empty());
        let bb = bbox.unwrap();
        assert!((bb.min_lon - 8.50).abs() < 1e-5);
        assert!((bb.max_lon - 8.90).abs() < 1e-5);
        assert!((bb.min_lat - 50.00).abs() < 1e-5);
        assert!((bb.max_lat - 50.50).abs() < 1e-5);
        assert_eq!(emin, Some(100.3));
        assert_eq!(emax, Some(200.3));

        // Highway: cycleway (100), track (100), unspecified (50) — tie sorted alphabetically
        assert_eq!(hw.len(), 3);
        assert_eq!(hw[0].value, "cycleway");
        assert_eq!(hw[0].distance_m, 100);
        assert_eq!(hw[1].value, "track");
        assert_eq!(hw[1].distance_m, 100);
        assert_eq!(hw[2].value, "unspecified");
        assert_eq!(hw[2].distance_m, 50);

        // Surface: unspecified (100 explicit + 50 uncovered = 150), "" (100)
        assert_eq!(surf.len(), 2);
        assert_eq!(surf[0].value, "unspecified");
        assert_eq!(surf[0].distance_m, 150);
        assert_eq!(surf[1].value, "");
        assert_eq!(surf[1].distance_m, 100);
    }

    #[test]
    fn lazy_indexed_field_validation_formats_expected_paths() {
        let bad = Coordinate {
            lon: 200.0,
            lat: 50.0,
            name: None,
            direct: false,
        };
        let err = bad.validate(IndexedField("waypoints", 3)).unwrap_err();
        assert!(err.contains("waypoints[3]"), "got: {err}");

        let shape = NogoShapeInput {
            points: vec![
                Coordinate { lon: 8.6, lat: 50.1, name: None, direct: false },
                bad,
                Coordinate { lon: 8.7, lat: 50.2, name: None, direct: false },
            ],
            weight: None,
        };
        let err = shape
            .validate(true, IndexedField("nogo_polygons", 1))
            .unwrap_err();
        assert!(err.contains("nogo_polygons[1].points[1]"), "got: {err}");
    }

    #[test]
    fn summarize_route_reports_climbs_quality_breakdowns_and_max_snap() {
        use brouter_core::{MessageData, PathElement};
        use brouter_mapaccess::MatchedWaypoint;

        let mut track = OsmTrack::new("climby");
        // Build a ~2.5 km steady climb rising 200 m (Cat 3: score = 200 * 100 = 20_000 > 16_000)
        // Lat step of 0.0045 deg ≈ 500 m north per sample.
        let steps = [
            (0.0000, 100.0, "highway=track surface=gravel tracktype=grade2 smoothness=intermediate sac_scale=hiking"),
            (0.0045, 140.0, "highway=track surface=gravel tracktype=grade2 smoothness=intermediate sac_scale=hiking"),
            (0.0090, 180.0, "highway=track surface=gravel tracktype=grade3 smoothness=bad"),
            (0.0135, 220.0, "highway=track surface=gravel tracktype=grade3"),
            (0.0180, 260.0, "highway=track surface=gravel"),
            (0.0225, 300.0, "highway=track surface=gravel"),
        ];
        for (i, (dlat, ele_m, tags)) in steps.into_iter().enumerate() {
            let msg = (i > 0).then(|| MessageData {
                linkdist: 500,
                way_key_values: Some(tags.into()),
                ..Default::default()
            });
            track.nodes.push(PathElement::new(
                RawCoord::from_lon_lat(8.70, 50.00 + dlat),
                (ele_m * 4.0) as i16,
                i as i32 * 100,
                msg,
            ));
        }
        track.distance = 2500;

        let input_start = Coordinate {
            lon: 8.70,
            lat: 50.00,
            name: Some("Start".into()),
            direct: false,
        };
        let input_end = Coordinate {
            lon: 8.70,
            lat: 50.0225,
            name: Some("End".into()),
            direct: false,
        };
        let mut mwp_start = MatchedWaypoint::new("Start", RawCoord::from_lon_lat(8.70, 50.00));
        mwp_start.crosspoint = Some(RawCoord::from_lon_lat(8.70, 50.00));
        let mut mwp_end = MatchedWaypoint::new("End", RawCoord::from_lon_lat(8.70, 50.0225));
        // Shift snapped end ~111 m north (0.001 deg)
        mwp_end.crosspoint = Some(RawCoord::from_lon_lat(8.70, 50.0235));
        track.matched_waypoints = vec![mwp_start, mwp_end];

        let summary = summarize_route(
            RouteOutput {
                track: Some(track),
                formatted: String::new(),
                mime_type: OutputFormat::Gpx.mime_type(false),
                file_name: "climby.gpx".into(),
            },
            "gravel",
            0,
            &[input_start, input_end],
            &[],
            &[],
            &HashMap::new(),
            false,
            false,
            10,
            false,
            false,
            None,
        )
        .unwrap();

        assert_eq!(summary.climb_count, 1);
        assert_eq!(summary.climbs.len(), 1);
        let climb = &summary.climbs[0];
        assert_eq!(climb.category, "Cat 3");
        assert_eq!(climb.rise_m, 200);
        assert!(climb.length_m > 2400 && climb.length_m < 2600);
        assert!(climb.avg_grade_pct > 7.5 && climb.avg_grade_pct < 8.5);
        assert_eq!(climb.start_km, 0.0);
        assert!(climb.end_km > 2.4 && climb.end_km < 2.6);

        assert!(!summary.tracktype_breakdown.is_empty());
        assert!(!summary.smoothness_breakdown.is_empty());
        assert!(!summary.sac_scale_breakdown.is_empty());
        assert_eq!(summary.sac_scale_breakdown[0].value, "unspecified");
        assert_eq!(summary.sac_scale_breakdown[1].value, "hiking");

        let snap = summary.max_waypoint_snap_m.expect("max_waypoint_snap_m");
        assert!((snap - 111.2).abs() < 2.0, "expected ~111.2 m snap, got {snap}");

        // Verify optional fields serialize cleanly when populated, and are omitted when empty
        let json = serde_json::to_value(&summary).unwrap();
        assert!(json.get("climbs").is_some());
        assert!(json.get("tracktype_breakdown").is_some());
        assert!(json.get("smoothness_breakdown").is_some());
        assert!(json.get("sac_scale_breakdown").is_some());
        assert!(json.get("max_waypoint_snap_m").is_some());

        let flat_summary = summarize_route(
            RouteOutput {
                track: Some(OsmTrack::new("flat")),
                formatted: String::new(),
                mime_type: OutputFormat::Gpx.mime_type(false),
                file_name: "flat.gpx".into(),
            },
            "trekking",
            0,
            &[],
            &[],
            &[],
            &HashMap::new(),
            false,
            false,
            0,
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(flat_summary.climb_count, 0);
        let flat_json = serde_json::to_value(&flat_summary).unwrap();
        assert_eq!(flat_json["climb_count"], 0);
        assert!(flat_json.get("climbs").is_none());
        assert!(flat_json.get("tracktype_breakdown").is_none());
        assert!(flat_json.get("smoothness_breakdown").is_none());
        assert!(flat_json.get("sac_scale_breakdown").is_none());
        assert!(flat_json.get("max_waypoint_snap_m").is_none());
    }

    #[test]
    fn max_waypoint_snap_m_ignores_dropped_via_waypoints() {
        use brouter_mapaccess::MatchedWaypoint;

        // 3 input waypoints where the middle via point (~300 m away) was dropped by a hard no-go,
        // leaving only start and end in track.matched_waypoints.
        let wp_start = Coordinate {
            lon: 8.7200,
            lat: 50.0000,
            name: Some("Start".into()),
            direct: false,
        };
        let wp_via_dropped = Coordinate {
            lon: 8.7200,
            lat: 50.0027,
            name: Some("DroppedVia".into()),
            direct: false,
        };
        let wp_end = Coordinate {
            lon: 8.7200,
            lat: 50.0054,
            name: Some("End".into()),
            direct: false,
        };

        let mut m_start = MatchedWaypoint::new("Start", RawCoord::from_lon_lat(8.7200, 50.0000));
        m_start.crosspoint = Some(RawCoord::from_lon_lat(8.7200, 50.0000));
        let mut m_end = MatchedWaypoint::new("End", RawCoord::from_lon_lat(8.7200, 50.0054));
        // End snapped only ~0.9 m away (0.000008 deg lat)
        m_end.crosspoint = Some(RawCoord::from_lon_lat(8.7200, 50.005408));

        let mut track = OsmTrack::new("dropped_via");
        track.matched_waypoints = vec![m_start, m_end];

        let summary = summarize_route(
            RouteOutput {
                track: Some(track),
                formatted: String::new(),
                mime_type: OutputFormat::Gpx.mime_type(false),
                file_name: "dropped_via.gpx".into(),
            },
            "trekking",
            0,
            &[wp_start, wp_via_dropped, wp_end],
            &[],
            &[],
            &HashMap::new(),
            false,
            false,
            0,
            false,
            false,
            None,
        )
        .unwrap();

        let snap = summary.max_waypoint_snap_m.expect("max_waypoint_snap_m");
        assert!(
            snap < 2.0,
            "expected ~0.9 m snap distance unaffected by dropped via, got {snap}"
        );
    }
}

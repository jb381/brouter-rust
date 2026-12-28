//! Serializable HTTP / IPC protocol types, provenance metadata, and DoS limits.

use serde::{Deserialize, Serialize};

use crate::coverage::PoiCoverage;
use crate::model::{OsmPoi, PoiCategory};

/// Default per-query result cap (matches Postpass/Overpass `POI_QUERY_LIMIT`).
pub const DEFAULT_POI_QUERY_LIMIT: usize = 300;

/// Strict DoS / resource guard limits enforced by the POI query engine and HTTP server.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoiQueryLimits {
    pub max_viewport_deg_sq: f64,
    pub min_corridor_radius_m: u32,
    pub max_corridor_radius_m: u32,
    pub max_route_vertices: usize,
    pub max_route_length_m: f64,
    pub max_required_tiles: usize,
    pub max_required_cells: usize,
    pub max_results: usize,
    pub max_candidate_records: usize,
    /// Aggregate record/segment comparisons, including projections in dense cells.
    pub max_projection_segments: usize,
}

impl Default for PoiQueryLimits {
    fn default() -> Self {
        Self {
            max_viewport_deg_sq: 0.85,
            min_corridor_radius_m: 100,
            max_corridor_radius_m: 5_000,
            max_route_vertices: 16_384,
            max_route_length_m: 1_500_000.0,
            max_required_tiles: 64,
            max_required_cells: 16_384,
            max_results: DEFAULT_POI_QUERY_LIMIT,
            max_candidate_records: 250_000,
            max_projection_segments: 16_000_000,
        }
    }
}

/// Response returned by `GET /api/pois/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoiStatusResponse {
    pub enabled: bool,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    pub schema: u32,
    pub schema_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_timestamp: Option<u64>,
    pub tile_count: usize,
    pub present_tile_count: usize,
    pub empty_tile_count: usize,
    pub total_records: u64,
    pub categories: Vec<PoiCategory>,
}

/// Geographic scope for `POST /api/pois/query`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PoiQueryScope {
    /// Viewport bounding box `[west, south, east, north]` with optional route samples for projection.
    Bbox {
        bounds: [f64; 4],
        /// Optional route polyline `[lon, lat, cum_dist_m]` for computing on-route/off-route distances.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route_points: Option<Vec<[f64; 3]>>,
    },
    /// Corridor along route vertices `[lon, lat, cum_dist_m]` within `radius_m` meters.
    Corridor {
        points: Vec<[f64; 3]>,
        radius_m: u32,
    },
}

/// Request body for `POST /api/pois/query`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoiQueryRequest {
    pub scope: PoiQueryScope,
    pub categories: Vec<PoiCategory>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Provenance indicating which backend(s) produced a POI search result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoiResultSource {
    LocalIndex,
    Hybrid,
    LiveOsm,
}

/// Response body for `POST /api/pois/query`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoiQueryResponse {
    pub source: PoiResultSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_timestamp: Option<u64>,
    pub coverage: PoiCoverage,
    pub required_cells: u32,
    pub covered_cells: u32,
    pub tiles_read: usize,
    pub truncated: bool,
    pub pois: Vec<OsmPoi>,
}

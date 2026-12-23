//! Shared OSM POI domain model, canonical tag classification, conservative spatial coverage
//! masks, `.bpoi` v1 binary tile codec, and storage-independent hybrid query engine.
//!
//! Designed to be 100% pure Rust (`unsafe_code = "forbid"`) and `wasm32-unknown-unknown`
//! compatible so `brouter-map-creator`, `brouter-server`, `brouter-mcp`, and `brouter-ui`
//! share one authoritative source of truth.

pub mod classification;
#[cfg(feature = "codec")]
pub mod codec;
pub mod coverage;
pub mod error;
pub mod geometry;
pub mod model;
pub mod protocol;
pub mod query;
pub mod source;

pub use classification::{
    CLASSIFICATION_SCHEMA_VERSION, TagLookup, classification_schema_fingerprint, classify_tags,
    extract_poi_detail_and_flags, extract_poi_record, materialize_osm_poi, needs_potable_tag,
    sanitize_http_url, sanitize_strict_http_url, schema_fingerprint_hex, tags_for,
};
#[cfg(feature = "codec")]
pub use codec::{
    BPOI_FLAG_ZLIB, BPOI_HEADER_LEN, BPOI_MAGIC, BPOI_RECORD_WIDTH, BpoiHeader, BpoiTile,
    BpoiTileInput, MAX_DECODED_TILE_BYTES, MAX_STORED_TILE_BYTES, compute_bpoi_crc32,
    decode_bpoi_tile, encode_bpoi_tile, verify_bpoi_container,
};
pub use coverage::{
    BPOI_FORMAT_VERSION, CoverageEvaluation, CoveragePolygon, CurrentReleasePointer, PoiCoverage,
    PoiManifest, PoiManifestTile, PoiSourceExtractMeta, PolygonRing, TileState,
    classify_coverage_counts, coverage_masks_for_bbox, evaluate_coverage, parse_poly_str,
    rasterize_polygons_to_masks,
};
pub use error::{PoiError, Result};
pub use geometry::{
    CELL_SIZE_MICRO, COVERAGE_MASK_BYTES, CorridorCellPlan, CoverageMask, MICRO_DEG_PER_DEG,
    RouteProjection, TILE_CELL_COUNT, TILE_GRID_DIM, TileCoord, haversine_m, mark_bbox_cells,
    plan_corridor_cells, project_onto_route, project_onto_route_segments, required_cells_for_bbox,
    route_bounds_padded, route_length_m, simplify_route_for_corridor,
};
pub use model::{
    MapBounds, OsmElementType, OsmId, OsmPoi, POI_FLAG_FREE, POI_FLAG_PUMP, POI_FLAG_REPAIR,
    PoiCategory, PoiRecord, RouteSample,
};
pub use protocol::{
    DEFAULT_POI_QUERY_LIMIT, PoiQueryLimits, PoiQueryRequest, PoiQueryResponse, PoiQueryScope,
    PoiResultSource, PoiStatusResponse,
};
#[cfg(feature = "codec")]
pub use query::execute_poi_query;
pub use query::{merge_hybrid_pois, rank_corridor_pois, sort_osm_pois};
#[cfg(feature = "codec")]
pub use source::{MemoryPoiSource, PoiSource};
pub use source::PoiManifestSnapshot;

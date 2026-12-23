//! Two-pass OSM `.pbf` POI extractor, multipolygon ring/interior-point solver, and immutable
//! `.bpoi` release publisher.

pub mod extract;
pub mod merge;
pub mod polygon;

pub use extract::{ExtractedPoiShard, PoiBuildStats, PoiExtractConfig, extract_pois_from_pbf};
pub use merge::{PoiReleaseResult, ReleasePublishConfig, build_poi_release};
pub use polygon::{polygon_interior_point, polyline_midpoint, stitch_way_rings};

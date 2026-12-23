//! OSM `.pbf` + DEM (`.bef` / `.hgt`) to BRouter `.rd5` segment compiler.

pub mod dp_filter;
pub mod elevation;
pub mod error;
pub mod pbf;
pub mod pipeline;
pub mod pois;

pub use dp_filter::{DpPoint, dp_filter};
pub use elevation::{ElevationProvider, ElevationRaster};
pub use error::{MapCreatorError, Result};
pub use pbf::{ParsedRelation, PbfHeaderMeta, PbfVisitor, parse_pbf_file, parse_pbf_reader};
pub use pipeline::{BuildStats, MapCreatorConfig, build_segments};
pub use pois::{
    ExtractedPoiShard, PoiBuildStats, PoiExtractConfig, PoiReleaseResult, ReleasePublishConfig,
    build_poi_release, extract_pois_from_pbf,
};

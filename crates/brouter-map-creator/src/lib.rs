//! OSM `.pbf` + DEM (`.bef` / `.hgt`) to BRouter `.rd5` segment compiler.

pub mod dp_filter;
pub mod elevation;
pub mod error;
pub mod pbf;
pub mod pipeline;

pub use dp_filter::{DpPoint, dp_filter, dp_filter_with_stack};
pub use elevation::{ElevationProvider, ElevationRaster};
pub use error::{MapCreatorError, Result};
pub use pbf::{ParsedRelation, PbfVisitor, parse_pbf_file, parse_pbf_reader};
pub use pipeline::{BuildStats, MapCreatorConfig, StageTimings, build_segments};

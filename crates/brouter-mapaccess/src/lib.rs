//! `.rd5` segment container reader, arena-backed routing graph cache,
//! waypoint snapping, geometry decoding, turn restrictions, and `.df5` delta tools.

pub mod error;
pub mod geometry;
pub mod graph;
#[cfg(not(target_arch = "wasm32"))]
pub mod io_context;
pub mod osm_file;
pub mod physical_file;
pub mod rd5_diff;
pub mod source;
pub mod turn_restriction;
pub mod waypoint;

pub use brouter_codec::DecodedTile;
pub use error::{MapAccessError, Result};
pub use geometry::{TransferNode, decode_geometry};
pub use graph::{GraphArena, GraphMemoryStats, LinkId, NodeId, NodesCache, OsmLink, OsmNode};
pub use osm_file::OsmFile;
pub use physical_file::PhysicalFile;
#[cfg(not(target_arch = "wasm32"))]
pub use source::{FileSegmentReader, FileSegmentSource, TileCacheStats};
pub use source::{
    MemorySegmentSource, SegmentBounds, SegmentReader, SegmentSource,
    parse_canonical_segment_name, parse_segment_name, segment_base_name,
};
pub use turn_restriction::{TurnRestriction, is_turn_forbidden};
pub use waypoint::{
    MatchedWaypoint, NodePairSet, WaypointCandidate, WaypointMatcherImpl, WaypointType,
};

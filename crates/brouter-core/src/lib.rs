//! Core BRouter routing engine: 2-pass guided A\*, standard & kinematic cost models,
//! nogo circles/polylines/polygons, voice hints, and GPX/GeoJSON/KML/CSV formatters.

pub mod cache;
pub mod climbs;
pub mod config;
pub mod engine;
pub mod error;
pub mod format;
mod misplaced;
pub mod model;
pub mod nogo;
mod open_queue;
pub mod track;
pub mod voice_hints;

pub use config::{
    EngineMode, OutputFormat, Poi, RoutingConfig, RoutingRequest, TurnInstructionMode,
    WaypointInput,
};
pub use cache::{LegCacheKey, RoutingCache};
#[cfg(not(target_arch = "wasm32"))]
pub use engine::LegHelper;
pub use engine::{AltRefCache, PointInfo, RouteOutput, RoutingEngine};
pub use error::{Result, RoutingError};
pub use format::{format_csv, format_geojson, format_gpx, format_kml, format_track};
pub use nogo::{NogoArea, NogoPolygon};
pub use track::{AggregatedMessage, Detours, MessageData, OsmTrack, PathElement};
pub use voice_hints::{VoiceCmd, VoiceHint, VoiceHintList};

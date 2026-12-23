//! Server-side local POI index store, query service, HTTP API, Geofabrik sync/download pipelines,
//! and `brouter pois` CLI subcommands.

pub mod cli;
pub mod http;
pub mod regions;
pub mod service;
pub mod store;
pub mod sync;

pub use cli::{PoisSubcommand, run_pois_cli};
pub use http::{handle_poi_query, handle_poi_status};
pub use service::{PoiService, PoiServiceError, disabled_poi_status};
pub use store::{FilePoiStore, PoiCheckSummary, check_poi_dataset};

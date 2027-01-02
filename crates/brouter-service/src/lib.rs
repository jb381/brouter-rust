//! Transport-independent application layer shared by the HTTP, MCP, and CLI adapters.
//!
//! Everything a front end needs to run a routing request lives here: the `.brf`
//! [`ProfileStore`], the [`WorkerPool`] that admits CPU-bound work under one deadline, and
//! the [`RouteService`] that ties both to `brouter-core`. Adapters translate their wire
//! format into calls on this crate and never depend on each other.

pub mod classify;
pub mod fs;
pub mod profiles;
pub mod repository;
pub mod route;
mod route_cache;
pub mod worker;

pub use classify::{classify_point_query, classify_route_request};
pub use fs::TempFileGuard;
pub use profiles::{ProfileStore, ProfileStoreError, ProfileSummary};
pub use repository::{ProfileRepository, ProfileSourceVersion};
pub use route::{RouteCacheLookup, RouteError, RouteLookup, RouteService, RoutedJob};
pub use route_cache::{DEFAULT_ROUTE_CACHE_BYTES, RouteCacheStats};
pub use worker::{
    CommitGate, JobClass, JobContext, JobError, JobLimits, SemaphorePermitYielder, WorkerPool,
};

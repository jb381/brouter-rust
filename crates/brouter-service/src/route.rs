//! Route execution shared by every front end.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use brouter_core::{PointInfo, RouteOutput, RoutingEngine, RoutingError, RoutingRequest};
use brouter_mapaccess::SegmentSource;
use brouter_util::RawCoord;
use thiserror::Error;

use crate::profiles::ProfileStoreError;
use crate::repository::ProfileRepository;
use crate::worker::{JobContext, WorkerPool};

/// Failure to load the profile or to compute the route.
#[derive(Debug, Error)]
pub enum RouteError {
    #[error(transparent)]
    Profile(#[from] ProfileStoreError),
    #[error(transparent)]
    Routing(#[from] RoutingError),
}

/// A computed route with per-stage timings.
#[derive(Debug)]
pub struct RoutedJob {
    pub output: RouteOutput,
    pub profile_time: Duration,
    pub route_time: Duration,
}

/// Segments, profiles, and workers behind one routing entry point.
///
/// This is the only server-side code that constructs a [`RoutingEngine`], so swapping or
/// adding an engine does not touch the HTTP or MCP adapters.
#[derive(Debug, Clone)]
pub struct RouteService {
    segments: Arc<dyn SegmentSource>,
    profiles: Arc<dyn ProfileRepository>,
    workers: WorkerPool,
    timeout: Duration,
}

impl RouteService {
    pub fn new(
        segments: Arc<dyn SegmentSource>,
        profiles: Arc<dyn ProfileRepository>,
        workers: WorkerPool,
        timeout: Duration,
    ) -> Self {
        Self {
            segments,
            profiles,
            workers,
            timeout,
        }
    }

    pub fn segments(&self) -> &Arc<dyn SegmentSource> {
        &self.segments
    }

    pub fn profiles(&self) -> &Arc<dyn ProfileRepository> {
        &self.profiles
    }

    pub fn workers(&self) -> &WorkerPool {
        &self.workers
    }

    /// Total per-request budget covering queueing and execution.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Compiles `profile` and computes `req` within the job's remaining budget.
    /// Must be called from inside [`WorkerPool::run`].
    pub fn route(
        &self,
        job: &JobContext,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &mut RoutingRequest,
    ) -> Result<RoutedJob, RouteError> {
        let started = Instant::now();
        let engine = self.engine(job, profile, overrides)?;
        let profile_time = started.elapsed();

        req.timeout_ms = Some(millis(job.remaining()).max(1));
        let started = Instant::now();
        let output = engine
            .route_with_cancel(req, Arc::clone(job.cancel_flag()))
            .map_err(|e| match e {
                // Report the configured budget rather than what was left after queueing.
                RoutingError::Timeout(_) => RoutingError::Timeout(millis(self.timeout)),
                other => other,
            })?;
        Ok(RoutedJob {
            output,
            profile_time,
            route_time: started.elapsed(),
        })
    }

    /// Looks up elevation and the nearest way for each of `coords`.
    /// Must be called from inside [`WorkerPool::run`].
    pub fn points_info(
        &self,
        job: &JobContext,
        profile: &str,
        coords: &[RawCoord],
    ) -> Result<Vec<brouter_core::error::Result<PointInfo>>, RouteError> {
        let engine = self.engine(job, profile, &HashMap::new())?;
        let req = RoutingRequest::new(Vec::new());
        Ok(engine.points_info_with_cancel(coords, &req, Arc::clone(job.cancel_flag())))
    }

    fn engine(
        &self,
        job: &JobContext,
        profile: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<RoutingEngine, RouteError> {
        let compiled = self.profiles.get_compiled(profile, overrides)?;
        if job.is_cancelled() {
            return Err(RoutingError::Cancelled.into());
        }
        Ok(RoutingEngine::new(Arc::clone(&self.segments), compiled))
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

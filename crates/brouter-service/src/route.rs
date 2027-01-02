//! Route execution shared by every front end.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use brouter_core::{
    OutputFormat, PointInfo, RouteOutput, RoutingEngine, RoutingError, RoutingRequest,
    TurnInstructionMode, format_track,
};
use brouter_expressions::ExprError;
use brouter_mapaccess::{MapAccessError, SegmentSource};
use brouter_util::RawCoord;
use thiserror::Error;
use tokio::sync::watch;

use crate::profiles::ProfileStoreError;
use crate::repository::ProfileRepository;
use crate::route_cache::{
    CachedRoute, DEFAULT_ROUTE_CACHE_BYTES, LegCacheNamespace, RouteBaseKey, RouteCache,
    RouteCacheStats, RouteKey, ServiceRoutingCache, build_route_base_key, request_uses_route_cache,
};
use crate::worker::{JobClass, JobContext, JobError, JobLimits, WorkerPool};

const MAX_QUEUE_WAIT: Duration = Duration::from_secs(15);
const MAX_IN_FLIGHT_ROUTES: usize = 256;
const MAX_FLIGHT_RETRIES: usize = 2;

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
    /// How long the job waited for a worker permit before executing (`Duration::ZERO` on
    /// pre-check cache hits returned by [`RouteService::lookup_route_cache`] without taking a
    /// worker permit).
    pub queue_time: Duration,
}

/// Opaque cache lookup key prepared once per request before taking a worker permit.
#[derive(Debug)]
pub struct RouteLookup {
    base: Option<RouteBaseKey>,
}

/// Result of the cache pre-check: either a finished hit or a prepared lookup for computation.
#[derive(Debug)]
pub enum RouteCacheLookup {
    Hit(RoutedJob),
    Miss(RouteLookup),
}

#[derive(Debug)]
enum FlightFailure {
    Route(RouteError),
    Job(JobError),
}

#[derive(Debug, Clone)]
enum RouteFlightOutcome {
    Ready {
        cached: Arc<CachedRoute>,
        profile_time: Duration,
        route_time: Duration,
        queue_time: Duration,
    },
    Failed(Arc<FlightFailure>),
    /// Cancelled before producing a result (e.g. a spurious cancellation or missing track).
    /// Callers that are still active with remaining budget may retry.
    Cancelled,
}

#[derive(Debug)]
struct RouteFlight {
    waiters: AtomicUsize,
    admitted: AtomicBool,
    admitted_at: OnceLock<Instant>,
    cancel_tx: watch::Sender<bool>,
    outcome_tx: watch::Sender<Option<RouteFlightOutcome>>,
}

impl RouteFlight {
    fn new() -> (Self, watch::Receiver<bool>) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (outcome_tx, _outcome_rx) = watch::channel(None);
        (
            Self {
                waiters: AtomicUsize::new(1),
                admitted: AtomicBool::new(false),
                admitted_at: OnceLock::new(),
                cancel_tx,
                outcome_tx,
            },
            cancel_rx,
        )
    }
}

type InFlightRoutes = Arc<Mutex<HashMap<RouteKey, Arc<RouteFlight>>>>;

/// RAII guard for each caller waiting on a [`RouteFlight`].
///
/// The shared worker is cancelled only when the last active waiter drops.
struct WaiterGuard {
    in_flight: InFlightRoutes,
    key: RouteKey,
    flight: Arc<RouteFlight>,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut map = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
        if self.flight.waiters.fetch_sub(1, Ordering::AcqRel) == 1 {
            if map
                .get(&self.key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
            {
                map.remove(&self.key);
            }
            self.flight.cancel_tx.send_replace(true);
        }
    }
}

/// RAII guard owned by the spawned leader task so panics, errors, and early returns always
/// remove the entry from `in_flight` and wake every waiter.
struct FlightCleanup {
    in_flight: InFlightRoutes,
    key: RouteKey,
    flight: Arc<RouteFlight>,
    finished: bool,
}

impl FlightCleanup {
    fn finish(mut self, outcome: RouteFlightOutcome) {
        {
            let mut map = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&self.key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
            {
                map.remove(&self.key);
            }
        }
        self.flight.outcome_tx.send_replace(Some(outcome));
        self.finished = true;
    }
}

impl Drop for FlightCleanup {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut map = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
            if map
                .get(&self.key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
            {
                map.remove(&self.key);
            }
        }
        self.flight.outcome_tx.send_if_modified(|slot| {
            if slot.is_none() {
                *slot = Some(RouteFlightOutcome::Failed(Arc::new(FlightFailure::Job(
                    JobError::WorkerFailed("routing flight aborted".to_owned()),
                ))));
                true
            } else {
                false
            }
        });
    }
}

/// Segments, profiles, workers, and finished-route cache behind one routing entry point.
///
/// This is the only server-side code that constructs a [`RoutingEngine`], so swapping or
/// adding an engine does not touch the HTTP or MCP adapters.
#[derive(Debug, Clone)]
pub struct RouteService {
    segments: Arc<dyn SegmentSource>,
    profiles: Arc<dyn ProfileRepository>,
    workers: WorkerPool,
    timeout: Duration,
    cache: Arc<RouteCache>,
    in_flight: InFlightRoutes,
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
            cache: Arc::new(RouteCache::new(DEFAULT_ROUTE_CACHE_BYTES)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Replaces the finished-route cache budget in bytes (`0` disables caching and coalescing).
    #[must_use]
    pub fn with_route_cache_bytes(mut self, max_bytes: usize) -> Self {
        self.cache = Arc::new(RouteCache::new(max_bytes));
        self.in_flight = Arc::new(Mutex::new(HashMap::new()));
        self
    }

    #[cfg(test)]
    pub(crate) fn in_flight_len(&self) -> usize {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn route_cache_bytes(&self) -> usize {
        self.cache.max_bytes()
    }

    /// Returns a snapshot of finished-route, reference, and leg cache usage and counters.
    pub fn cache_stats(&self) -> RouteCacheStats {
        self.cache.stats()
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

    /// Budget of a job for the routing workers that arrived `spent` ago. Waiting for a worker ends
    /// after a while, so a busy server answers soon enough for the client to try again.
    pub fn job_limits(&self, spent: Duration) -> JobLimits {
        JobLimits::new(self.timeout.saturating_sub(spent)).with_max_queue_wait(MAX_QUEUE_WAIT)
    }

    /// Cache pre-check for callers that want to answer hits without taking a routing worker
    /// permit. Runs metadata checks and formatting on the blocking pool and returns the
    /// prepared lookup key on a miss so it is computed only once per request.
    pub async fn lookup_route_cache(
        &self,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &RoutingRequest,
    ) -> RouteCacheLookup {
        if self.cache.max_bytes() == 0 || !request_uses_route_cache(req) {
            return RouteCacheLookup::Miss(RouteLookup { base: None });
        }
        let service = self.clone();
        let profile = profile.to_owned();
        let overrides = overrides.clone();
        let req = req.clone();
        tokio::task::spawn_blocking(move || service.prepare_lookup(&profile, &overrides, &req))
            .await
            .unwrap_or(RouteCacheLookup::Miss(RouteLookup { base: None }))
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
        match self.prepare_lookup(profile, overrides, req) {
            RouteCacheLookup::Hit(mut routed) => {
                routed.queue_time = job.queue_time();
                Ok(routed)
            }
            RouteCacheLookup::Miss(lookup) => {
                self.route_with_lookup(job, profile, overrides, req, lookup)
            }
        }
    }

    /// Like [`Self::route`] but reuses the lookup key prepared by [`Self::lookup_route_cache`].
    /// Must be called from inside [`WorkerPool::run`].
    pub fn route_with_lookup(
        &self,
        job: &JobContext,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &mut RoutingRequest,
        lookup: RouteLookup,
    ) -> Result<RoutedJob, RouteError> {
        self.route_with_lookup_inner(job, profile, overrides, req, lookup, false)
            .map(|(routed, _)| routed)
    }

    /// Runs a route asynchronously with cache lookup and singleflight coalescing of identical
    /// in-flight cacheable requests before taking a [`WorkerPool`] permit.
    ///
    /// Returns `(RoutedJob, queue_time)` on success. Callers sharing an in-flight route still
    /// format their own output independently and enforce their own deadline and cancellation.
    pub async fn route_async(
        &self,
        class: JobClass,
        limits: JobLimits,
        client_cancelled: impl Future<Output = ()>,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &RoutingRequest,
    ) -> Result<Result<(RoutedJob, Duration), RouteError>, JobError> {
        let joined_at = Instant::now();
        let started = tokio::time::Instant::now();
        let deadline = started + limits.timeout;
        let mut client_cancelled = std::pin::pin!(client_cancelled);

        let lookup = tokio::select! {
            biased;
            () = &mut client_cancelled => return Err(JobError::Cancelled),
            lookup = self.lookup_route_cache(profile, overrides, req) => lookup,
            () = tokio::time::sleep_until(deadline) => {
                return Err(JobError::DeadlineExceeded(limits.timeout));
            }
        };

        let mut prepared = match lookup {
            RouteCacheLookup::Hit(routed) => return Ok(Ok((routed, Duration::ZERO))),
            RouteCacheLookup::Miss(lookup) => lookup,
        };

        // Non-cacheable requests, disabled caches, and zero-queue-wait probes (`preview=1`)
        // bypass singleflight completely so previews never wait behind a queued flight.
        if self.cache.max_bytes() == 0
            || !request_uses_route_cache(req)
            || limits.max_queue_wait.is_zero()
        {
            return self
                .run_uncoalesced(
                    class,
                    limits,
                    started,
                    deadline,
                    client_cancelled,
                    profile,
                    overrides,
                    req,
                    prepared,
                )
                .await;
        }

        for attempt in 0..=MAX_FLIGHT_RETRIES {
            let Some(base) = prepared.base.clone() else {
                return self
                    .run_uncoalesced(
                        class,
                        limits,
                        started,
                        deadline,
                        client_cancelled,
                        profile,
                        overrides,
                        req,
                        prepared,
                    )
                    .await;
            };
            let route_key = base.route_key(req.alternative_idx);

            let acquired = {
                let mut map = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(existing) = map.get(&route_key) {
                    existing.waiters.fetch_add(1, Ordering::AcqRel);
                    let f = Arc::clone(existing);
                    let guard = WaiterGuard {
                        in_flight: Arc::clone(&self.in_flight),
                        key: route_key,
                        flight: Arc::clone(&f),
                    };
                    Some((f, guard, None))
                } else if map.len() >= MAX_IN_FLIGHT_ROUTES {
                    None
                } else {
                    let (f, cancel_rx) = RouteFlight::new();
                    let f = Arc::new(f);
                    map.insert(route_key.clone(), Arc::clone(&f));
                    let guard = WaiterGuard {
                        in_flight: Arc::clone(&self.in_flight),
                        key: route_key.clone(),
                        flight: Arc::clone(&f),
                    };
                    Some((f, guard, Some((route_key, cancel_rx, base))))
                }
            };
            let Some((flight, waiter_guard, maybe_spawn)) = acquired else {
                return self
                    .run_uncoalesced(
                        class,
                        limits,
                        started,
                        deadline,
                        client_cancelled,
                        profile,
                        overrides,
                        req,
                        prepared,
                    )
                    .await;
            };

            let is_leader = maybe_spawn.is_some();
            let mut outcome_rx = flight.outcome_tx.subscribe();
            if let Some((spawn_key, mut cancel_rx, spawn_base)) = maybe_spawn {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let rem_queue = limits.max_queue_wait.saturating_sub(started.elapsed());
                let leader_limits = JobLimits::new(remaining)
                    .with_max_queue_wait(rem_queue.min(remaining));
                let service = self.clone();
                let in_flight = Arc::clone(&self.in_flight);
                let flight_for_task = Arc::clone(&flight);
                let flight_for_worker = Arc::clone(&flight);
                let profile_owned = profile.to_owned();
                let overrides_owned = overrides.clone();
                let mut leader_req = req.clone();
                leader_req.skip_format = true;

                tokio::spawn(async move {
                    let cleanup = FlightCleanup {
                        in_flight,
                        key: spawn_key,
                        flight: flight_for_task,
                        finished: false,
                    };
                    let all_cancelled = async move {
                        let _ = cancel_rx.wait_for(|&c| c).await;
                    };
                    let workers = service.workers.clone();
                    let run_res = workers
                        .run(class, leader_limits, all_cancelled, move |job| {
                            flight_for_worker.admitted.store(true, Ordering::Release);
                            let _ = flight_for_worker.admitted_at.set(Instant::now());
                            let queue_time = job.queue_time();
                            service
                                .route_with_lookup_inner(
                                    job,
                                    &profile_owned,
                                    &overrides_owned,
                                    &mut leader_req,
                                    RouteLookup {
                                        base: Some(spawn_base),
                                    },
                                    true,
                                )
                                .map(|(routed, cached)| (routed, cached, queue_time))
                        })
                        .await;
                    let outcome = match run_res {
                        Ok(Ok((routed, Some(cached), queue_time))) => RouteFlightOutcome::Ready {
                            cached,
                            profile_time: routed.profile_time,
                            route_time: routed.route_time,
                            queue_time,
                        },
                        Ok(Ok((_, None, _))) => RouteFlightOutcome::Cancelled,
                        Ok(Err(err)) => {
                            RouteFlightOutcome::Failed(Arc::new(FlightFailure::Route(err)))
                        }
                        Err(JobError::Cancelled) => RouteFlightOutcome::Cancelled,
                        Err(err) => {
                            RouteFlightOutcome::Failed(Arc::new(FlightFailure::Job(err)))
                        }
                    };
                    cleanup.finish(outcome);
                });
            }

            let outcome = tokio::select! {
                biased;
                () = &mut client_cancelled => return Err(JobError::Cancelled),
                res = outcome_rx.wait_for(Option::is_some) => match res {
                    Ok(guard) => guard.clone().unwrap_or(RouteFlightOutcome::Cancelled),
                    Err(_) => RouteFlightOutcome::Cancelled,
                },
                () = tokio::time::sleep_until(deadline) => {
                    if !flight.admitted.load(Ordering::Acquire)
                        && limits.max_queue_wait >= limits.timeout
                    {
                        return Err(JobError::QueueTimeout(limits.max_queue_wait));
                    }
                    return Err(JobError::DeadlineExceeded(limits.timeout));
                }
            };
            drop(waiter_guard);

            match outcome {
                RouteFlightOutcome::Ready {
                    cached,
                    profile_time,
                    route_time,
                    queue_time,
                } => {
                    let (queue_time, profile_time, route_time) = if is_leader {
                        (queue_time, profile_time, route_time)
                    } else {
                        let follower_elapsed = joined_at.elapsed();
                        let q = flight
                            .admitted_at
                            .get()
                            .map_or(Duration::ZERO, |admitted_at| {
                                admitted_at.saturating_duration_since(joined_at)
                            })
                            .min(follower_elapsed);
                        let after_queue = follower_elapsed.saturating_sub(q);
                        let p = profile_time.min(after_queue);
                        let r = route_time.min(after_queue.saturating_sub(p));
                        (q, p, r)
                    };
                    let req_for_fmt = req.clone();
                    let fmt_task =
                        tokio::task::spawn_blocking(move || cached_output(&cached, &req_for_fmt));
                    let output = tokio::select! {
                        biased;
                        () = &mut client_cancelled => return Err(JobError::Cancelled),
                        res = fmt_task => res.map_err(|e| JobError::WorkerFailed(e.to_string()))?,
                        () = tokio::time::sleep_until(deadline) => {
                            return Err(JobError::DeadlineExceeded(limits.timeout));
                        }
                    };
                    return Ok(Ok((
                        RoutedJob {
                            output,
                            profile_time,
                            route_time,
                            queue_time,
                        },
                        queue_time,
                    )));
                }
                RouteFlightOutcome::Failed(failure) => match failure.as_ref() {
                    FlightFailure::Route(err) => return Ok(Err(clone_route_error(err))),
                    FlightFailure::Job(JobError::QueueTimeout(_))
                        if attempt < MAX_FLIGHT_RETRIES
                            && started.elapsed() < limits.max_queue_wait
                            && tokio::time::Instant::now() < deadline => {}
                    FlightFailure::Job(JobError::DeadlineExceeded(_))
                        if attempt < MAX_FLIGHT_RETRIES
                            && tokio::time::Instant::now() < deadline => {}
                    FlightFailure::Job(err) => return Err(clone_job_error(err)),
                },
                RouteFlightOutcome::Cancelled
                    if attempt < MAX_FLIGHT_RETRIES
                        && tokio::time::Instant::now() < deadline => {}
                RouteFlightOutcome::Cancelled => return Err(JobError::Cancelled),
            }

            // Re-check cache before retrying in case another flight finished meanwhile.
            let retry_lookup = tokio::select! {
                biased;
                () = &mut client_cancelled => return Err(JobError::Cancelled),
                lookup = self.lookup_route_cache(profile, overrides, req) => lookup,
                () = tokio::time::sleep_until(deadline) => {
                    return Err(JobError::DeadlineExceeded(limits.timeout));
                }
            };
            match retry_lookup {
                RouteCacheLookup::Hit(routed) => return Ok(Ok((routed, Duration::ZERO))),
                RouteCacheLookup::Miss(next) => prepared = next,
            }
        }
        Err(JobError::Cancelled)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_uncoalesced(
        &self,
        class: JobClass,
        limits: JobLimits,
        started: tokio::time::Instant,
        deadline: tokio::time::Instant,
        client_cancelled: std::pin::Pin<&mut impl Future<Output = ()>>,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &RoutingRequest,
        prepared: RouteLookup,
    ) -> Result<Result<(RoutedJob, Duration), RouteError>, JobError> {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(JobError::DeadlineExceeded(limits.timeout));
        }
        let rem_queue = limits.max_queue_wait.saturating_sub(started.elapsed());
        let remaining_limits = JobLimits::new(remaining)
            .with_max_queue_wait(rem_queue.min(remaining));
        let routes = self.clone();
        let profile = profile.to_owned();
        let overrides = overrides.clone();
        let mut req = req.clone();
        self.workers
            .run(class, remaining_limits, client_cancelled, move |job| {
                routes
                    .route_with_lookup(job, &profile, &overrides, &mut req, prepared)
                    .map(|routed| (routed, job.queue_time()))
            })
            .await
    }

    fn route_with_lookup_inner(
        &self,
        job: &JobContext,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &mut RoutingRequest,
        lookup: RouteLookup,
        move_track: bool,
    ) -> Result<(RoutedJob, Option<Arc<CachedRoute>>), RouteError> {
        let mut lookup = lookup;
        // The profile or a map file may have changed while this job waited for a worker.
        if lookup
            .base
            .as_ref()
            .is_some_and(|base| !self.versions_match(profile, base))
        {
            lookup.base = self.prepare_lookup_base_key(profile, overrides, req)?;
        }
        // Another request may have filled the cache in the meantime.
        if let Some(base) = &lookup.base
            && let Some((mut routed, cached)) = self.lookup_cached_with_entry(profile, req, base)
        {
            routed.queue_time = job.queue_time();
            return Ok((routed, Some(cached)));
        }

        let started = Instant::now();
        let (compiled, profile_version) = self
            .profiles
            .get_compiled_with_version(profile, overrides)?;
        if job.is_cancelled() {
            return Err(RoutingError::Cancelled.into());
        }
        let profile_time = started.elapsed();
        // Reuse the precomputed key when the compiled snapshot is the one it describes.
        let mut store_base = lookup
            .base
            .filter(|base| profile_version.as_ref().is_some_and(|v| base.profile_version() == v));
        // A cold base compile may have just populated `known_override_keys`; re-canonicalize so
        // the very first request with unknown `?profile:*` keys checks/stores under the canonical key.
        if !overrides.is_empty()
            && let Some(base) = store_base.as_ref()
        {
            let canonical = self.profiles.canonicalize_overrides(
                profile,
                overrides,
                Some(base.profile_version()),
            );
            if canonical.as_slice() != base.overrides() {
                let rebased = build_route_base_key(
                    profile,
                    canonical,
                    req,
                    base.profile_version().clone(),
                    base.segment_revision(),
                );
                if let Some((mut routed, cached)) =
                    self.lookup_cached_with_entry(profile, req, &rebased)
                {
                    routed.queue_time = job.queue_time();
                    return Ok((routed, Some(cached)));
                }
                store_base = Some(rebased);
            }
        }
        let mut engine = RoutingEngine::new(Arc::clone(&self.segments), Arc::clone(&compiled));
        if let Some(helper) = self.workers.leg_helper() {
            engine = engine.with_leg_helper(helper);
        }
        let mut leg_cache = None;
        if let Some(base) = &store_base {
            let namespace = LegCacheNamespace::from_canonical(
                profile,
                base.overrides().to_vec(),
                base.profile_version().clone(),
                base.segment_revision(),
            );
            let cache = Arc::new(ServiceRoutingCache::new(Arc::clone(&self.cache), namespace));
            engine = engine.with_route_cache(Arc::clone(&cache) as Arc<dyn brouter_core::RoutingCache>);
            leg_cache = Some(cache);
        }

        req.timeout_ms = Some(millis(job.remaining()).max(1));
        let started = Instant::now();
        let (mut output, computed_refs) = if let Some(base) = &store_base {
            let cached_refs = (req.alternative_idx > 0)
                .then(|| self.cache.get_refs(base))
                .flatten();
            engine
                .route_with_alt_refs(req, Arc::clone(job.cancel_flag()), cached_refs.as_deref())
                .map_err(|e| map_routing_error(e, self.timeout))?
        } else {
            (
                engine
                    .route_with_cancel(req, Arc::clone(job.cancel_flag()))
                    .map_err(|e| map_routing_error(e, self.timeout))?,
                None,
            )
        };
        let route_time = started.elapsed();

        let shared_cached = if !job.is_cancelled() && !job.remaining().is_zero() {
            if let Some(base) = &store_base {
                let cached = self.store_result(
                    profile,
                    &mut output,
                    computed_refs,
                    base,
                    req,
                    &compiled,
                    move_track,
                );
                if let Some(legs) = &leg_cache
                    && self.versions_match(profile, base)
                {
                    legs.commit();
                }
                cached
            } else if move_track {
                build_cached_route(&mut output, req, &compiled, true)
            } else {
                None
            }
        } else {
            None
        };

        Ok((
            RoutedJob {
                output,
                profile_time,
                route_time,
                queue_time: job.queue_time(),
            },
            shared_cached,
        ))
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

    fn prepare_lookup_base_key(
        &self,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &RoutingRequest,
    ) -> Result<Option<RouteBaseKey>, RouteError> {
        if self.cache.max_bytes() == 0 || !request_uses_route_cache(req) {
            return Ok(None);
        }
        let Some(profile_version) = self.profiles.source_version(profile)? else {
            return Ok(None);
        };
        // Route keys use the existing segment listing cache (30 s TTL): replaced files are
        // detected through their per-file stamps (checked at most once per second), while a
        // newly added tile appears after at most 30 s when the directory listing is refreshed.
        let Some(segment_revision) = self.segments.list_segments_cached().1 else {
            return Ok(None);
        };
        let canonical_overrides =
            self.profiles
                .canonicalize_overrides(profile, overrides, Some(&profile_version));
        Ok(Some(build_route_base_key(
            profile,
            canonical_overrides,
            req,
            profile_version,
            segment_revision,
        )))
    }

    fn prepare_lookup(
        &self,
        profile: &str,
        overrides: &HashMap<String, String>,
        req: &RoutingRequest,
    ) -> RouteCacheLookup {
        let base = match self.prepare_lookup_base_key(profile, overrides, req) {
            Ok(Some(base)) => base,
            _ => return RouteCacheLookup::Miss(RouteLookup { base: None }),
        };
        if let Some(routed) = self.lookup_cached_blocking(profile, req, &base) {
            RouteCacheLookup::Hit(routed)
        } else {
            RouteCacheLookup::Miss(RouteLookup { base: Some(base) })
        }
    }

    fn lookup_cached_blocking(
        &self,
        profile: &str,
        req: &RoutingRequest,
        base: &RouteBaseKey,
    ) -> Option<RoutedJob> {
        self.lookup_cached_with_entry(profile, req, base)
            .map(|(routed, _)| routed)
    }

    fn lookup_cached_with_entry(
        &self,
        profile: &str,
        req: &RoutingRequest,
        base: &RouteBaseKey,
    ) -> Option<(RoutedJob, Arc<CachedRoute>)> {
        let route_key = base.route_key(req.alternative_idx);
        let cached = self.cache.get_route(&route_key)?;
        let started = Instant::now();
        let output = cached_output(&cached, req);
        // Close the race with a profile edit/upload or segment replacement while formatting.
        if !self.versions_match(profile, base) {
            return None;
        }
        Some((
            RoutedJob {
                output,
                profile_time: Duration::ZERO,
                route_time: started.elapsed(),
                queue_time: Duration::ZERO,
            },
            cached,
        ))
    }

    fn versions_match(&self, profile: &str, base: &RouteBaseKey) -> bool {
        let Ok(Some(profile_version)) = self.profiles.source_version(profile) else {
            return false;
        };
        if &profile_version != base.profile_version() {
            return false;
        }
        self.segments.list_segments_cached().1 == Some(base.segment_revision())
    }

    #[allow(clippy::too_many_arguments)]
    fn store_result(
        &self,
        profile: &str,
        output: &mut RouteOutput,
        computed_refs: Option<brouter_core::AltRefCache>,
        base: &RouteBaseKey,
        req: &RoutingRequest,
        compiled: &Arc<brouter_expressions::CompiledProfile>,
        move_track: bool,
    ) -> Option<Arc<CachedRoute>> {
        let cached = build_cached_route(output, req, compiled, move_track)?;
        if !self.versions_match(profile, base) {
            return Some(cached);
        }
        if let Some(mut refs) = computed_refs {
            // Keep higher cached alternatives when this request only targeted a lower index.
            if let Some(existing) = self.cache.get_refs(base) {
                let keep_from = refs.alternatives.len();
                if existing.alternatives.len() > keep_from {
                    refs.alternatives
                        .extend(existing.alternatives[keep_from..].iter().cloned());
                }
            }
            self.cache.insert_refs(base.clone(), refs);
        }
        self.cache
            .insert_route(base.route_key(req.alternative_idx), Arc::clone(&cached));
        Some(cached)
    }
}

fn build_cached_route(
    output: &mut RouteOutput,
    req: &RoutingRequest,
    compiled: &Arc<brouter_expressions::CompiledProfile>,
    move_track: bool,
) -> Option<Arc<CachedRoute>> {
    let track = if move_track {
        output.track.take()?
    } else {
        output.track.as_ref()?.clone()
    };
    Some(Arc::new(CachedRoute {
        turn_instruction_mode: turn_instruction_mode_of(&track),
        track,
        profile_name: compiled.name.clone(),
        alt_target: req.alternative_idx.min(3),
    }))
}

fn clone_job_error(err: &JobError) -> JobError {
    match err {
        JobError::ShuttingDown => JobError::ShuttingDown,
        JobError::Cancelled => JobError::Cancelled,
        JobError::QueueTimeout(d) => JobError::QueueTimeout(*d),
        JobError::DeadlineExceeded(d) => JobError::DeadlineExceeded(*d),
        JobError::WorkerFailed(msg) => JobError::WorkerFailed(msg.clone()),
    }
}

fn clone_expr_error(err: &ExprError) -> ExprError {
    match err {
        ExprError::Io(e) => ExprError::Io(std::io::Error::new(e.kind(), e.to_string())),
        ExprError::InvalidLookups(s) => ExprError::InvalidLookups(s.clone()),
        ExprError::Parse {
            profile,
            line,
            message,
        } => ExprError::Parse {
            profile: profile.clone(),
            line: *line,
            message: message.clone(),
        },
        ExprError::MissingContext { profile, context } => ExprError::MissingContext {
            profile: profile.clone(),
            context: context.clone(),
        },
        ExprError::DivisionByZero => ExprError::DivisionByZero,
    }
}

fn clone_map_error(err: &MapAccessError) -> MapAccessError {
    match err {
        MapAccessError::Io(e) => MapAccessError::Io(std::io::Error::new(e.kind(), e.to_string())),
        MapAccessError::Util(_) | MapAccessError::Codec(_) => {
            MapAccessError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            ))
        }
        MapAccessError::DatafileNotFound(s) => MapAccessError::DatafileNotFound(s.clone()),
        MapAccessError::LookupVersionMismatch {
            file,
            expected,
            found,
        } => MapAccessError::LookupVersionMismatch {
            file: file.clone(),
            expected: *expected,
            found: *found,
        },
        MapAccessError::Checksum { file, detail } => MapAccessError::Checksum {
            file: file.clone(),
            detail: detail.clone(),
        },
        MapAccessError::UnsupportedFormat(s) => MapAccessError::UnsupportedFormat(s.clone()),
        MapAccessError::CorruptFile { file, detail } => MapAccessError::CorruptFile {
            file: file.clone(),
            detail: detail.clone(),
        },
    }
}

fn clone_route_error(err: &RouteError) -> RouteError {
    match err {
        RouteError::Profile(p) => RouteError::Profile(match p {
            ProfileStoreError::NotFound(s) => ProfileStoreError::NotFound(s.clone()),
            ProfileStoreError::InvalidName(s) => ProfileStoreError::InvalidName(s.clone()),
            ProfileStoreError::TooLarge => ProfileStoreError::TooLarge,
            ProfileStoreError::LimitReached => ProfileStoreError::LimitReached,
            ProfileStoreError::Compile(e) => ProfileStoreError::Compile(clone_expr_error(e)),
            ProfileStoreError::Io(e) => {
                ProfileStoreError::Io(std::io::Error::new(e.kind(), e.to_string()))
            }
            ProfileStoreError::Cancelled => ProfileStoreError::Cancelled,
        }),
        RouteError::Routing(r) => RouteError::Routing(match r {
            RoutingError::MapAccess(e) => RoutingError::MapAccess(clone_map_error(e)),
            RoutingError::Expression(e) => RoutingError::Expression(clone_expr_error(e)),
            RoutingError::InvalidRequest(s) => RoutingError::InvalidRequest(s.clone()),
            RoutingError::WaypointNotMapped(s) => RoutingError::WaypointNotMapped(s.clone()),
            RoutingError::NoTrackFound(s) => RoutingError::NoTrackFound(s.clone()),
            RoutingError::WaypointInNogo(s) => RoutingError::WaypointInNogo(s.clone()),
            RoutingError::Timeout(ms) => RoutingError::Timeout(*ms),
            RoutingError::Cancelled => RoutingError::Cancelled,
        }),
    }
}

fn map_routing_error(err: RoutingError, timeout: Duration) -> RoutingError {
    match err {
        // Report the configured budget rather than what was left after queueing.
        RoutingError::Timeout(_) => RoutingError::Timeout(millis(timeout)),
        other => other,
    }
}

fn cached_output(cached: &CachedRoute, req: &RoutingRequest) -> RouteOutput {
    let mut track = cached.track.clone();
    track.name = req
        .track_name
        .clone()
        .unwrap_or_else(|| format!("brouter_{}_{}", cached.profile_name, cached.alt_target));
    track.export_waypoints = req.export_waypoints;
    track.export_corrected_waypoints = req.export_corrected_waypoints;
    track.pois = req.pois.clone();
    let formatted = if req.skip_format {
        String::new()
    } else {
        format_track(&track, req.format)
    };
    let file_name = if let Some(name) = &req.track_name {
        format!("{name}.{}", req.format.extension())
    } else {
        let turns =
            req.format == OutputFormat::Gpx && cached.turn_instruction_mode.writes_gpx_waypoints();
        brouter_core::format::export_filename(
            &cached.profile_name,
            track.distance,
            cached.alt_target,
            req.format,
            turns.then_some("turns"),
        )
    };
    RouteOutput {
        track: Some(track),
        formatted,
        mime_type: req.format.mime_type(false),
        file_name,
    }
}

fn turn_instruction_mode_of(track: &brouter_core::OsmTrack) -> TurnInstructionMode {
    track
        .voice_hints
        .as_ref()
        .map_or(TurnInstructionMode::None, |v| v.turn_instruction_mode)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use brouter_core::{OutputFormat, Poi, RoutingRequest, WaypointInput};
    use brouter_mapaccess::{Result as MapResult, SegmentBounds, SegmentReader, SegmentSource};
    use brouter_util::RawCoord;

    use crate::profiles::{ProfileStore, ProfileStoreError, ProfileSummary};
    use crate::repository::{ProfileRepository, ProfileSourceVersion};
    use crate::worker::{JobClass, JobLimits, WorkerPool};

    #[derive(Debug)]
    struct RevisionedSource {
        revision: AtomicU64,
    }

    impl RevisionedSource {
        fn new(revision: u64) -> Self {
            Self {
                revision: AtomicU64::new(revision),
            }
        }
        fn bump(&self) -> u64 {
            self.revision.fetch_add(1, Ordering::SeqCst) + 1
        }
    }

    impl SegmentSource for RevisionedSource {
        fn open_segment(&self, _base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
            Ok(None)
        }
        fn list_segments(&self) -> Vec<SegmentBounds> {
            Vec::new()
        }
        fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
            (
                Arc::<[SegmentBounds]>::from(Vec::<SegmentBounds>::new()),
                Some(self.revision.load(Ordering::SeqCst)),
            )
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "brouter_route_cache_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn copy_base_profile(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
        let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/profiles2");
        fs::copy(src_dir.join("lookups.dat"), dir.join("lookups.dat")).unwrap();
        fs::copy(
            src_dir.join(format!("{name}.brf")),
            dir.join(format!("{name}.brf")),
        )
        .unwrap();
        (dir.join("lookups.dat"), dir.to_path_buf())
    }

    fn direct_request(profile_mode: bool) -> RoutingRequest {
        let mut from = WaypointInput::from_lon_lat("from", 8.6810, 50.1110);
        from.is_direct = true;
        let mut to = WaypointInput::from_lon_lat("to", 8.6910, 50.1210);
        to.is_direct = true;
        let mut req = RoutingRequest::new(vec![from, to]);
        req.format = if profile_mode {
            OutputFormat::GeoJson
        } else {
            OutputFormat::Gpx
        };
        req
    }

    fn run_route(
        service: &RouteService,
        profile: &str,
        req: &mut RoutingRequest,
    ) -> Result<RoutedJob, RouteError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let service = service.clone();
        let profile = profile.to_owned();
        let mut req = req.clone();
        runtime.block_on(async move {
            let workers = service.workers().clone();
            let routes = service.clone();
            workers
                .run(
                    JobClass::Normal,
                    JobLimits::new(Duration::from_secs(10)),
                    std::future::pending(),
                    move |job| {
                        let overrides = HashMap::new();
                        routes.route(job, &profile, &overrides, &mut req)
                    },
                )
                .await
                .unwrap()
        })
    }

    fn make_service(
        profiles: Arc<dyn ProfileRepository>,
        segments: Arc<dyn SegmentSource>,
        cache_bytes: usize,
    ) -> RouteService {
        RouteService::new(
            segments,
            profiles,
            WorkerPool::new(1),
            Duration::from_secs(10),
        )
        .with_route_cache_bytes(cache_bytes)
    }

    #[test]
    fn hits_are_reused_and_invalidated_by_segment_revision_profile_edit_and_reupload() {
        let dir = temp_dir("inval");
        let custom = dir.join("custom");
        fs::create_dir_all(&custom).unwrap();
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store =
            Arc::new(ProfileStore::new(&lookups, &profiles_dir, Some(custom), None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            source.clone(),
            1 << 20,
        );
        let mut req = direct_request(false);

        let first = run_route(&service, "trekking", &mut req).unwrap();
        assert_eq!(service.cache.stats().route_entries, 1);
        assert!(service.cache.stats().used_bytes > 0);
        let second = run_route(&service, "trekking", &mut req).unwrap();
        assert_eq!(service.cache.stats().route_entries, 1);
        assert_eq!(first.output.formatted, second.output.formatted);

        // Segment tile revision change makes the old route unreachable.
        source.bump();
        let _ = run_route(&service, "trekking", &mut req).unwrap();
        assert_eq!(service.cache.stats().route_entries, 2);

        // In-place base profile edit changes its DiskStamp (length changes).
        let profile_path = profiles_dir.join("trekking.brf");
        let original = fs::read_to_string(&profile_path).unwrap();
        fs::write(&profile_path, format!("{original}\n# edited\n")).unwrap();
        let _ = run_route(&service, "trekking", &mut req).unwrap();
        assert_eq!(service.cache.stats().route_entries, 3);

        // Re-uploading the same custom ID with new content invalidates too.
        let body = original.clone();
        store.upload_custom(Some("custom_edit"), &body).unwrap();
        let _ = run_route(&service, "custom_edit", &mut req).unwrap();
        let after_first_custom = service.cache.stats().route_entries;
        assert_eq!(after_first_custom, 4);
        store
            .upload_custom(Some("custom_edit"), &format!("{body}\n# reupload\n"))
            .unwrap();
        let _ = run_route(&service, "custom_edit", &mut req).unwrap();
        assert_eq!(service.cache.stats().route_entries, 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Debug)]
    struct VersionChangingRepo {
        inner: Arc<ProfileStore>,
        source_calls: AtomicUsize,
    }

    impl ProfileRepository for VersionChangingRepo {
        fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
            self.inner.list_profiles()
        }
        fn read_source(&self, name: &str) -> Result<String, ProfileStoreError> {
            self.inner.read_source(name)
        }
        fn get_compiled(
            &self,
            name: &str,
            overrides: &HashMap<String, String>,
        ) -> Result<Arc<brouter_expressions::CompiledProfile>, ProfileStoreError> {
            self.inner.get_compiled(name, overrides)
        }
        fn source_version(
            &self,
            name: &str,
        ) -> Result<Option<ProfileSourceVersion>, ProfileStoreError> {
            let call = self.source_calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                self.inner.source_version(name)
            } else {
                Ok(Some(ProfileSourceVersion::Memory(u64::MAX)))
            }
        }
        fn get_compiled_with_version(
            &self,
            name: &str,
            overrides: &HashMap<String, String>,
        ) -> Result<
            (
                Arc<brouter_expressions::CompiledProfile>,
                Option<ProfileSourceVersion>,
            ),
            ProfileStoreError,
        > {
            ProfileRepository::get_compiled_with_version(&*self.inner, name, overrides)
        }
        fn validate_source(&self, source: &str) -> Result<ProfileSummary, ProfileStoreError> {
            self.inner.validate_source(source)
        }
        fn save_custom(
            &self,
            existing_id: Option<&str>,
            source: &str,
            before_commit: &mut dyn FnMut() -> Result<(), ProfileStoreError>,
        ) -> Result<(String, ProfileSummary), ProfileStoreError> {
            self.inner.save_custom(existing_id, source, before_commit)
        }
    }

    #[test]
    fn a_map_change_while_waiting_for_a_worker_is_noticed() {
        let dir = temp_dir("queued");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(store, source.clone(), 1 << 20);
        let mut req = direct_request(false);
        let RouteCacheLookup::Miss(lookup) = service.prepare_lookup("trekking", &HashMap::new(), &req)
        else {
            panic!("nothing is cached yet");
        };
        source.bump();
        let workers = service.workers().clone();
        let routes = service.clone();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(workers.run(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                move |job| {
                    routes.route_with_lookup(job, "trekking", &HashMap::new(), &mut req, lookup)
                },
            ))
            .unwrap()
            .unwrap();
        // The result is remembered for the current map, not lost or filed under the old one.
        let req = direct_request(false);
        assert!(matches!(
            service.prepare_lookup("trekking", &HashMap::new(), &req),
            RouteCacheLookup::Hit(_)
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_change_during_computation_is_not_cached() {
        let dir = temp_dir("during");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let repo = Arc::new(VersionChangingRepo {
            inner: store,
            source_calls: AtomicUsize::new(0),
        });
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(repo as Arc<dyn ProfileRepository>, source, 1 << 20);
        let mut req = direct_request(false);
        let _ = run_route(&service, "trekking", &mut req).unwrap();
        assert_eq!(service.cache.stats().route_entries, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_are_not_cached() {
        let dir = temp_dir("errors");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(store, source, 1 << 20);
        let mut req = direct_request(false);
        let err = run_route(&service, "does_not_exist", &mut req);
        assert!(err.is_err());
        assert_eq!(service.cache.stats().route_entries, 0);
        assert_eq!(service.cache.stats().used_bytes, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_output_matches_uncached_across_formats_names_exports_and_pois() {
        let dir = temp_dir("formats");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            source.clone(),
            1 << 20,
        );
        let uncached = make_service(store as Arc<dyn ProfileRepository>, source, 0);

        let mut first = direct_request(true);
        first.turn_instruction_mode = Some(brouter_core::TurnInstructionMode::OsmAndStyle);
        let _ = run_route(&service, "trekking", &mut first).unwrap();
        assert_eq!(service.cache.stats().route_entries, 1);

        let variants = [
            (OutputFormat::GeoJson, None, false, false),
            (OutputFormat::Gpx, None, false, false),
            (OutputFormat::Kml, Some("My Track"), true, true),
            (OutputFormat::Csv, None, true, false),
        ];
        for (fmt, track_name, export_waypoints, export_corrected) in variants {
            let mut req = direct_request(false);
            req.turn_instruction_mode = Some(brouter_core::TurnInstructionMode::OsmAndStyle);
            req.format = fmt;
            req.track_name = track_name.map(str::to_owned);
            req.export_waypoints = export_waypoints;
            req.export_corrected_waypoints = export_corrected;
            req.pois.push(Poi {
                name: "one".into(),
                coord: RawCoord::new(188_000_000, 140_000_000),
                selev: 123,
            });
            let mut cached_req = req.clone();
            let cached = run_route(&service, "trekking", &mut cached_req).unwrap();
            let fresh = run_route(&uncached, "trekking", &mut req).unwrap();
            assert_eq!(
                cached.output.formatted, fresh.output.formatted,
                "format {fmt:?}"
            );
            assert_eq!(cached.output.file_name, fresh.output.file_name);
            assert_eq!(cached.output.mime_type, fresh.output.mime_type);
            let cached_track = cached.output.track.unwrap();
            let fresh_track = fresh.output.track.unwrap();
            assert_eq!(cached_track.name, fresh_track.name);
            assert_eq!(cached_track.export_waypoints, fresh_track.export_waypoints);
            assert_eq!(
                cached_track.export_corrected_waypoints,
                fresh_track.export_corrected_waypoints
            );
            assert_eq!(cached_track.pois.len(), fresh_track.pois.len());
        }
        // All variants reused the single cached track.
        assert_eq!(service.cache.stats().route_entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_try_lookup_returns_without_taking_a_routing_permit() {
        let dir = temp_dir("permit");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );
        let mut req = direct_request(false);
        let _ = run_route(&service, "trekking", &mut req).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let hit = runtime.block_on(async {
            service
                .lookup_route_cache("trekking", &HashMap::new(), &req)
                .await
        });
        assert!(matches!(hit, RouteCacheLookup::Hit(_)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_route_requests_share_cache_safely() {
        let dir = temp_dir("concurrent");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );
        let mut handles = Vec::new();
        for _ in 0..12 {
            let service = service.clone();
            handles.push(tokio::spawn(async move {
                let mut req = direct_request(false);
                let profile = "trekking".to_owned();
                let workers = service.workers().clone();
                let routes = service.clone();
                workers
                    .run(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10)),
                        std::future::pending(),
                        move |job| {
                            let overrides = HashMap::new();
                            routes.route(job, &profile, &overrides, &mut req)
                        },
                    )
                    .await
                    .unwrap()
                    .unwrap()
                    .output
                    .formatted
            }));
        }
        let mut outputs = Vec::new();
        for handle in handles {
            outputs.push(handle.await.unwrap());
        }
        let first = &outputs[0];
        assert!(outputs.iter().all(|o| o == first));
        let stats = service.cache_stats();
        assert!(stats.used_bytes <= stats.max_bytes);
        assert_eq!(stats.route_entries, 1);
        assert!(stats.route_hits + stats.route_misses >= 12);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn routed_job_reports_queue_wait_when_workers_are_saturated() {
        let dir = temp_dir("queue_time");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(store, source, 1 << 20);
        let workers = service.workers().clone();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::spawn({
            let workers = workers.clone();
            async move {
                workers
                    .run(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10)),
                        std::future::pending(),
                        move |_| {
                            let _ = started_tx.send(());
                            let _ = release_rx.recv();
                        },
                    )
                    .await
                    .unwrap();
            }
        });
        started_rx.await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            drop(release_tx);
        });

        let mut req = direct_request(false);
        let routed = workers
            .run(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                {
                    let service = service.clone();
                    move |job| service.route(job, "trekking", &HashMap::new(), &mut req)
                },
            )
            .await
            .unwrap()
            .unwrap();
        blocker.await.unwrap();
        assert!(
            routed.queue_time >= Duration::from_millis(50),
            "expected queue_time >= 50ms, got {:?}",
            routed.queue_time
        );
        let stats = service.cache_stats();
        // `RouteService::route` checks the cache in `prepare_lookup` and again on entry to
        // `route_with_lookup`, so a single uncached call records two misses.
        assert_eq!(stats.route_misses, 2);
        assert_eq!(stats.route_hits, 0);
        assert_eq!(stats.route_entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Debug)]
    struct GatedProfileRepo {
        inner: Arc<ProfileStore>,
        compile_calls: AtomicUsize,
        fail: AtomicBool,
        entered_tx: watch::Sender<bool>,
        gate_open: AtomicBool,
        cancelled_observed: AtomicBool,
    }

    impl GatedProfileRepo {
        fn new(inner: Arc<ProfileStore>, hold: bool) -> Self {
            let (entered_tx, _) = watch::channel(false);
            Self {
                inner,
                compile_calls: AtomicUsize::new(0),
                fail: AtomicBool::new(false),
                entered_tx,
                gate_open: AtomicBool::new(!hold),
                cancelled_observed: AtomicBool::new(false),
            }
        }

        async fn wait_entered(&self) {
            let mut rx = self.entered_tx.subscribe();
            tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|&v| v))
                .await
                .expect("leader never entered get_compiled_with_version")
                .unwrap();
        }

        fn open(&self) {
            self.gate_open.store(true, Ordering::Release);
        }
    }

    impl ProfileRepository for GatedProfileRepo {
        fn list_profiles(&self) -> Result<Vec<ProfileSummary>, ProfileStoreError> {
            self.inner.list_profiles()
        }
        fn read_source(&self, name: &str) -> Result<String, ProfileStoreError> {
            self.inner.read_source(name)
        }
        fn get_compiled(
            &self,
            name: &str,
            overrides: &HashMap<String, String>,
        ) -> Result<Arc<brouter_expressions::CompiledProfile>, ProfileStoreError> {
            self.inner.get_compiled(name, overrides)
        }
        fn source_version(
            &self,
            name: &str,
        ) -> Result<Option<ProfileSourceVersion>, ProfileStoreError> {
            ProfileRepository::source_version(&*self.inner, name)
        }
        fn get_compiled_with_version(
            &self,
            name: &str,
            overrides: &HashMap<String, String>,
        ) -> Result<
            (
                Arc<brouter_expressions::CompiledProfile>,
                Option<ProfileSourceVersion>,
            ),
            ProfileStoreError,
        > {
            self.compile_calls.fetch_add(1, Ordering::AcqRel);
            self.entered_tx.send_replace(true);
            while !self.gate_open.load(Ordering::Acquire) {
                if brouter_mapaccess::io_context::current_request_cancelled() {
                    self.cancelled_observed.store(true, Ordering::Release);
                    return Err(ProfileStoreError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            if self.fail.load(Ordering::Acquire) {
                return Err(ProfileStoreError::NotFound(name.to_owned()));
            }
            ProfileRepository::get_compiled_with_version(&*self.inner, name, overrides)
        }
        fn canonicalize_overrides(
            &self,
            name: &str,
            overrides: &HashMap<String, String>,
            expected_version: Option<&ProfileSourceVersion>,
        ) -> Vec<(String, String)> {
            ProfileRepository::canonicalize_overrides(&*self.inner, name, overrides, expected_version)
        }
        fn validate_source(&self, source: &str) -> Result<ProfileSummary, ProfileStoreError> {
            self.inner.validate_source(source)
        }
        fn save_custom(
            &self,
            existing_id: Option<&str>,
            source: &str,
            before_commit: &mut dyn FnMut() -> Result<(), ProfileStoreError>,
        ) -> Result<(String, ProfileSummary), ProfileStoreError> {
            self.inner.save_custom(existing_id, source, before_commit)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn singleflight_coalesces_12_concurrent_misses_and_formats_independently() {
        let dir = temp_dir("sf_12");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let repo = Arc::new(GatedProfileRepo::new(store, true));
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&repo) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );

        let mut handles = Vec::new();
        for i in 0..12 {
            let service = service.clone();
            handles.push(tokio::spawn(async move {
                let mut req = direct_request(i % 2 == 0);
                req.track_name = Some(format!("track_{i}"));
                let (routed, _) = service
                    .route_async(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10)),
                        std::future::pending(),
                        "trekking",
                        &HashMap::new(),
                        &req,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                (i, routed.output.mime_type, routed.output.file_name, routed.output.formatted)
            }));
        }

        // Wait until the single leader enters the worker, then let remaining followers attach.
        repo.wait_entered().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(repo.compile_calls.load(Ordering::Acquire), 1);
        assert_eq!(service.in_flight_len(), 1);
        repo.open();

        for handle in handles {
            let (i, mime, file_name, formatted) = handle.await.unwrap();
            if i % 2 == 0 {
                assert_eq!(mime, OutputFormat::GeoJson.mime_type(false));
                assert!(formatted.contains("FeatureCollection"));
            } else {
                assert_eq!(mime, OutputFormat::Gpx.mime_type(false));
                assert!(formatted.contains("<gpx"));
            }
            assert!(file_name.starts_with(&format!("track_{i}.")));
        }
        assert_eq!(repo.compile_calls.load(Ordering::Acquire), 1);
        assert_eq!(service.in_flight_len(), 0);
        assert_eq!(service.cache.stats().route_entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn singleflight_leader_cancel_keeps_follower_alive() {
        let dir = temp_dir("sf_leader_cancel");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let repo = Arc::new(GatedProfileRepo::new(store, true));
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&repo) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );

        let (leader_cancel_tx, leader_cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let leader_service = service.clone();
        let leader = tokio::spawn(async move {
            let req = direct_request(true);
            leader_service
                .route_async(
                    JobClass::Normal,
                    JobLimits::new(Duration::from_secs(10)),
                    async move {
                        let _ = leader_cancel_rx.await;
                    },
                    "trekking",
                    &HashMap::new(),
                    &req,
                )
                .await
        });

        repo.wait_entered().await;

        let follower_service = service.clone();
        let follower = tokio::spawn(async move {
            let req = direct_request(false);
            follower_service
                .route_async(
                    JobClass::Normal,
                    JobLimits::new(Duration::from_secs(10)),
                    std::future::pending(),
                    "trekking",
                    &HashMap::new(),
                    &req,
                )
                .await
        });

        // Give the follower time to attach to the in-flight entry.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(service.in_flight_len(), 1);

        // Cancel the leader while the follower is still waiting.
        let _ = leader_cancel_tx.send(());
        let leader_res = leader.await.unwrap();
        assert!(matches!(leader_res, Err(JobError::Cancelled)));

        // Wait briefly to prove the worker was NOT cancelled.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!repo.cancelled_observed.load(Ordering::Acquire));

        repo.open();
        let (follower_routed, _) = follower.await.unwrap().unwrap().unwrap();
        assert!(follower_routed.output.formatted.contains("<gpx"));
        assert_eq!(repo.compile_calls.load(Ordering::Acquire), 1);
        assert_eq!(service.in_flight_len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn singleflight_cancelling_all_callers_cancels_worker() {
        let dir = temp_dir("sf_all_cancel");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let repo = Arc::new(GatedProfileRepo::new(store, true));
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&repo) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );

        let (c1_tx, c1_rx) = tokio::sync::oneshot::channel::<()>();
        let (c2_tx, c2_rx) = tokio::sync::oneshot::channel::<()>();
        let s1 = service.clone();
        let t1 = tokio::spawn(async move {
            let req = direct_request(true);
            s1.route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                async move {
                    let _ = c1_rx.await;
                },
                "trekking",
                &HashMap::new(),
                &req,
            )
            .await
        });

        repo.wait_entered().await;

        let s2 = service.clone();
        let t2 = tokio::spawn(async move {
            let req = direct_request(false);
            s2.route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                async move {
                    let _ = c2_rx.await;
                },
                "trekking",
                &HashMap::new(),
                &req,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = c1_tx.send(());
        let _ = c2_tx.send(());
        assert!(matches!(t1.await.unwrap(), Err(JobError::Cancelled)));
        assert!(matches!(t2.await.unwrap(), Err(JobError::Cancelled)));

        let deadline = Instant::now() + Duration::from_secs(2);
        while !repo.cancelled_observed.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            repo.cancelled_observed.load(Ordering::Acquire),
            "worker must observe cancellation after all callers cancel"
        );
        assert_eq!(service.in_flight_len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn singleflight_errors_are_not_cached_and_clean_up_in_flight() {
        let dir = temp_dir("sf_err");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let repo = Arc::new(GatedProfileRepo::new(store, true));
        repo.fail.store(true, Ordering::Release);
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&repo) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );

        let mut handles = Vec::new();
        for _ in 0..4 {
            let service = service.clone();
            handles.push(tokio::spawn(async move {
                let req = direct_request(true);
                service
                    .route_async(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10)),
                        std::future::pending(),
                        "trekking",
                        &HashMap::new(),
                        &req,
                    )
                    .await
            }));
        }

        repo.wait_entered().await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        repo.open();

        for handle in handles {
            let res = handle.await.unwrap().unwrap();
            assert!(matches!(res, Err(RouteError::Profile(ProfileStoreError::NotFound(_)))));
        }
        assert_eq!(repo.compile_calls.load(Ordering::Acquire), 1);
        assert_eq!(service.in_flight_len(), 0);
        assert_eq!(service.cache.stats().route_entries, 0);

        // Subsequent request after error clears must succeed cleanly.
        repo.fail.store(false, Ordering::Release);
        let req = direct_request(true);
        let (routed, _) = service
            .route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                "trekking",
                &HashMap::new(),
                &req,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(routed.output.formatted.contains("FeatureCollection"));
        assert_eq!(service.cache.stats().route_entries, 1);
        assert_eq!(service.in_flight_len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_profile_overrides_do_not_thrash_route_cache() {
        let dir = temp_dir("canon_ov");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );
        let req = direct_request(true);

        // First request populates both base profile cache and route cache under canonical `[]`.
        let first_ov = HashMap::from([("unknown_param_0".to_owned(), "1".to_owned())]);
        let _ = service
            .route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                "trekking",
                &first_ov,
                &req,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(service.cache.stats().route_entries, 1);

        // Different unknown override keys must all hit the single cached route entry.
        for i in 1..20 {
            let ov = HashMap::from([(format!("unknown_param_{i}"), i.to_string())]);
            let lookup = service.lookup_route_cache("trekking", &ov, &req).await;
            assert!(
                matches!(lookup, RouteCacheLookup::Hit(_)),
                "unknown override {i} should hit the canonical route cache entry"
            );
        }
        assert_eq!(service.cache.stats().route_entries, 1);

        // Invalid override value must NOT hit the cached route entry.
        let invalid = HashMap::from([("unknown_param_99".to_owned(), "NaN".to_owned())]);
        let lookup = service.lookup_route_cache("trekking", &invalid, &req).await;
        assert!(matches!(lookup, RouteCacheLookup::Miss(_)));
        let err = service
            .route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                "trekking",
                &invalid,
                &req,
            )
            .await
            .unwrap();
        assert!(matches!(err, Err(RouteError::Profile(ProfileStoreError::Compile(_)))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn flight_outcome_is_visible_even_if_finished_before_subscribing() {
        let (flight, _cancel_rx) = RouteFlight::new();
        let flight = Arc::new(flight);
        let in_flight: InFlightRoutes = Arc::new(Mutex::new(HashMap::new()));
        let key = crate::route_cache::test_route_key("trekking", 0);
        in_flight.lock().unwrap().insert(key.clone(), Arc::clone(&flight));

        let cleanup = FlightCleanup {
            in_flight: Arc::clone(&in_flight),
            key,
            flight: Arc::clone(&flight),
            finished: false,
        };
        // Complete before any receiver has called `subscribe()`.
        cleanup.finish(RouteFlightOutcome::Cancelled);
        assert!(in_flight.lock().unwrap().is_empty());

        let mut rx = flight.outcome_tx.subscribe();
        let got = tokio::time::timeout(Duration::from_secs(1), rx.wait_for(Option::is_some))
            .await
            .expect("late subscriber must see stored outcome immediately")
            .unwrap()
            .clone();
        assert!(matches!(got, Some(RouteFlightOutcome::Cancelled)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn follower_retries_with_remaining_queue_budget_after_leader_queue_timeout() {
        let dir = temp_dir("sf_queue_retry");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let workers = WorkerPool::with_express_permits(1, 0);
        let service = RouteService::new(
            source,
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            workers.clone(),
            Duration::from_secs(10),
        )
        .with_route_cache_bytes(1 << 20);

        // Occupy the sole worker for 650 ms (longer than the 500 ms queue limit).
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = workers
                .run(
                    JobClass::Normal,
                    JobLimits::new(Duration::from_secs(10)),
                    std::future::pending(),
                    move |_| {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                    },
                )
                .await;
        });
        started_rx.await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(650)).await;
            drop(release_tx);
        });

        let req = direct_request(true);
        let leader = tokio::spawn({
            let service = service.clone();
            let req = req.clone();
            async move {
                service
                    .route_async(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10))
                            .with_max_queue_wait(Duration::from_millis(500)),
                        std::future::pending(),
                        "trekking",
                        &HashMap::new(),
                        &req,
                    )
                    .await
            }
        });

        // Follower joins 350 ms later with its own 500 ms queue budget (expires at ~850 ms).
        tokio::time::sleep(Duration::from_millis(350)).await;
        let follower = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .route_async(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10))
                            .with_max_queue_wait(Duration::from_millis(500)),
                        std::future::pending(),
                        "trekking",
                        &HashMap::new(),
                        &req,
                    )
                    .await
            }
        });

        assert!(matches!(
            leader.await.unwrap(),
            Err(JobError::QueueTimeout(_))
        ));
        let (routed, _) = follower
            .await
            .unwrap()
            .expect("follower must retry with remaining queue budget and succeed")
            .unwrap();
        assert!(routed.output.formatted.contains("FeatureCollection"));
        assert_eq!(service.in_flight_len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn zero_queue_wait_request_never_joins_existing_queued_flight() {
        let dir = temp_dir("sf_preview_skip");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let workers = WorkerPool::with_express_permits(1, 0);
        let service = RouteService::new(
            source,
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            workers.clone(),
            Duration::from_secs(10),
        )
        .with_route_cache_bytes(1 << 20);

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = workers
                .run(
                    JobClass::Normal,
                    JobLimits::new(Duration::from_secs(10)),
                    std::future::pending(),
                    move |_| {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                    },
                )
                .await;
        });
        started_rx.await.unwrap();

        let req = direct_request(true);
        let queued = tokio::spawn({
            let service = service.clone();
            let req = req.clone();
            async move {
                service
                    .route_async(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10)),
                        std::future::pending(),
                        "trekking",
                        &HashMap::new(),
                        &req,
                    )
                    .await
            }
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while service.in_flight_len() == 0 && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(service.in_flight_len(), 1);

        let preview_started = Instant::now();
        let preview_res = service
            .route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)).with_max_queue_wait(Duration::ZERO),
                std::future::pending(),
                "trekking",
                &HashMap::new(),
                &req,
            )
            .await;
        assert!(
            matches!(preview_res, Err(JobError::QueueTimeout(d)) if d.is_zero()),
            "preview must fail fast instead of waiting on queued flight, got {preview_res:?}"
        );
        assert!(preview_started.elapsed() < Duration::from_millis(200));

        drop(release_tx);
        let _ = queued.await.unwrap().unwrap().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn version_change_before_compile_still_returns_finished_route() {
        let dir = temp_dir("sf_ver_change");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let repo = Arc::new(VersionChangingRepo {
            inner: store,
            source_calls: AtomicUsize::new(0),
        });
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(repo as Arc<dyn ProfileRepository>, source, 1 << 20);
        let req = direct_request(true);

        let (routed, _) = service
            .route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_secs(10)),
                std::future::pending(),
                "trekking",
                &HashMap::new(),
                &req,
            )
            .await
            .expect("version change before compile must not return Cancelled")
            .unwrap();
        assert!(routed.output.formatted.contains("FeatureCollection"));
        assert_eq!(service.cache.stats().route_entries, 0);
        assert_eq!(service.in_flight_len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn follower_timings_never_exceed_follower_elapsed() {
        let dir = temp_dir("sf_timing");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let repo = Arc::new(GatedProfileRepo::new(store, true));
        let source = Arc::new(RevisionedSource::new(1));
        let service = make_service(
            Arc::clone(&repo) as Arc<dyn ProfileRepository>,
            source,
            1 << 20,
        );
        let req = direct_request(true);

        let leader = tokio::spawn({
            let service = service.clone();
            let req = req.clone();
            async move {
                service
                    .route_async(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10)),
                        std::future::pending(),
                        "trekking",
                        &HashMap::new(),
                        &req,
                    )
                    .await
            }
        });
        repo.wait_entered().await;
        // Let the leader sit inside the worker before the follower joins.
        tokio::time::sleep(Duration::from_millis(120)).await;

        let follower_start = Instant::now();
        let follower = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .route_async(
                        JobClass::Normal,
                        JobLimits::new(Duration::from_secs(10)),
                        std::future::pending(),
                        "trekking",
                        &HashMap::new(),
                        &req,
                    )
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        repo.open();

        let _ = leader.await.unwrap().unwrap().unwrap();
        let (follower_routed, follower_queue) = follower.await.unwrap().unwrap().unwrap();
        let follower_elapsed = follower_start.elapsed();
        assert!(
            follower_queue <= follower_elapsed,
            "queue_time {follower_queue:?} > follower_elapsed {follower_elapsed:?}"
        );
        assert!(
            follower_queue + follower_routed.profile_time + follower_routed.route_time
                <= follower_elapsed,
            "sum {:?} > follower_elapsed {:?}",
            follower_queue + follower_routed.profile_time + follower_routed.route_time,
            follower_elapsed
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unadmitted_deadline_with_full_queue_budget_returns_queue_timeout() {
        let dir = temp_dir("sf_qtimeout_race");
        let (lookups, profiles_dir) = copy_base_profile(&dir, "trekking");
        let store = Arc::new(ProfileStore::new(&lookups, &profiles_dir, None, None).unwrap());
        let source = Arc::new(RevisionedSource::new(1));
        let workers = WorkerPool::with_express_permits(1, 0);
        let service = RouteService::new(
            source,
            Arc::clone(&store) as Arc<dyn ProfileRepository>,
            workers.clone(),
            Duration::from_millis(60),
        )
        .with_route_cache_bytes(1 << 20);

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = workers
                .run(
                    JobClass::Normal,
                    JobLimits::new(Duration::from_secs(10)),
                    std::future::pending(),
                    move |_| {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                    },
                )
                .await;
        });
        started_rx.await.unwrap();

        let req = direct_request(true);
        let res = service
            .route_async(
                JobClass::Normal,
                JobLimits::new(Duration::from_millis(60)),
                std::future::pending(),
                "trekking",
                &HashMap::new(),
                &req,
            )
            .await;
        assert!(
            matches!(res, Err(JobError::QueueTimeout(_))),
            "expected QueueTimeout when unadmitted at deadline with max_queue_wait >= timeout, got {res:?}"
        );
        drop(release_tx);
        let _ = fs::remove_dir_all(&dir);
    }
}

//! Route execution shared by every front end.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use brouter_core::{
    OutputFormat, PointInfo, RouteOutput, RoutingEngine, RoutingError, RoutingRequest,
    TurnInstructionMode, format_track,
};
use brouter_mapaccess::SegmentSource;
use brouter_util::RawCoord;
use thiserror::Error;

use crate::profiles::ProfileStoreError;
use crate::repository::ProfileRepository;
use crate::route_cache::{
    CachedRoute, DEFAULT_ROUTE_CACHE_BYTES, LegCacheNamespace, RouteBaseKey, RouteCache,
    ServiceRoutingCache, build_route_base_key, request_uses_route_cache,
};
use crate::worker::{JobContext, JobLimits, WorkerPool};

const MAX_QUEUE_WAIT: Duration = Duration::from_secs(15);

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
        }
    }

    /// Replaces the finished-route cache budget in bytes (`0` disables caching).
    #[must_use]
    pub fn with_route_cache_bytes(mut self, max_bytes: usize) -> Self {
        self.cache = Arc::new(RouteCache::new(max_bytes));
        self
    }

    pub fn route_cache_bytes(&self) -> usize {
        self.cache.max_bytes()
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
            RouteCacheLookup::Hit(routed) => Ok(routed),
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
            && let Some(routed) = self.lookup_cached_blocking(profile, req, base)
        {
            return Ok(routed);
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
        let store_base = lookup
            .base
            .filter(|base| profile_version.as_ref().is_some_and(|v| base.profile_version() == v));
        let mut engine = RoutingEngine::new(Arc::clone(&self.segments), Arc::clone(&compiled));
        if let Some(helper) = self.workers.leg_helper() {
            engine = engine.with_leg_helper(helper);
        }
        let mut leg_cache = None;
        if let Some(base) = &store_base {
            let namespace = LegCacheNamespace::new(
                profile,
                overrides,
                base.profile_version().clone(),
                base.segment_revision(),
            );
            let cache = Arc::new(ServiceRoutingCache::new(Arc::clone(&self.cache), namespace));
            engine = engine.with_route_cache(Arc::clone(&cache) as Arc<dyn brouter_core::RoutingCache>);
            leg_cache = Some(cache);
        }

        req.timeout_ms = Some(millis(job.remaining()).max(1));
        let started = Instant::now();
        let (output, computed_refs) = if let Some(base) = &store_base {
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

        if let Some(base) = &store_base
            && !job.is_cancelled()
            && !job.remaining().is_zero()
        {
            self.store_result(profile, &output, computed_refs, base, req, &compiled);
            if let Some(legs) = &leg_cache
                && self.versions_match(profile, base)
            {
                legs.commit();
            }
        }

        Ok(RoutedJob {
            output,
            profile_time,
            route_time,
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
        Ok(Some(build_route_base_key(
            profile,
            overrides,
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
        let route_key = base.route_key(req.alternative_idx);
        let cached = self.cache.get_route(&route_key)?;
        let started = Instant::now();
        let output = cached_output(&cached, req);
        // Close the race with a profile edit/upload or segment replacement while formatting.
        if !self.versions_match(profile, base) {
            return None;
        }
        Some(RoutedJob {
            output,
            profile_time: Duration::ZERO,
            route_time: started.elapsed(),
        })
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

    fn store_result(
        &self,
        profile: &str,
        output: &RouteOutput,
        computed_refs: Option<brouter_core::AltRefCache>,
        base: &RouteBaseKey,
        req: &RoutingRequest,
        compiled: &Arc<brouter_expressions::CompiledProfile>,
    ) {
        if !self.versions_match(profile, base) {
            return;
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
        let Some(track) = &output.track else {
            return;
        };
        let cached = CachedRoute {
            track: track.clone(),
            profile_name: compiled.name.clone(),
            turn_instruction_mode: turn_instruction_mode_of(track),
            alt_target: req.alternative_idx.min(3),
        };
        self.cache
            .insert_route(base.route_key(req.alternative_idx), cached);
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
        let stats = service.cache.stats();
        assert!(stats.used_bytes <= stats.max_bytes);
        assert_eq!(stats.route_entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }
}

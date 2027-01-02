//! Multi-threaded `brouter-service` concurrency, cache-contention, duplicate-burst, and
//! express-lane isolation benchmark.
//!
//! Exercises the real `RouteService` + `WorkerPool` + `RouteCache` + `ProfileStore` +
//! `SegmentSource` stack without HTTP serialization overhead.
//!
//! By default (`--synthetic`), it builds the deterministic 4-tile synthetic world from
//! `tests/routing_harness/world.rs` in memory so no map downloads are required. Pass
//! `--segments <dir>` to run against real `.rd5` tiles.
//!
//! Example usage:
//! ```bash
//! cargo run --release -p brouter-server --example service_bench -- \
//!   --json-out /tmp/service-bench.json --markdown-out /tmp/service-bench.md
//! ```

#[path = "../tests/routing_harness/cases.rs"]
mod cases;
#[path = "../tests/routing_harness/world.rs"]
mod world;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use brouter_core::{OutputFormat, RoutingRequest, WaypointInput};
use brouter_expressions::{CompiledProfile, LookupMetadata};
use brouter_mapaccess::{
    FileSegmentSource, MemorySegmentSource, Result as MapResult, SegmentBounds, SegmentReader,
    SegmentSource,
};
use brouter_server::ProfileStore;
use brouter_server::bench_stats::LatencyStats;
use brouter_server::params::parse_route_params;
use brouter_service::{
    JobClass, ProfileRepository, ProfileSourceVersion, ProfileStoreError, ProfileSummary,
    RouteCacheLookup, RouteCacheStats, RouteService, WorkerPool, classify_route_request,
};
use brouter_util::{RawCoord, distance};
use clap::Parser;
use serde::{Deserialize, Serialize};
use tokio::sync::Barrier;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const REPORT_SCHEMA_VERSION: u32 = 1;
const DEFAULT_ROUTE_CACHE_BYTES: usize = 64 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Parser)]
#[command(
    name = "service_bench",
    about = "Multi-threaded brouter-service concurrency, cache-contention, and express-lane benchmark"
)]
struct Cli {
    /// Use the deterministic synthetic in-memory world (default when --segments is omitted).
    #[arg(long)]
    synthetic: bool,

    /// Optional directory containing real .rd5 segment files.
    #[arg(long)]
    segments: Option<PathBuf>,

    /// Directory containing lookups.dat and .brf profiles.
    #[arg(long, default_value = "fixtures/profiles2")]
    profiles: PathBuf,

    /// Route suite JSON used for request selection when --segments is set.
    #[arg(long, default_value = "fixtures/route-suite/routes.json")]
    suite: PathBuf,

    /// Scenario to run: all, scaling_uncached, scaling_route_cache_hot, mixed_hit_miss_evict,
    /// duplicate_burst_cold, or express_lane_isolation.
    #[arg(long, default_value = "all")]
    scenario: String,

    /// Comma-separated thread/worker counts for scaling scenarios.
    #[arg(long, default_value = "1,2,4")]
    threads: String,

    /// Optional iteration count override per workload (scaled per scenario when omitted).
    #[arg(long)]
    iterations: Option<usize>,

    /// Number of simultaneous identical cold requests for duplicate_burst_cold.
    #[arg(long, default_value_t = 16)]
    burst: usize,

    /// Write JSON report to this path.
    #[arg(long)]
    json_out: Option<PathBuf>,

    /// Write Markdown report to this path.
    #[arg(long)]
    markdown_out: Option<PathBuf>,

    /// Compare results against a previously saved JSON report.
    #[arg(long)]
    compare_baseline: Option<PathBuf>,
}

/// Wraps [`MemorySegmentSource`] with a stable segment revision so `RouteCache` activates in
/// synthetic mode without cloning the bounds slice on every lookup.
#[derive(Debug)]
struct RevisionedMemorySource {
    inner: MemorySegmentSource,
    bounds: Arc<[SegmentBounds]>,
    revision: u64,
}

impl RevisionedMemorySource {
    fn new(inner: MemorySegmentSource, revision: u64) -> Self {
        let bounds = Arc::from(inner.list_segments());
        Self {
            inner,
            bounds,
            revision,
        }
    }
}

impl SegmentSource for RevisionedMemorySource {
    fn open_segment(&self, base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        self.inner.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.bounds.to_vec()
    }

    fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
        (Arc::clone(&self.bounds), Some(self.revision))
    }
}

/// Counts `get_compiled_with_version` calls, which happen once per real routing-engine
/// execution after a cache miss.
#[derive(Debug)]
struct CountingProfiles {
    inner: Arc<ProfileStore>,
    engine_executions: AtomicU64,
}

impl CountingProfiles {
    fn new(inner: Arc<ProfileStore>) -> Self {
        Self {
            inner,
            engine_executions: AtomicU64::new(0),
        }
    }

    fn executions(&self) -> u64 {
        self.engine_executions.load(Ordering::Relaxed)
    }
}

impl ProfileRepository for CountingProfiles {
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
    ) -> Result<Arc<CompiledProfile>, ProfileStoreError> {
        self.inner.get_compiled(name, overrides)
    }

    fn source_version(&self, name: &str) -> Result<Option<ProfileSourceVersion>, ProfileStoreError> {
        self.inner.source_version(name)
    }

    fn get_compiled_with_version(
        &self,
        name: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<(Arc<CompiledProfile>, Option<ProfileSourceVersion>), ProfileStoreError> {
        self.engine_executions.fetch_add(1, Ordering::Relaxed);
        self.inner.get_compiled_with_version(name, overrides)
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

#[derive(Debug, Clone)]
struct BenchRoute {
    profile: String,
    overrides: HashMap<String, String>,
    request: RoutingRequest,
}

#[derive(Debug)]
struct Workload {
    mode: String,
    distinct_routes: Vec<BenchRoute>,
    express_routes: Vec<BenchRoute>,
    heavy_routes: Vec<BenchRoute>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScenarioResult {
    scenario: String,
    threads: usize,
    requests: usize,
    wall_ms: f64,
    throughput_req_s: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    speedup_vs_1t: Option<f64>,
    queue_wait_p95_ms: f64,
    route_cache_hits: u64,
    route_cache_misses: u64,
    route_cache_hit_rate_pct: f64,
    route_cache_evictions: u64,
    route_cache_compactions: u64,
    engine_executions: u64,
    coalescing_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchReport {
    schema_version: u32,
    mode: String,
    threads: Vec<usize>,
    burst: usize,
    results: Vec<ScenarioResult>,
}

#[derive(Debug, Deserialize)]
struct SuiteFile {
    routes: Vec<SuiteRoute>,
}

#[derive(Debug, Deserialize)]
struct SuiteRoute {
    params: HashMap<String, String>,
}

#[derive(Debug, Clone, Copy)]
struct StatsDelta {
    route_hits: u64,
    route_misses: u64,
    evictions: u64,
    compactions: u64,
}

impl StatsDelta {
    fn between(before: RouteCacheStats, after: RouteCacheStats) -> Self {
        Self {
            route_hits: after.route_hits.saturating_sub(before.route_hits),
            route_misses: after.route_misses.saturating_sub(before.route_misses),
            evictions: after.evictions.saturating_sub(before.evictions),
            compactions: after.compactions.saturating_sub(before.compactions),
        }
    }

    fn hit_rate_pct(self) -> f64 {
        let total = self.route_hits + self.route_misses;
        if total == 0 {
            0.0
        } else {
            self.route_hits as f64 * 100.0 / total as f64
        }
    }
}

fn parse_threads(spec: &str) -> Result<Vec<usize>, String> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let n: usize = trimmed
            .parse()
            .map_err(|_| format!("invalid thread count '{trimmed}'"))?;
        if n == 0 {
            return Err("thread count must be >= 1".to_owned());
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    if out.is_empty() {
        return Err("at least one thread count is required".to_owned());
    }
    Ok(out)
}

fn build_synthetic_workload(profiles_dir: &Path) -> (Arc<dyn SegmentSource>, Workload) {
    let lookups = LookupMetadata::from_file(profiles_dir.join("lookups.dat"))
        .expect("load lookups.dat for synthetic world");
    let region = world::World::build(7);
    let source: Arc<dyn SegmentSource> = Arc::new(RevisionedMemorySource::new(
        world::memory_source(&region.encode(&lookups)),
        1,
    ));

    // Connected nodes close to the center for guaranteed routable endpoints.
    let main_nodes: Vec<RawCoord> = region
        .nodes
        .iter()
        .map(|n| n.coord)
        .filter(|c| (c.ilon - world::CENTER.ilon).abs() < world::MAIN_NETWORK)
        .collect();
    let mut rng = world::Rng::new(0x5EED_BECA_2027);

    let make_route = |profile: &str, pts: Vec<RawCoord>, skip_format: bool| -> BenchRoute {
        let waypoints = pts
            .into_iter()
            .enumerate()
            .map(|(i, c)| WaypointInput::from_coord(format!("w{i}"), c))
            .collect();
        let mut request = RoutingRequest::new(waypoints);
        request.format = OutputFormat::GeoJson;
        request.skip_format = skip_format;
        BenchRoute {
            profile: profile.to_owned(),
            overrides: HashMap::new(),
            request,
        }
    };

    // Distinct point-to-point routes spanning short to medium distance.
    let mut distinct_routes = Vec::with_capacity(256);
    for i in 0..256 {
        let a = main_nodes[rng.index(main_nodes.len())];
        let mut b = main_nodes[rng.index(main_nodes.len())];
        let mut tries = 0;
        while distance(a.ilon, a.ilat, b.ilon, b.ilat) < 2_500.0 && tries < 16 {
            b = main_nodes[rng.index(main_nodes.len())];
            tries += 1;
        }
        let profile = if i % 4 == 0 { "fastbike" } else { "trekking" };
        distinct_routes.push(make_route(profile, vec![a, b], false));
    }

    // Express-classified short routes (< 5 km beeline).
    let mut express_routes = Vec::with_capacity(64);
    while express_routes.len() < 64 {
        let a = main_nodes[rng.index(main_nodes.len())];
        let b = main_nodes[rng.index(main_nodes.len())];
        let dist_m = distance(a.ilon, a.ilat, b.ilon, b.ilat);
        if (600.0..4_200.0).contains(&dist_m) {
            let route = make_route("trekking", vec![a, b], false);
            if classify_route_request(&route.request) == JobClass::Express {
                express_routes.push(route);
            }
        }
    }

    // Heavy multi-stop routes (6-8 waypoints across the full synthetic network) that stay on
    // the normal lane and keep worker permits busy during express_lane_isolation.
    let mut heavy_routes = Vec::with_capacity(32);
    for _ in 0..32 {
        let pts: Vec<RawCoord> = (0..7)
            .map(|_| main_nodes[rng.index(main_nodes.len())])
            .collect();
        heavy_routes.push(make_route("trekking", pts, false));
    }

    // Ensure the synthetic world cases module stays linked cleanly.
    let _ = cases::PROFILES.len();

    (
        source,
        Workload {
            mode: "synthetic".to_owned(),
            distinct_routes,
            express_routes,
            heavy_routes,
        },
    )
}

fn build_file_workload(segments_dir: &Path, suite_path: &Path) -> (Arc<dyn SegmentSource>, Workload) {
    let source: Arc<dyn SegmentSource> = Arc::new(FileSegmentSource::new(segments_dir));
    let raw = fs::read_to_string(suite_path)
        .unwrap_or_else(|e| panic!("failed to read suite {}: {e}", suite_path.display()));
    let suite: SuiteFile = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse suite {}: {e}", suite_path.display()));

    let mut distinct_routes = Vec::new();
    let mut express_routes = Vec::new();
    let mut heavy_routes = Vec::new();
    for entry in suite.routes {
        let Ok(parsed) = parse_route_params(&entry.params) else {
            continue;
        };
        if parsed.request.waypoints.len() < 2 {
            continue;
        }
        let route = BenchRoute {
            profile: parsed.profile,
            overrides: parsed.profile_overrides,
            request: parsed.request,
        };
        if classify_route_request(&route.request) == JobClass::Express {
            if express_routes.len() < 64 {
                express_routes.push(route.clone());
            }
        } else if heavy_routes.len() < 32 {
            heavy_routes.push(route.clone());
        }
        if distinct_routes.len() < 256 {
            distinct_routes.push(route);
        }
    }
    if distinct_routes.is_empty() {
        panic!("no usable routes found in {}", suite_path.display());
    }
    if express_routes.is_empty() {
        express_routes = distinct_routes.iter().take(16).cloned().collect();
    }
    if heavy_routes.is_empty() {
        heavy_routes = distinct_routes.iter().take(16).cloned().collect();
    }

    (
        source,
        Workload {
            mode: format!("segments:{}", segments_dir.display()),
            distinct_routes,
            express_routes,
            heavy_routes,
        },
    )
}

fn new_service(
    source: &Arc<dyn SegmentSource>,
    profiles: &Arc<CountingProfiles>,
    workers: usize,
    express_permits: usize,
    cache_bytes: usize,
) -> RouteService {
    RouteService::new(
        Arc::clone(source),
        Arc::clone(profiles) as Arc<dyn ProfileRepository>,
        WorkerPool::with_express_permits(workers, express_permits),
        REQUEST_TIMEOUT,
    )
    .with_route_cache_bytes(cache_bytes)
}

async fn execute_request(
    service: &RouteService,
    route: &BenchRoute,
    class: JobClass,
    use_lookup_precheck: bool,
) -> (f64, f64, bool) {
    let started = Instant::now();
    let lookup = if use_lookup_precheck {
        match service
            .lookup_route_cache(&route.profile, &route.overrides, &route.request)
            .await
        {
            RouteCacheLookup::Hit(_) => {
                return (started.elapsed().as_secs_f64() * 1_000.0, 0.0, true);
            }
            RouteCacheLookup::Miss(lookup) => Some(lookup),
        }
    } else {
        None
    };

    let service_clone = service.clone();
    let profile = route.profile.clone();
    let overrides = route.overrides.clone();
    let mut req = route.request.clone();
    let res = service
        .workers()
        .run(
            class,
            service.job_limits(started.elapsed()),
            std::future::pending(),
            move |job| match lookup {
                Some(l) => service_clone.route_with_lookup(job, &profile, &overrides, &mut req, l),
                None => service_clone.route(job, &profile, &overrides, &mut req),
            },
        )
        .await;
    let total_ms = started.elapsed().as_secs_f64() * 1_000.0;
    match res {
        Ok(Ok(routed)) => (total_ms, routed.queue_time.as_secs_f64() * 1_000.0, true),
        _ => (total_ms, 0.0, false),
    }
}

fn build_runtime(worker_threads: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads.max(2))
        .max_blocking_threads(worker_threads.max(4) + 16)
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    brouter_server::bench_stats::quantile(&sorted, p)
}

struct ScenarioRun<'a> {
    scenario: &'a str,
    threads: usize,
    latencies_ms: &'a [f64],
    queue_waits_ms: &'a [f64],
    wall: Duration,
    delta: StatsDelta,
    engine_executions: u64,
    coalescing_ratio: Option<f64>,
    baseline_tps: Option<f64>,
    notes: Option<String>,
}

fn summarize_scenario(run: ScenarioRun<'_>) -> ScenarioResult {
    let stats = LatencyStats::from_samples(run.latencies_ms, run.latencies_ms.len(), 0, 0.0);
    let wall_ms = run.wall.as_secs_f64() * 1_000.0;
    let throughput_req_s = if wall_ms > 0.0 {
        run.latencies_ms.len() as f64 / (wall_ms / 1_000.0)
    } else {
        0.0
    };
    let speedup_vs_1t = run
        .baseline_tps
        .map(|b| if b > 0.0 { throughput_req_s / b } else { 0.0 });
    ScenarioResult {
        scenario: run.scenario.to_owned(),
        threads: run.threads,
        requests: run.latencies_ms.len(),
        wall_ms,
        throughput_req_s,
        p50_ms: stats.p50_ms,
        p95_ms: stats.p95_ms,
        p99_ms: stats.p99_ms,
        max_ms: stats.max_ms,
        speedup_vs_1t,
        queue_wait_p95_ms: percentile_ms(run.queue_waits_ms, 0.95),
        route_cache_hits: run.delta.route_hits,
        route_cache_misses: run.delta.route_misses,
        route_cache_hit_rate_pct: run.delta.hit_rate_pct(),
        route_cache_evictions: run.delta.evictions,
        route_cache_compactions: run.delta.compactions,
        engine_executions: run.engine_executions,
        coalescing_ratio: run.coalescing_ratio,
        notes: run.notes,
    }
}

/// 1. Distinct routes across thread counts with `route_cache_bytes = 0`.
fn run_scaling_uncached(
    source: &Arc<dyn SegmentSource>,
    profiles_store: &Arc<ProfileStore>,
    workload: &Workload,
    threads_list: &[usize],
    iters_override: Option<usize>,
) -> Vec<ScenarioResult> {
    let total_requests = iters_override.unwrap_or(48);
    let routes: Vec<BenchRoute> = workload
        .distinct_routes
        .iter()
        .take(total_requests.min(workload.distinct_routes.len()))
        .cloned()
        .collect();
    let mut results = Vec::new();
    let mut baseline_tps = None;

    for &threads in threads_list {
        let rt = build_runtime(threads);
        let profiles = Arc::new(CountingProfiles::new(Arc::clone(profiles_store)));
        let service = new_service(source, &profiles, threads, 0, 0);

        // Warm profile compilation once so scaling measures routing, not initial .brf compile.
        let warmup_route = routes[0].clone();
        rt.block_on(execute_request(&service, &warmup_route, JobClass::Normal, false));

        let before = service.cache_stats();
        let exec_before = profiles.executions();
        let wall_start = Instant::now();
        let (latencies, queues) = rt.block_on(async {
            let mut handles = Vec::with_capacity(threads);
            for worker_id in 0..threads {
                let service = service.clone();
                let routes = routes.clone();
                handles.push(tokio::spawn(async move {
                    let mut lat = Vec::new();
                    let mut q = Vec::new();
                    for idx in (worker_id..total_requests).step_by(threads) {
                        let r = &routes[idx % routes.len()];
                        let (ms, qms, ok) =
                            execute_request(&service, r, JobClass::Normal, false).await;
                        if ok {
                            lat.push(ms);
                            q.push(qms);
                        }
                    }
                    (lat, q)
                }));
            }
            let mut all_lat = Vec::with_capacity(total_requests);
            let mut all_q = Vec::with_capacity(total_requests);
            for h in handles {
                let (l, q) = h.await.expect("worker task");
                all_lat.extend(l);
                all_q.extend(q);
            }
            (all_lat, all_q)
        });
        let wall = wall_start.elapsed();
        let delta = StatsDelta::between(before, service.cache_stats());
        let execs = profiles.executions().saturating_sub(exec_before);
        let res = summarize_scenario(ScenarioRun {
            scenario: "scaling_uncached",
            threads,
            latencies_ms: &latencies,
            queue_waits_ms: &queues,
            wall,
            delta,
            engine_executions: execs,
            coalescing_ratio: None,
            baseline_tps,
            notes: None,
        });
        if threads == threads_list[0] {
            baseline_tps = Some(res.throughput_req_s);
        }
        results.push(res);
    }
    results
}

/// 2. Hot working set of routes across concurrent callers with warm `RouteCache`.
fn run_scaling_route_cache_hot(
    source: &Arc<dyn SegmentSource>,
    profiles_store: &Arc<ProfileStore>,
    workload: &Workload,
    threads_list: &[usize],
    iters_override: Option<usize>,
) -> Vec<ScenarioResult> {
    let hot_count = 8.min(workload.distinct_routes.len());
    let hot_routes: Vec<BenchRoute> = workload
        .distinct_routes
        .iter()
        .take(hot_count)
        .cloned()
        .collect();
    let total_requests = iters_override.unwrap_or(600);
    let mut results = Vec::new();
    let mut baseline_tps = None;

    for &threads in threads_list {
        let rt = build_runtime(threads);
        let profiles = Arc::new(CountingProfiles::new(Arc::clone(profiles_store)));
        let service = new_service(source, &profiles, threads, 1, DEFAULT_ROUTE_CACHE_BYTES);

        // Pre-warm every hot route into RouteCache.
        rt.block_on(async {
            for r in &hot_routes {
                let (_, _, ok) = execute_request(&service, r, JobClass::Normal, true).await;
                assert!(ok, "warmup route failed");
            }
        });

        let before = service.cache_stats();
        let exec_before = profiles.executions();
        let wall_start = Instant::now();
        let (latencies, queues) = rt.block_on(async {
            let mut handles = Vec::with_capacity(threads);
            for worker_id in 0..threads {
                let service = service.clone();
                let hot_routes = hot_routes.clone();
                handles.push(tokio::spawn(async move {
                    let mut lat = Vec::new();
                    let mut q = Vec::new();
                    for idx in (worker_id..total_requests).step_by(threads) {
                        let r = &hot_routes[idx % hot_routes.len()];
                        let (ms, qms, ok) =
                            execute_request(&service, r, JobClass::Normal, true).await;
                        if ok {
                            lat.push(ms);
                            q.push(qms);
                        }
                    }
                    (lat, q)
                }));
            }
            let mut all_lat = Vec::with_capacity(total_requests);
            let mut all_q = Vec::with_capacity(total_requests);
            for h in handles {
                let (l, q) = h.await.expect("worker task");
                all_lat.extend(l);
                all_q.extend(q);
            }
            (all_lat, all_q)
        });
        let wall = wall_start.elapsed();
        let delta = StatsDelta::between(before, service.cache_stats());
        let execs = profiles.executions().saturating_sub(exec_before);
        let res = summarize_scenario(ScenarioRun {
            scenario: "scaling_route_cache_hot",
            threads,
            latencies_ms: &latencies,
            queue_waits_ms: &queues,
            wall,
            delta,
            engine_executions: execs,
            coalescing_ratio: None,
            baseline_tps,
            notes: None,
        });
        if threads == threads_list[0] {
            baseline_tps = Some(res.throughput_req_s);
        }
        results.push(res);
    }
    results
}

/// 3. 70% hot / 30% unique uncached routes with a tight byte budget forcing eviction & compaction.
fn run_mixed_hit_miss_evict(
    source: &Arc<dyn SegmentSource>,
    profiles_store: &Arc<ProfileStore>,
    workload: &Workload,
    threads: usize,
    iters_override: Option<usize>,
) -> ScenarioResult {
    let total_requests = iters_override.unwrap_or(100);
    let hot_routes: Vec<BenchRoute> = workload
        .distinct_routes
        .iter()
        .take(6.min(workload.distinct_routes.len()))
        .cloned()
        .collect();
    let cold_routes: Vec<BenchRoute> = workload
        .distinct_routes
        .iter()
        .skip(hot_routes.len())
        .cloned()
        .collect();
    let rt = build_runtime(threads);

    // Measure average cached route footprint on a generous probe cache so the tight budget
    // reliably fits individual entries (< budget/4) while still forcing steady evictions.
    let probe_profiles = Arc::new(CountingProfiles::new(Arc::clone(profiles_store)));
    let probe = new_service(source, &probe_profiles, 1, 0, DEFAULT_ROUTE_CACHE_BYTES);
    rt.block_on(async {
        for r in &hot_routes {
            execute_request(&probe, r, JobClass::Normal, true).await;
        }
    });
    let probe_stats = probe.cache_stats();
    let avg_bytes = probe_stats
        .used_bytes
        .checked_div(probe_stats.route_entries)
        .unwrap_or(64 * 1024);
    let tight_budget = avg_bytes.saturating_mul(6).max(64 * 1024);

    let profiles = Arc::new(CountingProfiles::new(Arc::clone(profiles_store)));
    let service = new_service(source, &profiles, threads, 1, tight_budget);
    rt.block_on(async {
        for r in &hot_routes {
            execute_request(&service, r, JobClass::Normal, true).await;
        }
    });

    let before = service.cache_stats();
    let exec_before = profiles.executions();
    let wall_start = Instant::now();
    let (latencies, queues) = rt.block_on(async {
        let mut handles = Vec::with_capacity(threads);
        for worker_id in 0..threads {
            let service = service.clone();
            let hot = hot_routes.clone();
            let cold = cold_routes.clone();
            handles.push(tokio::spawn(async move {
                let mut lat = Vec::new();
                let mut q = Vec::new();
                for idx in (worker_id..total_requests).step_by(threads) {
                    let route = if idx % 10 < 7 {
                        &hot[idx % hot.len()]
                    } else {
                        &cold[(idx / 10 + idx) % cold.len()]
                    };
                    let (ms, qms, ok) =
                        execute_request(&service, route, JobClass::Normal, true).await;
                    if ok {
                        lat.push(ms);
                        q.push(qms);
                    }
                }
                (lat, q)
            }));
        }
        let mut all_lat = Vec::with_capacity(total_requests);
        let mut all_q = Vec::with_capacity(total_requests);
        for h in handles {
            let (l, q) = h.await.expect("worker task");
            all_lat.extend(l);
            all_q.extend(q);
        }
        (all_lat, all_q)
    });
    let wall = wall_start.elapsed();
    let delta = StatsDelta::between(before, service.cache_stats());
    let execs = profiles.executions().saturating_sub(exec_before);
    summarize_scenario(ScenarioRun {
        scenario: "mixed_hit_miss_evict",
        threads,
        latencies_ms: &latencies,
        queue_waits_ms: &queues,
        wall,
        delta,
        engine_executions: execs,
        coalescing_ratio: None,
        baseline_tps: None,
        notes: Some(format!("tight_budget={}KiB", tight_budget / 1024)),
    })
}

/// 4. Barrier-released burst of `K` identical uncached requests against a cold cache.
fn run_duplicate_burst_cold(
    source: &Arc<dyn SegmentSource>,
    profiles_store: &Arc<ProfileStore>,
    workload: &Workload,
    threads: usize,
    burst: usize,
) -> ScenarioResult {
    let target = workload
        .heavy_routes
        .first()
        .or_else(|| workload.distinct_routes.first())
        .expect("at least one route")
        .clone();
    let rt = build_runtime(threads.max(burst.min(8)));
    let profiles = Arc::new(CountingProfiles::new(Arc::clone(profiles_store)));
    let service = new_service(source, &profiles, threads, 0, DEFAULT_ROUTE_CACHE_BYTES);

    // Warm profile compilation using a different route so cold burst measures route computation,
    // not first-time .brf parsing.
    let warmup = workload
        .express_routes
        .first()
        .unwrap_or(&target)
        .clone();
    rt.block_on(execute_request(&service, &warmup, JobClass::Normal, false));

    let before = service.cache_stats();
    let exec_before = profiles.executions();
    let wall_start = Instant::now();
    let (latencies, queues) = rt.block_on(async {
        let barrier = Arc::new(Barrier::new(burst));
        let mut handles = Vec::with_capacity(burst);
        for _ in 0..burst {
            let barrier = Arc::clone(&barrier);
            let service = service.clone();
            let target = target.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                execute_request(&service, &target, JobClass::Normal, true).await
            }));
        }
        let mut all_lat = Vec::with_capacity(burst);
        let mut all_q = Vec::with_capacity(burst);
        for h in handles {
            let (ms, qms, ok) = h.await.expect("burst task");
            if ok {
                all_lat.push(ms);
                all_q.push(qms);
            }
        }
        (all_lat, all_q)
    });
    let wall = wall_start.elapsed();
    let delta = StatsDelta::between(before, service.cache_stats());
    let execs = profiles.executions().saturating_sub(exec_before);
    let coalescing_ratio = if execs > 0 {
        Some(burst as f64 / execs as f64)
    } else {
        None
    };
    summarize_scenario(ScenarioRun {
        scenario: "duplicate_burst_cold",
        threads,
        latencies_ms: &latencies,
        queue_waits_ms: &queues,
        wall,
        delta,
        engine_executions: execs,
        coalescing_ratio,
        baseline_tps: None,
        notes: Some(format!(
            "burst={burst}, ratio=requests/engine_executions (target {burst}.0x)"
        )),
    })
}

/// 5. Heavy background jobs saturating normal worker permits while `JobClass::Express` queries
///    arrive concurrently.
fn run_express_lane_isolation(
    source: &Arc<dyn SegmentSource>,
    profiles_store: &Arc<ProfileStore>,
    workload: &Workload,
    workers: usize,
    iters_override: Option<usize>,
) -> ScenarioResult {
    let express_count = iters_override.unwrap_or(24);
    let heavy_count = (workers * 3).max(8);
    let rt = build_runtime(workers + 2);
    let profiles = Arc::new(CountingProfiles::new(Arc::clone(profiles_store)));
    // Disable finished-route cache so every heavy and express request actually contends on permits.
    let service = new_service(source, &profiles, workers, 1, 0);

    // Warm profile compilation once.
    rt.block_on(execute_request(
        &service,
        &workload.express_routes[0],
        JobClass::Express,
        false,
    ));

    let before = service.cache_stats();
    let exec_before = profiles.executions();
    let wall_start = Instant::now();
    let (express_lat, express_q) = rt.block_on(async {
        let started_barrier = Arc::new(Barrier::new(workers + 1));
        let mut heavy_handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let service = service.clone();
            let heavy = workload.heavy_routes.clone();
            let barrier = Arc::clone(&started_barrier);
            heavy_handles.push(tokio::spawn(async move {
                let per_worker = heavy_count.div_ceil(workers);
                for i in 0..per_worker {
                    if i == 0 {
                        barrier.wait().await;
                    }
                    let route = &heavy[(w + i) % heavy.len()];
                    let _ = execute_request(&service, route, JobClass::Normal, false).await;
                }
            }));
        }

        started_barrier.wait().await;
        // Let heavy normal jobs grab all normal permits before firing express probes.
        tokio::time::sleep(Duration::from_millis(5)).await;

        let mut express_lat = Vec::with_capacity(express_count);
        let mut express_q = Vec::with_capacity(express_count);
        for i in 0..express_count {
            let route = &workload.express_routes[i % workload.express_routes.len()];
            let (ms, qms, ok) = execute_request(&service, route, JobClass::Express, false).await;
            if ok {
                express_lat.push(ms);
                express_q.push(qms);
            }
        }
        for h in heavy_handles {
            let _ = h.await;
        }
        (express_lat, express_q)
    });
    let wall = wall_start.elapsed();
    let delta = StatsDelta::between(before, service.cache_stats());
    let execs = profiles.executions().saturating_sub(exec_before);
    summarize_scenario(ScenarioRun {
        scenario: "express_lane_isolation",
        threads: workers,
        latencies_ms: &express_lat,
        queue_waits_ms: &express_q,
        wall,
        delta,
        engine_executions: execs,
        coalescing_ratio: None,
        baseline_tps: None,
        notes: Some("express_permits=1, normal permits saturated by heavy multi-stop jobs".to_owned()),
    })
}

fn format_markdown(report: &BenchReport, baseline: Option<&BenchReport>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# brouter-service Concurrency Benchmark");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- Mode: `{}` | Threads: `{}` | Duplicate burst: `{}`",
        report.mode,
        report
            .threads
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(","),
        report.burst
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Scenario | Threads | Reqs | Throughput (req/s) | Speedup | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) | Queue p95 (ms) | Hit Rate | Evict | Compact | Engine Execs | Coalesce |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for r in &report.results {
        let speedup = r
            .speedup_vs_1t
            .map_or_else(|| "-".to_owned(), |s| format!("{s:.2}x"));
        let coalesce = r
            .coalescing_ratio
            .map_or_else(|| "-".to_owned(), |c| format!("{c:.2}x"));
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {:.1} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1}% | {} | {} | {} | {} |",
            r.scenario,
            r.threads,
            r.requests,
            r.throughput_req_s,
            speedup,
            r.p50_ms,
            r.p95_ms,
            r.p99_ms,
            r.max_ms,
            r.queue_wait_p95_ms,
            r.route_cache_hit_rate_pct,
            r.route_cache_evictions,
            r.route_cache_compactions,
            r.engine_executions,
            coalesce,
        );
    }

    if let Some(base) = baseline {
        let _ = writeln!(out);
        let _ = writeln!(out, "## Baseline Comparison");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Scenario | Threads | Base req/s | New req/s | Δ req/s | Base p95 (ms) | New p95 (ms) | Δ p95 |"
        );
        let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---:|");
        for r in &report.results {
            if let Some(b) = base
                .results
                .iter()
                .find(|x| x.scenario == r.scenario && x.threads == r.threads)
            {
                let dtps = if b.throughput_req_s > 0.0 {
                    (r.throughput_req_s - b.throughput_req_s) * 100.0 / b.throughput_req_s
                } else {
                    0.0
                };
                let dp95 = if b.p95_ms > 0.0 {
                    (r.p95_ms - b.p95_ms) * 100.0 / b.p95_ms
                } else {
                    0.0
                };
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {:.1} | {:.1} | {:+.1}% | {:.2} | {:.2} | {:+.1}% |",
                    r.scenario,
                    r.threads,
                    b.throughput_req_s,
                    r.throughput_req_s,
                    dtps,
                    b.p95_ms,
                    r.p95_ms,
                    dp95
                );
            }
        }
    }
    out
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let threads_list = match parse_threads(&cli.threads) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let max_threads = *threads_list.iter().max().unwrap_or(&4);

    let known = [
        "all",
        "scaling_uncached",
        "scaling_route_cache_hot",
        "mixed_hit_miss_evict",
        "duplicate_burst_cold",
        "express_lane_isolation",
    ];
    if !known.contains(&cli.scenario.as_str()) {
        eprintln!(
            "error: unknown scenario '{}'; expected one of {}",
            cli.scenario,
            known.join(", ")
        );
        return ExitCode::FAILURE;
    }

    let (source, workload) = if let Some(ref seg_dir) = cli.segments {
        if cli.synthetic {
            eprintln!("error: --synthetic and --segments are mutually exclusive");
            return ExitCode::FAILURE;
        }
        build_file_workload(seg_dir, &cli.suite)
    } else {
        build_synthetic_workload(&cli.profiles)
    };

    let profiles_store = Arc::new(
        ProfileStore::new(&cli.profiles.join("lookups.dat"), &cli.profiles, None, None)
            .expect("load ProfileStore"),
    );

    let run_all = cli.scenario == "all";
    let mut results = Vec::new();
    if run_all || cli.scenario == "scaling_uncached" {
        results.extend(run_scaling_uncached(
            &source,
            &profiles_store,
            &workload,
            &threads_list,
            cli.iterations,
        ));
    }
    if run_all || cli.scenario == "scaling_route_cache_hot" {
        results.extend(run_scaling_route_cache_hot(
            &source,
            &profiles_store,
            &workload,
            &threads_list,
            cli.iterations,
        ));
    }
    if run_all || cli.scenario == "mixed_hit_miss_evict" {
        results.push(run_mixed_hit_miss_evict(
            &source,
            &profiles_store,
            &workload,
            max_threads,
            cli.iterations,
        ));
    }
    if run_all || cli.scenario == "duplicate_burst_cold" {
        results.push(run_duplicate_burst_cold(
            &source,
            &profiles_store,
            &workload,
            max_threads,
            cli.burst.max(2),
        ));
    }
    if run_all || cli.scenario == "express_lane_isolation" {
        results.push(run_express_lane_isolation(
            &source,
            &profiles_store,
            &workload,
            max_threads,
            cli.iterations,
        ));
    }

    let report = BenchReport {
        schema_version: REPORT_SCHEMA_VERSION,
        mode: workload.mode,
        threads: threads_list,
        burst: cli.burst.max(2),
        results,
    };

    let baseline = cli.compare_baseline.as_ref().map(|path| {
        let raw = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read baseline {}: {e}", path.display()));
        serde_json::from_str::<BenchReport>(&raw)
            .unwrap_or_else(|e| panic!("failed to parse baseline {}: {e}", path.display()))
    });

    let md = format_markdown(&report, baseline.as_ref());
    print!("{md}");

    if let Some(ref json_path) = cli.json_out {
        let json = serde_json::to_string_pretty(&report).expect("serialize report");
        fs::write(json_path, json)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", json_path.display()));
    }
    if let Some(ref md_path) = cli.markdown_out {
        fs::write(md_path, &md)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", md_path.display()));
    }

    ExitCode::SUCCESS
}

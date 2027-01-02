//! Comprehensive functional test & performance benchmark runner for the 1,000+ route suite.
//!
//! Runs directly against `brouter_core::RoutingEngine` + `FileSegmentSource` (zero HTTP overhead),
//! supporting functional validation, warm/tile-disabled/cold-source cache modes, single- and
//! multi-threaded throughput benchmarking, stage timing breakdowns, latency dispersion metrics,
//! opt-in output hashing, background RSS sampling, deterministic presets/stratification,
//! paired-bootstrap baseline comparisons with strict parity/noise gates, and safe suite
//! calibration that preserves additive corpus metadata.
//!
//! Example usage:
//! ```bash
//! cargo run --release -p brouter-server --example route_suite -- \
//!   --suite fixtures/route-suite/routes.json \
//!   --segments segments-full \
//!   --profiles fixtures/profiles2 \
//!   --preset smoke --seed 42 --trials 3 \
//!   --json-out /tmp/route-suite.json --markdown-out /tmp/route-suite.md
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use brouter_core::{EngineMode, OsmTrack, OutputFormat, RoutingEngine, format_track};
use brouter_mapaccess::{
    DecodedTile, FileSegmentSource, OsmFile, PhysicalFile, Result as MapResult, SegmentBounds,
    SegmentReader, SegmentSource, TileCacheStats,
};
use brouter_server::ProfileStore;
use brouter_server::bench_stats::{
    DEFAULT_THRESHOLD_PCT, LatencyComparison, LatencyStats, MemorySnapshot, RssSampler, Verdict,
    compare_latencies, quantile, read_proc_memory_mb, sha256_hex, sha256_keyed_shuffle,
    stratified_indices,
};
use brouter_server::params::parse_route_params;
use brouter_util::distance;
use clap::Parser;
use serde::{Deserialize, Serialize};

// Same allocator as the `brouter` binary unless deterministic allocation stats are enabled.
#[cfg(not(feature = "alloc-stats"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "alloc-stats")]
#[global_allocator]
static PEAK: peakmem_alloc::PeakMemAlloc<&stats_alloc::StatsAlloc<std::alloc::System>> =
    peakmem_alloc::PeakMemAlloc::new(&stats_alloc::INSTRUMENTED_SYSTEM);

/// Thread-safe tile I/O and cache-counter accumulator used for `cold-source` runs.
#[derive(Debug, Default)]
struct TileIoTotals {
    tiles_read: AtomicU64,
    bytes_read: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    cache_evictions: AtomicU64,
}

impl TileIoTotals {
    fn record(&self, tiles_read: u64, bytes_read: u64, cache: TileCacheStats) {
        self.tiles_read.fetch_add(tiles_read, Ordering::Relaxed);
        self.bytes_read.fetch_add(bytes_read, Ordering::Relaxed);
        self.cache_hits.fetch_add(cache.hits, Ordering::Relaxed);
        self.cache_misses.fetch_add(cache.misses, Ordering::Relaxed);
        self.cache_evictions
            .fetch_add(cache.evictions, Ordering::Relaxed);
    }

    fn summary(&self) -> TileIoSummary {
        let hits = self.cache_hits.load(Ordering::Relaxed);
        let misses = self.cache_misses.load(Ordering::Relaxed);
        TileIoSummary::from_counts(
            self.tiles_read.load(Ordering::Relaxed),
            self.bytes_read.load(Ordering::Relaxed),
            hits,
            misses,
            self.cache_evictions.load(Ordering::Relaxed),
            0,
            0,
        )
    }
}

/// Wraps `FileSegmentSource` to count non-empty tile requests and their compressed `.rd5` byte
/// sizes while forwarding all header/index/listing methods unchanged.
#[derive(Debug)]
struct CountingSegmentSource {
    inner: FileSegmentSource,
    tiles_read: AtomicU64,
    bytes_read: AtomicU64,
}

impl CountingSegmentSource {
    fn new(inner: FileSegmentSource) -> Self {
        Self {
            inner,
            tiles_read: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
        }
    }

    fn reset_io_counters(&self) {
        self.tiles_read.store(0, Ordering::Relaxed);
        self.bytes_read.store(0, Ordering::Relaxed);
    }

    fn io_counts(&self) -> (u64, u64) {
        (
            self.tiles_read.load(Ordering::Relaxed),
            self.bytes_read.load(Ordering::Relaxed),
        )
    }

    fn tile_cache_stats(&self) -> TileCacheStats {
        self.inner.tile_cache_stats()
    }
}

impl SegmentSource for CountingSegmentSource {
    fn open_segment(&self, base_name: &str) -> MapResult<Option<Arc<dyn SegmentReader>>> {
        self.inner.open_segment(base_name)
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        self.inner.list_segments()
    }

    fn list_segments_cached(&self) -> (Arc<[SegmentBounds]>, Option<u64>) {
        self.inner.list_segments_cached()
    }

    fn try_list_segments_cached(&self) -> Option<(Arc<[SegmentBounds]>, u64)> {
        self.inner.try_list_segments_cached()
    }

    fn open_physical_file(
        &self,
        base_name: &str,
        expected_lookup_version: Option<i16>,
    ) -> MapResult<Option<Arc<PhysicalFile>>> {
        self.inner
            .open_physical_file(base_name, expected_lookup_version)
    }

    fn open_osm_file(
        &self,
        lon_degree: i32,
        lat_degree: i32,
        expected_lookup_version: Option<i16>,
    ) -> MapResult<Option<Arc<OsmFile>>> {
        self.inner
            .open_osm_file(lon_degree, lat_degree, expected_lookup_version)
    }

    fn read_tile(&self, osmf: &Arc<OsmFile>, sub_idx: usize) -> MapResult<Option<Arc<DecodedTile>>> {
        if let Some((_, size)) = osmf.sub_tile_range(sub_idx)? {
            self.tiles_read.fetch_add(1, Ordering::Relaxed);
            self.bytes_read.fetch_add(size as u64, Ordering::Relaxed);
        }
        self.inner.read_tile(osmf, sub_idx)
    }
}

#[cfg(feature = "alloc-stats")]
fn stats_alloc_counts(
    before: stats_alloc::Stats,
    after: stats_alloc::Stats,
) -> (u64, u64) {
    let allocations = (after.allocations + after.reallocations)
        .saturating_sub(before.allocations + before.reallocations) as u64;
    let allocated_bytes = after.bytes_allocated.saturating_sub(before.bytes_allocated) as u64;
    (allocations, allocated_bytes)
}

#[cfg(feature = "alloc-stats")]
fn measure_route_alloc<T>(enabled: bool, f: impl FnOnce() -> T) -> (T, Option<RouteAllocStats>) {
    use peakmem_alloc::PeakMemAllocTrait;
    if !enabled {
        return (f(), None);
    }
    PEAK.reset_peak_memory();
    let before = stats_alloc::INSTRUMENTED_SYSTEM.stats();
    let out = f();
    let after = stats_alloc::INSTRUMENTED_SYSTEM.stats();
    let (allocations, allocated_bytes) = stats_alloc_counts(before, after);
    let peak_live_bytes = PEAK.get_peak_memory() as u64;
    (
        out,
        Some(RouteAllocStats {
            allocations,
            allocated_bytes,
            peak_live_bytes,
        }),
    )
}

#[cfg(not(feature = "alloc-stats"))]
fn measure_route_alloc<T>(_enabled: bool, f: impl FnOnce() -> T) -> (T, Option<RouteAllocStats>) {
    (f(), None)
}

const REPORT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Parser)]
#[command(
    name = "route_suite",
    about = "Functional test & performance benchmark runner for the BRouter route corpus"
)]
struct Cli {
    /// Path to the route suite JSON file.
    #[arg(long, default_value = "fixtures/route-suite/routes.json")]
    suite: PathBuf,

    /// Directory containing .rd5 segment files.
    #[arg(long, default_value = "segments-full")]
    segments: PathBuf,

    /// Directory containing lookups.dat and .brf profiles.
    #[arg(long, default_value = "fixtures/profiles2")]
    profiles: PathBuf,

    /// List the presets of the suite file, then exit.
    #[arg(long)]
    list_presets: bool,

    /// Run a preset stored in the suite file, by name or alias.
    #[arg(long)]
    preset: Option<String>,

    /// Deterministically select N routes stratified across (category, profile).
    #[arg(long)]
    stratified: Option<usize>,

    /// Deterministic seed for stratified selection, shuffling, and bootstrap comparisons.
    #[arg(long, default_value_t = 0)]
    seed: u64,

    /// Filter by category (repeatable).
    #[arg(long)]
    category: Vec<String>,

    /// Filter by profile name (repeatable).
    #[arg(long)]
    profile: Vec<String>,

    /// Filter by tag (repeatable; route must have at least one matching tag).
    #[arg(long)]
    tag: Vec<String>,

    /// Filter by route ID prefix.
    #[arg(long)]
    id_prefix: Option<String>,

    /// Skip first N matching routes.
    #[arg(long, default_value_t = 0)]
    offset: usize,

    /// Run at most N matching routes.
    #[arg(long)]
    limit: Option<usize>,

    /// Number of worker threads (1 = single-threaded latency, >1 = concurrent throughput, with
    /// later legs of a route searched on an extra thread).
    #[arg(long, default_value_t = 1)]
    threads: usize,

    /// Repeat each selected route N times (alias: --repeat).
    #[arg(long, alias = "repeat", default_value_t = 1)]
    trials: usize,

    /// Untimed warmup: `all` runs every selected route once, or an integer N runs the first N.
    #[arg(long, default_value = "0")]
    warmup: String,

    /// Cache mode: `warm`, `tile-disabled` (legacy `--cold-cache`), or `cold-source` (fresh source per route).
    #[arg(long, default_value = "warm")]
    cache_mode: String,

    /// Legacy alias for `--cache-mode tile-disabled`.
    #[arg(long)]
    cold_cache: bool,

    /// Micro-tile cache budget in MiB (ignored for `--cache-mode tile-disabled`).
    #[arg(long, default_value_t = 128)]
    tile_cache_mib: usize,

    /// Per-route timeout in milliseconds.
    #[arg(long, default_value_t = 60_000)]
    timeout_ms: u64,

    /// Deterministically shuffle execution order with the given seed (SHA-256 keyed).
    #[arg(long)]
    shuffle: Option<u64>,

    /// Compute `formatted_sha256` and canonical `geometry_sha256` (default: enabled).
    #[arg(long, default_value_t = true, num_args = 0..=1, default_missing_value = "true")]
    hash_output: bool,

    /// Disable output hashing (overrides `--hash-output`).
    #[arg(long = "no-hash-output")]
    no_hash_output: bool,

    /// Stop immediately on the first failed route.
    #[arg(long)]
    fail_fast: bool,

    /// Suppress progress output; print only summary tables and errors.
    #[arg(long)]
    quiet: bool,

    /// Write full JSON benchmark & functional report (schema_version 2).
    #[arg(long)]
    json_out: Option<PathBuf>,

    /// Write a Markdown summary report to this path.
    #[arg(long)]
    markdown_out: Option<PathBuf>,

    /// Compare results against a previously saved JSON report baseline.
    #[arg(long)]
    compare_baseline: Option<PathBuf>,

    /// Exit non-zero if the overall verdict is slower (needs `--compare-baseline`).
    #[arg(long)]
    fail_on_regression: bool,

    /// Smallest change in percent that counts as slower or faster.
    #[arg(long, default_value_t = DEFAULT_THRESHOLD_PCT)]
    regression_threshold_pct: f64,

    /// Exit non-zero on functional parity differences (needs `--compare-baseline`).
    #[arg(long)]
    fail_on_parity: bool,

    /// Require byte-for-byte `formatted_sha256` parity (implies parity gating, requires hashing).
    #[arg(long)]
    strict_parity: bool,

    /// Calibration mode: write a copy of the suite with verified expected bounds for passing routes.
    #[arg(long)]
    calibrate_out: Option<PathBuf>,

    /// Allow `--calibrate-out` to succeed when some selected routes failed (unverified routes stay unchanged).
    #[arg(long)]
    allow_partial_calibrate: bool,
}

fn default_schema_version() -> u32 {
    1
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Preset definition in the additive route corpus schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PresetDef {
    #[serde(default)]
    description: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    route_ids: Vec<String>,
    #[serde(default)]
    all: bool,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RouteSuite {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    required_tiles: Vec<String>,
    #[serde(default)]
    routes: Vec<RouteCase>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    presets: BTreeMap<String, PresetDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tiles: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    features: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<serde_json::Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RouteCase {
    id: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    region: String,
    #[serde(default)]
    terrain: String,
    profile: String,
    lonlats: String,
    #[serde(default)]
    params: HashMap<String, String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    waypoints: usize,
    #[serde(default)]
    beeline_m: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected: Option<ExpectedBounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tiles: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    features: Option<serde_json::Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ExpectedBounds {
    #[serde(skip_serializing_if = "Option::is_none")]
    min_distance_m: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_distance_m: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_points: Option<usize>,
    #[serde(default, skip_serializing_if = "is_false")]
    expect_voice_hints: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct StageTimes {
    parse_ms: f64,
    profile_ms: f64,
    route_ms: f64,
    format_ms: f64,
    total_ms: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct RouteAllocStats {
    allocations: u64,
    allocated_bytes: u64,
    peak_live_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct AllocSummary {
    total_allocations: u64,
    total_allocated_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_peak_live_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_allocated_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_peak_live_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct TileIoSummary {
    tiles_read: u64,
    bytes_read: u64,
    tile_cache_hits: u64,
    tile_cache_misses: u64,
    tile_cache_evictions: u64,
    tile_cache_entries: usize,
    tile_cache_used_bytes: usize,
    tile_cache_hit_rate_pct: f64,
}

impl TileIoSummary {
    fn from_counts(
        tiles_read: u64,
        bytes_read: u64,
        tile_cache_hits: u64,
        tile_cache_misses: u64,
        tile_cache_evictions: u64,
        tile_cache_entries: usize,
        tile_cache_used_bytes: usize,
    ) -> Self {
        let lookups = tile_cache_hits.saturating_add(tile_cache_misses);
        let tile_cache_hit_rate_pct = if lookups > 0 {
            round2(tile_cache_hits as f64 * 100.0 / lookups as f64)
        } else {
            0.0
        };
        Self {
            tiles_read,
            bytes_read,
            tile_cache_hits,
            tile_cache_misses,
            tile_cache_evictions,
            tile_cache_entries,
            tile_cache_used_bytes,
            tile_cache_hit_rate_pct,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct CountDelta {
    baseline: u64,
    candidate: u64,
    delta: i128,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta_pct: Option<f64>,
}

impl CountDelta {
    fn new(baseline: u64, candidate: u64) -> Self {
        let delta = i128::from(candidate) - i128::from(baseline);
        let delta_pct = if baseline > 0 {
            Some(round2(delta as f64 * 100.0 / baseline as f64))
        } else if candidate == 0 {
            Some(0.0)
        } else {
            None
        };
        Self {
            baseline,
            candidate,
            delta,
            delta_pct,
        }
    }

    fn fmt_pct(&self) -> String {
        match self.delta_pct {
            Some(pct) => format!("{pct:+.2}%"),
            None => "n/a".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct TileIoComparison {
    tiles_read: CountDelta,
    bytes_read: CountDelta,
    tile_cache_hits: CountDelta,
    tile_cache_misses: CountDelta,
    tile_cache_evictions: CountDelta,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct AllocComparison {
    total_allocations: CountDelta,
    total_allocated_bytes: CountDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_peak_live_bytes: Option<CountDelta>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct RouteResult {
    id: String,
    category: String,
    region: String,
    terrain: String,
    profile: String,
    waypoints: usize,
    beeline_m: u64,
    engine_mode: String,
    format: String,
    trial: usize,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    parse_ms: f64,
    profile_ms: f64,
    route_ms: f64,
    format_ms: f64,
    total_ms: f64,
    latency_ms: f64,
    distance_m: i32,
    ascend_m: i32,
    plain_ascend_m: i32,
    cost: i32,
    time_s: f64,
    energy_j: i32,
    track_points: usize,
    voice_hints: usize,
    output_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    formatted_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    geometry_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alloc: Option<RouteAllocStats>,
}

impl RouteResult {
    fn error(
        case: &RouteCase,
        engine_mode: &str,
        format: &str,
        trial: usize,
        times: StageTimes,
        error: String,
    ) -> Self {
        Self {
            id: case.id.clone(),
            category: case.category.clone(),
            region: case.region.clone(),
            terrain: case.terrain.clone(),
            profile: case.profile.clone(),
            waypoints: case.waypoints,
            beeline_m: case.beeline_m,
            engine_mode: engine_mode.to_owned(),
            format: format.to_owned(),
            trial,
            ok: false,
            error: Some(error),
            parse_ms: times.parse_ms,
            profile_ms: times.profile_ms,
            route_ms: times.route_ms,
            format_ms: times.format_ms,
            total_ms: times.total_ms,
            latency_ms: times.total_ms,
            distance_m: 0,
            ascend_m: 0,
            plain_ascend_m: 0,
            cost: 0,
            time_s: 0.0,
            energy_j: 0,
            track_points: 0,
            voice_hints: 0,
            output_bytes: 0,
            formatted_sha256: None,
            geometry_sha256: None,
            alloc: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunMeta {
    tool: String,
    tool_version: String,
    timestamp_unix_secs: u64,
    git_sha: String,
    git_dirty: bool,
    rustc_version: String,
    brouter_version: String,
    suite_path: String,
    suite_name: String,
    segments_dir: String,
    threads: usize,
    trials: usize,
    tile_cache_mib: usize,
    cache_mode: String,
    preset: Option<String>,
    stratified: Option<usize>,
    seed: u64,
    warmup: String,
    timeout_ms: u64,
    hash_output: bool,
    regression_threshold_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
struct SuiteReport {
    schema_version: u32,
    meta: RunMeta,
    suite_name: String,
    suite_path: String,
    segments_dir: String,
    threads: usize,
    repeat: usize,
    trials: usize,
    tile_cache_mib: usize,
    cache_mode: String,
    preset: Option<String>,
    wall_time_secs: f64,
    routes_per_sec: f64,
    rss_mib: f64,
    hwm_mib: f64,
    memory: MemorySnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    tile_io: Option<TileIoSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alloc: Option<AllocSummary>,
    overall: LatencyStats,
    by_category: BTreeMap<String, LatencyStats>,
    by_profile: BTreeMap<String, LatencyStats>,
    by_distance_bucket: BTreeMap<String, LatencyStats>,
    results: Vec<RouteResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    comparison: Option<ComparisonReport>,
}

/// Lenient report reader that accepts both schema v1 and schema v2 baseline JSON files.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LoadedReport {
    schema_version: u32,
    meta: Option<serde_json::Value>,
    threads: usize,
    repeat: usize,
    trials: usize,
    tile_cache_mib: usize,
    cache_mode: String,
    wall_time_secs: f64,
    routes_per_sec: f64,
    tile_io: Option<TileIoSummary>,
    alloc: Option<AllocSummary>,
    overall: LatencyStats,
    by_category: BTreeMap<String, LatencyStats>,
    by_profile: BTreeMap<String, LatencyStats>,
    results: Vec<RouteResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ParityMismatch {
    id: String,
    metrics: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    details: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ParityReport {
    compared_ids: usize,
    missing_hash_skips: usize,
    total_mismatches: usize,
    distance_m: usize,
    ascend_m: usize,
    plain_ascend_m: usize,
    cost: usize,
    time_s: usize,
    energy_j: usize,
    voice_hints: usize,
    track_points: usize,
    geometry_sha256: usize,
    formatted_sha256: usize,
    mismatches: Vec<ParityMismatch>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct RouteDelta {
    id: String,
    category: String,
    profile: String,
    baseline_ms: f64,
    candidate_ms: f64,
    delta_ms: f64,
    delta_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ComparisonReport {
    baseline_path: String,
    baseline_schema_version: u32,
    baseline_meta: Option<serde_json::Value>,
    threshold_pct: f64,
    baseline_routes_per_sec: f64,
    current_routes_per_sec: f64,
    throughput_change_pct: f64,
    missing_ids: Vec<String>,
    extra_ids: Vec<String>,
    status_regressions: Vec<String>,
    status_fixes: Vec<String>,
    status_regression_count: usize,
    status_fix_count: usize,
    parity: ParityReport,
    overall: LatencyComparison,
    by_category: BTreeMap<String, LatencyComparison>,
    by_profile: BTreeMap<String, LatencyComparison>,
    top_regressions: Vec<RouteDelta>,
    top_improvements: Vec<RouteDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    totals_not_comparable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tile_io: Option<TileIoComparison>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alloc: Option<AllocComparison>,
}

fn totals_comparability_error(
    current: &SuiteReport,
    baseline: &LoadedReport,
    missing_ids: &[String],
    extra_ids: &[String],
) -> Option<String> {
    if baseline.threads == 0 || baseline.trials == 0 || baseline.cache_mode.is_empty() {
        return Some("baseline lacks run config fields (threads/trials/cache_mode)".to_owned());
    }
    let Some(base_warmup) = baseline
        .meta
        .as_ref()
        .and_then(|m| m.get("warmup"))
        .and_then(serde_json::Value::as_str)
    else {
        return Some("baseline lacks meta.warmup".to_owned());
    };
    if baseline
        .meta
        .as_ref()
        .and_then(|m| m.get("tile_cache_mib"))
        .is_none()
    {
        return Some("baseline lacks meta.tile_cache_mib".to_owned());
    }
    let mut reasons = Vec::new();
    if baseline.threads != current.threads {
        reasons.push(format!(
            "threads {} vs {}",
            baseline.threads, current.threads
        ));
    }
    if baseline.trials != current.trials {
        reasons.push(format!("trials {} vs {}", baseline.trials, current.trials));
    }
    if baseline.cache_mode != current.cache_mode {
        reasons.push(format!(
            "cache_mode `{}` vs `{}`",
            baseline.cache_mode, current.cache_mode
        ));
    }
    if baseline.tile_cache_mib != current.tile_cache_mib {
        reasons.push(format!(
            "tile_cache_mib {} vs {}",
            baseline.tile_cache_mib, current.tile_cache_mib
        ));
    }
    if base_warmup != current.meta.warmup {
        reasons.push(format!(
            "warmup `{base_warmup}` vs `{}`",
            current.meta.warmup
        ));
    }
    if !missing_ids.is_empty() || !extra_ids.is_empty() {
        reasons.push(format!(
            "route IDs differ (missing={}, extra={})",
            missing_ids.len(),
            extra_ids.len()
        ));
    }
    let base_fails = baseline.results.iter().filter(|r| !r.ok).count();
    let cur_fails = current.results.iter().filter(|r| !r.ok).count();
    if base_fails > 0 || cur_fails > 0 {
        reasons.push(format!(
            "failed routes (baseline={base_fails}, candidate={cur_fails})"
        ));
    }
    if baseline.results.len() != current.results.len() && reasons.is_empty() {
        reasons.push(format!(
            "result count {} vs {}",
            baseline.results.len(),
            current.results.len()
        ));
    }
    (!reasons.is_empty()).then(|| reasons.join(", "))
}

/// Looks up a preset of the suite by name or alias. Returns its name and the route ids, or `None`
/// for all routes.
fn resolve_preset(
    suite: &RouteSuite,
    requested: &str,
) -> Result<(String, Option<Vec<String>>), String> {
    let (name, def) = suite
        .presets
        .iter()
        .find(|(name, def)| {
            name.as_str() == requested || def.aliases.iter().any(|alias| alias == requested)
        })
        .ok_or_else(|| {
            let available: Vec<&str> = suite.presets.keys().map(String::as_str).collect();
            format!(
                "unknown preset `{requested}` (available: {})",
                available.join(", ")
            )
        })?;
    Ok((name.clone(), (!def.all).then(|| def.route_ids.clone())))
}

fn print_presets(suite: &RouteSuite) {
    println!("Available presets:");
    for (name, def) in &suite.presets {
        let kind = if def.all {
            "all routes".to_owned()
        } else {
            format!("{} routes", def.route_ids.len())
        };
        let aliases = if def.aliases.is_empty() {
            String::new()
        } else {
            format!(" (aliases: {})", def.aliases.join(", "))
        };
        println!("  {name}{aliases}: {} [{kind}]", def.description);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheMode {
    Warm,
    TileDisabled,
    ColdSource,
}

impl CacheMode {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "warm" => Ok(Self::Warm),
            "tile-disabled" | "cold-cache" => Ok(Self::TileDisabled),
            "cold-source" => Ok(Self::ColdSource),
            other => Err(format!(
                "invalid --cache-mode `{other}`: expected warm, tile-disabled, or cold-source"
            )),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Warm => "warm",
            Self::TileDisabled => "tile-disabled",
            Self::ColdSource => "cold-source",
        }
    }
}

enum WarmupSpec {
    Count(usize),
    All,
}

fn parse_warmup(raw: &str) -> Result<WarmupSpec, String> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("all") {
        Ok(WarmupSpec::All)
    } else {
        trimmed
            .parse::<usize>()
            .map(WarmupSpec::Count)
            .map_err(|_| format!("invalid --warmup `{raw}`: expected `all` or a non-negative integer"))
    }
}

fn distance_bucket(r: &RouteResult) -> &'static str {
    if r.engine_mode == "get_elev" || r.engine_mode == "get_info" {
        return "point_query";
    }
    let d = if r.distance_m > 0 {
        r.distance_m as u64
    } else {
        r.beeline_m
    };
    match d {
        0..=1_999 => "01_micro_<2km",
        2_000..=14_999 => "02_short_2-15km",
        15_000..=59_999 => "03_medium_15-60km",
        60_000..=199_999 => "04_long_60-200km",
        _ => "05_ultra_200km+",
    }
}

fn result_latency(r: &RouteResult) -> f64 {
    if r.total_ms > 0.0 || r.latency_ms <= 0.0 {
        r.total_ms
    } else {
        r.latency_ms
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn compute_stats(items: &[&RouteResult]) -> LatencyStats {
    let count = items.len();
    let pass = items.iter().filter(|r| r.ok).count();
    let fail = count - pass;
    let samples: Vec<f64> = items.iter().map(|r| result_latency(r)).collect();
    let total_distance_m: f64 = items
        .iter()
        .filter(|r| r.ok && r.distance_m > 0)
        .map(|r| f64::from(r.distance_m))
        .sum();
    LatencyStats::from_samples(&samples, pass, fail, total_distance_m)
}

fn engine_mode_label(mode: EngineMode) -> &'static str {
    match mode {
        EngineMode::Routing => "routing",
        EngineMode::Seed => "seed",
        EngineMode::GetElev => "get_elev",
        EngineMode::GetInfo => "get_info",
        EngineMode::Roundtrip => "roundtrip",
    }
}

fn format_label(fmt: OutputFormat) -> &'static str {
    match fmt {
        OutputFormat::Gpx => "gpx",
        OutputFormat::GeoJson => "geojson",
        OutputFormat::Kml => "kml",
        OutputFormat::Csv => "csv",
    }
}

fn validate_formatted_output(
    mode: EngineMode,
    fmt: OutputFormat,
    formatted: &str,
    expected_points: Option<usize>,
) -> Result<usize, String> {
    if formatted.trim().is_empty() {
        return Err("empty formatted output".to_owned());
    }
    match mode {
        EngineMode::GetElev | EngineMode::GetInfo => {
            let v: serde_json::Value = serde_json::from_str(formatted)
                .map_err(|e| format!("invalid point-query JSON: {e}"))?;
            if v["type"] != "FeatureCollection" {
                return Err(format!("expected FeatureCollection, got {}", v["type"]));
            }
            let feats = v["features"]
                .as_array()
                .ok_or_else(|| "missing features array".to_owned())?;
            if let Some(min_p) = expected_points
                && feats.len() < min_p
            {
                return Err(format!(
                    "expected at least {min_p} features, got {}",
                    feats.len()
                ));
            }
            for (idx, f) in feats.iter().enumerate() {
                let coords = f["geometry"]["coordinates"]
                    .as_array()
                    .ok_or_else(|| format!("feature {idx} missing coordinates"))?;
                if coords.len() < 2 {
                    return Err(format!("feature {idx} has <2 coordinate elements"));
                }
                if mode == EngineMode::GetInfo && !f["properties"]["message"].is_string() {
                    return Err(format!("GetInfo feature {idx} missing string message"));
                }
            }
            Ok(feats.len())
        }
        EngineMode::Routing | EngineMode::Seed | EngineMode::Roundtrip => match fmt {
            OutputFormat::GeoJson => {
                let v: serde_json::Value = serde_json::from_str(formatted)
                    .map_err(|e| format!("invalid GeoJSON: {e}"))?;
                if v["type"] != "FeatureCollection" {
                    return Err(format!("expected FeatureCollection, got {}", v["type"]));
                }
                let coords = v["features"][0]["geometry"]["coordinates"]
                    .as_array()
                    .ok_or_else(|| {
                        "GeoJSON missing features[0].geometry.coordinates".to_owned()
                    })?;
                if coords.len() < 2 {
                    return Err(format!(
                        "GeoJSON has too few coordinates: {}",
                        coords.len()
                    ));
                }
                Ok(coords.len())
            }
            OutputFormat::Gpx => {
                if !formatted.contains("<gpx")
                    || !formatted.contains("<trkpt")
                    || !formatted.contains("</gpx>")
                {
                    return Err(
                        "GPX output missing required <gpx>/<trkpt>/</gpx> tags".to_owned()
                    );
                }
                Ok(formatted.matches("<trkpt").count())
            }
            OutputFormat::Kml => {
                if !formatted.contains("<kml")
                    || !formatted.contains("<coordinates>")
                    || !formatted.contains("</kml>")
                {
                    return Err(
                        "KML output missing required <kml>/<coordinates>/</kml> tags".to_owned()
                    );
                }
                Ok(1)
            }
            OutputFormat::Csv => {
                let lines: Vec<&str> = formatted.lines().collect();
                if lines.len() < 2 || !lines[0].contains("Longitude\tLatitude") {
                    return Err(format!("CSV output malformed ({} lines)", lines.len()));
                }
                Ok(lines.len() - 1)
            }
        },
    }
}

const GEOMETRY_DECIMALS_SCALE: f64 = 100_000.0;

fn round_geometry_coord(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    (value * GEOMETRY_DECIMALS_SCALE).round_ties_even() / GEOMETRY_DECIMALS_SCALE
}

fn geometry_number(value: f64) -> serde_json::Value {
    serde_json::Number::from_f64(value).map_or(serde_json::Value::Null, serde_json::Value::Number)
}

fn rounded_coord_pair(value: &serde_json::Value) -> Option<[f64; 2]> {
    let coords = value.as_array()?;
    if coords.len() < 2 {
        return None;
    }
    let lon = coords[0].as_f64()?;
    let lat = coords[1].as_f64()?;
    if !lon.is_finite() || !lat.is_finite() || !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
        return None;
    }
    Some([round_geometry_coord(lon), round_geometry_coord(lat)])
}

fn coord_pair_value(pair: [f64; 2]) -> serde_json::Value {
    serde_json::Value::Array(vec![geometry_number(pair[0]), geometry_number(pair[1])])
}

fn visit_geometry(obj: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
    match obj {
        serde_json::Value::Array(items) => {
            for item in items {
                visit_geometry(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            let Some(gtype) = map.get("type").and_then(serde_json::Value::as_str) else {
                return;
            };
            match gtype {
                "FeatureCollection" => {
                    if let Some(features) = map.get("features").and_then(serde_json::Value::as_array)
                    {
                        for feature in features {
                            visit_geometry(feature, out);
                        }
                    }
                }
                "Feature" => {
                    if let Some(geometry) = map.get("geometry") {
                        visit_geometry(geometry, out);
                    }
                }
                "GeometryCollection" => {
                    if let Some(geometries) =
                        map.get("geometries").and_then(serde_json::Value::as_array)
                    {
                        for geometry in geometries {
                            visit_geometry(geometry, out);
                        }
                    }
                }
                "LineString" | "MultiPoint" => {
                    let Some(coords) = map.get("coordinates").and_then(serde_json::Value::as_array)
                    else {
                        return;
                    };
                    let rounded: Vec<serde_json::Value> = coords
                        .iter()
                        .filter_map(rounded_coord_pair)
                        .map(coord_pair_value)
                        .collect();
                    if !rounded.is_empty() {
                        out.push(serde_json::json!({
                            "type": gtype,
                            "coordinates": rounded,
                        }));
                    }
                }
                "MultiLineString" => {
                    let Some(lines) = map.get("coordinates").and_then(serde_json::Value::as_array)
                    else {
                        return;
                    };
                    let mut rounded_lines = Vec::new();
                    for line in lines {
                        let Some(coords) = line.as_array() else {
                            continue;
                        };
                        let rounded: Vec<serde_json::Value> = coords
                            .iter()
                            .filter_map(rounded_coord_pair)
                            .map(coord_pair_value)
                            .collect();
                        if !rounded.is_empty() {
                            rounded_lines.push(serde_json::Value::Array(rounded));
                        }
                    }
                    if !rounded_lines.is_empty() {
                        out.push(serde_json::json!({
                            "type": gtype,
                            "coordinates": rounded_lines,
                        }));
                    }
                }
                "Point" => {
                    if let Some(pair) = map.get("coordinates").and_then(rounded_coord_pair) {
                        out.push(serde_json::json!({
                            "type": "Point",
                            "coordinates": coord_pair_value(pair),
                        }));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Canonical SHA-256 payload matching `scripts/bench_common.py::canonical_geometry_sha256`:
/// rounded `[lon, lat]` coordinate geometry JSON with sorted keys and compact separators.
fn canonical_geojson_geometry(formatted: &str) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_str(formatted).ok()?;
    let mut geometries: Vec<serde_json::Value> = Vec::new();
    visit_geometry(&doc, &mut geometries);
    if geometries.is_empty() {
        return None;
    }
    serde_json::to_string(&geometries).ok()
}

fn canonical_track_geometry(track: &OsmTrack) -> String {
    let coords: Vec<serde_json::Value> = track
        .nodes
        .iter()
        .map(|node| {
            coord_pair_value([
                round_geometry_coord(node.coord.lon_deg()),
                round_geometry_coord(node.coord.lat_deg()),
            ])
        })
        .collect();
    let payload = serde_json::json!([{
        "type": "LineString",
        "coordinates": coords,
    }]);
    serde_json::to_string(&payload).unwrap_or_default()
}

#[derive(Clone, Copy)]
struct ExecEnv<'a> {
    shared_source: Option<&'a Arc<dyn SegmentSource>>,
    cold_io_totals: Option<&'a TileIoTotals>,
    segments_dir: &'a Path,
    fresh_cache_bytes: usize,
    profiles: &'a ProfileStore,
    timeout_ms: u64,
    hash_output: bool,
    leg_helper: bool,
    measure_alloc: bool,
}

fn execute_case(
    case: &RouteCase,
    env: &ExecEnv<'_>,
    trial: usize,
    skip_expected_bounds: bool,
) -> RouteResult {
    let total_started = Instant::now();
    let parse_started = Instant::now();
    let mut raw_params = case.params.clone();
    raw_params.insert("lonlats".to_owned(), case.lonlats.clone());
    raw_params.insert("profile".to_owned(), case.profile.clone());
    raw_params
        .entry("format".to_owned())
        .or_insert_with(|| "geojson".to_owned());

    let parsed = match parse_route_params(&raw_params) {
        Ok(p) => p,
        Err(e) => {
            let parse_ms = parse_started.elapsed().as_secs_f64() * 1000.0;
            let total_ms = total_started.elapsed().as_secs_f64() * 1000.0;
            return RouteResult::error(
                case,
                "invalid",
                "invalid",
                trial,
                StageTimes {
                    parse_ms,
                    total_ms,
                    ..StageTimes::default()
                },
                format!("param parse error: {e}"),
            );
        }
    };
    let parse_ms = parse_started.elapsed().as_secs_f64() * 1000.0;

    let mut req = parsed.request;
    req.timeout_ms = Some(env.timeout_ms);
    let mode = req.engine_mode;
    let fmt = req.format;
    let mode_str = engine_mode_label(mode);
    let fmt_str = format_label(fmt);

    let profile_started = Instant::now();
    let compiled_res = env
        .profiles
        .get_compiled(&parsed.profile, &parsed.profile_overrides);
    let profile_ms = profile_started.elapsed().as_secs_f64() * 1000.0;
    let compiled = match compiled_res {
        Ok(p) => p,
        Err(e) => {
            let total_ms = total_started.elapsed().as_secs_f64() * 1000.0;
            return RouteResult::error(
                case,
                mode_str,
                fmt_str,
                trial,
                StageTimes {
                    parse_ms,
                    profile_ms,
                    total_ms,
                    ..StageTimes::default()
                },
                format!("profile compile error: {e}"),
            );
        }
    };

    let (source, fresh_counting): (Arc<dyn SegmentSource>, Option<Arc<CountingSegmentSource>>) =
        match env.shared_source {
            Some(shared) => (Arc::clone(shared), None),
            None => {
                let counting = Arc::new(CountingSegmentSource::new(
                    FileSegmentSource::new(env.segments_dir)
                        .with_tile_cache_bytes(env.fresh_cache_bytes),
                ));
                let dyn_src: Arc<dyn SegmentSource> = counting.clone();
                (dyn_src, Some(counting))
            }
        };
    let mut engine = RoutingEngine::new(source, compiled);
    if env.leg_helper {
        engine = engine.with_leg_helper(Arc::new(|| Some(Box::new(()))));
    }

    enum StageOutcome {
        Ready {
            route_ms: f64,
            format_ms: f64,
            track: Option<Box<OsmTrack>>,
            formatted: String,
        },
        Failed {
            route_ms: f64,
            format_ms: f64,
            error: String,
        },
    }

    let (outcome, alloc) = measure_route_alloc(env.measure_alloc, || match mode {
        EngineMode::GetElev | EngineMode::GetInfo => {
            let route_started = Instant::now();
            let result = engine.route(&req);
            let route_ms = route_started.elapsed().as_secs_f64() * 1000.0;
            match result {
                Ok(out) => StageOutcome::Ready {
                    route_ms,
                    format_ms: 0.0,
                    track: out.track.map(Box::new),
                    formatted: out.formatted,
                },
                Err(e) => StageOutcome::Failed {
                    route_ms,
                    format_ms: 0.0,
                    error: format!("routing error: {e}"),
                },
            }
        }
        EngineMode::Routing | EngineMode::Seed | EngineMode::Roundtrip => {
            let route_started = Instant::now();
            let result = engine.route_track(&req);
            let route_ms = route_started.elapsed().as_secs_f64() * 1000.0;
            match result {
                Ok(track) => {
                    let format_started = Instant::now();
                    let formatted = format_track(&track, req.format);
                    let format_ms = format_started.elapsed().as_secs_f64() * 1000.0;
                    StageOutcome::Ready {
                        route_ms,
                        format_ms,
                        track: Some(Box::new(track)),
                        formatted,
                    }
                }
                Err(e) => StageOutcome::Failed {
                    route_ms,
                    format_ms: 0.0,
                    error: format!("routing error: {e}"),
                },
            }
        }
    });

    if let (Some(counting), Some(totals)) = (&fresh_counting, env.cold_io_totals) {
        let (tiles, bytes) = counting.io_counts();
        totals.record(tiles, bytes, counting.tile_cache_stats());
    }

    let (route_ms, format_ms, track_opt, formatted) = match outcome {
        StageOutcome::Ready {
            route_ms,
            format_ms,
            track,
            formatted,
        } => (route_ms, format_ms, track, formatted),
        StageOutcome::Failed {
            route_ms,
            format_ms,
            error,
        } => {
            let total_ms = total_started.elapsed().as_secs_f64() * 1000.0;
            return RouteResult::error(
                case,
                mode_str,
                fmt_str,
                trial,
                StageTimes {
                    parse_ms,
                    profile_ms,
                    route_ms,
                    format_ms,
                    total_ms,
                },
                error,
            );
        }
    };
    let total_ms = total_started.elapsed().as_secs_f64() * 1000.0;

    let (mut validation_err, formatted_pts) = match validate_formatted_output(
        mode,
        fmt,
        &formatted,
        case.expected.as_ref().and_then(|e| e.min_points),
    ) {
        Ok(n) => (None, n),
        Err(e) => (Some(e), 0),
    };

    let (
        distance_m,
        ascend_m,
        plain_ascend_m,
        cost,
        time_s,
        energy_j,
        track_points,
        voice_hints,
    ) = if let Some(track) = track_opt.as_deref() {
        let time_s = track.nodes.last().map_or(0.0, |n| f64::from(n.time()));
        let vh = track.voice_hints.as_ref().map_or(0, |v| v.list.len());
        if validation_err.is_none() {
            if track.distance <= 0 {
                validation_err = Some(format!(
                    "non-positive track distance {}",
                    track.distance
                ));
            } else if track.nodes.len() < 2 {
                validation_err = Some(format!("track has <2 nodes: {}", track.nodes.len()));
            } else if mode == EngineMode::Roundtrip {
                let first = track.nodes[0].coord;
                let last = track.nodes[track.nodes.len() - 1].coord;
                let gap = distance(first.ilon, first.ilat, last.ilon, last.ilat);
                if gap > 2500.0 {
                    validation_err =
                        Some(format!("roundtrip start/end gap too large: {gap:.1}m"));
                }
            }
        }
        if validation_err.is_none()
            && !skip_expected_bounds
            && let Some(exp) = &case.expected
        {
            if let Some(min_d) = exp.min_distance_m
                && (track.distance as u64) < min_d
            {
                validation_err = Some(format!(
                    "distance {}m < expected min {}m",
                    track.distance, min_d
                ));
            } else if let Some(max_d) = exp.max_distance_m
                && (track.distance as u64) > max_d
            {
                validation_err = Some(format!(
                    "distance {}m > expected max {}m",
                    track.distance, max_d
                ));
            } else if let Some(min_p) = exp.min_points
                && track.nodes.len() < min_p
            {
                validation_err = Some(format!(
                    "track points {} < expected min {}",
                    track.nodes.len(),
                    min_p
                ));
            } else if exp.expect_voice_hints && vh == 0 {
                validation_err = Some("expected non-empty voice hints, got 0".to_owned());
            }
        }
        (
            track.distance,
            track.ascend,
            track.plain_ascend,
            track.cost,
            round2(time_s),
            track.energy,
            track.nodes.len(),
            vh,
        )
    } else {
        if validation_err.is_none() && formatted_pts == 0 {
            validation_err = Some("missing track and zero formatted features".to_owned());
        }
        (0, 0, 0, 0, 0.0, 0, formatted_pts, 0)
    };

    let formatted_sha256 = if env.hash_output && !formatted.is_empty() {
        Some(sha256_hex(formatted.as_bytes()))
    } else {
        None
    };
    let geometry_sha256 = if env.hash_output {
        if fmt == OutputFormat::GeoJson
            || matches!(mode, EngineMode::GetElev | EngineMode::GetInfo)
        {
            canonical_geojson_geometry(&formatted).map(|g| sha256_hex(g.as_bytes()))
        } else {
            track_opt
                .as_deref()
                .map(|track| sha256_hex(canonical_track_geometry(track).as_bytes()))
        }
    } else {
        None
    };

    RouteResult {
        id: case.id.clone(),
        category: case.category.clone(),
        region: case.region.clone(),
        terrain: case.terrain.clone(),
        profile: case.profile.clone(),
        waypoints: case.waypoints,
        beeline_m: case.beeline_m,
        engine_mode: engine_mode_label(mode).to_owned(),
        format: format_label(fmt).to_owned(),
        trial,
        ok: validation_err.is_none(),
        error: validation_err,
        parse_ms,
        profile_ms,
        route_ms,
        format_ms,
        total_ms,
        latency_ms: total_ms,
        distance_m,
        ascend_m,
        plain_ascend_m,
        cost,
        time_s,
        energy_j,
        track_points,
        voice_hints,
        output_bytes: formatted.len(),
        formatted_sha256,
        geometry_sha256,
        alloc,
    }
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn collect_meta(
    cli: &Cli,
    suite: &RouteSuite,
    cache_mode: CacheMode,
    trials: usize,
    include_env: bool,
) -> RunMeta {
    let (git_sha, git_dirty, rustc_version) = if include_env {
        let git_sha = command_output("git", &["rev-parse", "HEAD"])
            .unwrap_or_else(|| "unknown".to_owned());
        let git_dirty = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .output()
            .ok()
            .is_some_and(|out| out.status.success() && !out.stdout.is_empty());
        let rustc_version =
            command_output("rustc", &["--version"]).unwrap_or_else(|| "unknown".to_owned());
        (git_sha, git_dirty, rustc_version)
    } else {
        ("unknown".to_owned(), false, "unknown".to_owned())
    };
    let timestamp_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    RunMeta {
        tool: "route_suite".to_owned(),
        tool_version: env!("CARGO_PKG_VERSION").to_owned(),
        timestamp_unix_secs,
        git_sha,
        git_dirty,
        rustc_version,
        brouter_version: brouter_core::track::BROUTER_VERSION.to_owned(),
        suite_path: cli.suite.display().to_string(),
        suite_name: suite.name.clone(),
        segments_dir: cli.segments.display().to_string(),
        threads: cli.threads.max(1),
        trials,
        tile_cache_mib: cli.tile_cache_mib,
        cache_mode: cache_mode.label().to_owned(),
        preset: cli.preset.clone(),
        stratified: cli.stratified,
        seed: cli.seed,
        warmup: cli.warmup.clone(),
        timeout_ms: cli.timeout_ms,
        hash_output: cli.hash_output && !cli.no_hash_output,
        regression_threshold_pct: cli.regression_threshold_pct,
    }
}

#[derive(Debug, Clone)]
struct AggregatedRoute {
    category: String,
    profile: String,
    engine_mode: String,
    ok: bool,
    latency_ms: f64,
    distance_m: i32,
    ascend_m: i32,
    plain_ascend_m: i32,
    cost: i32,
    time_s: f64,
    energy_j: i32,
    voice_hints: usize,
    track_points: usize,
    geometry_sha256: Option<String>,
    formatted_sha256: Option<String>,
}

fn aggregate_results(results: &[RouteResult]) -> BTreeMap<String, AggregatedRoute> {
    let mut grouped: BTreeMap<String, Vec<&RouteResult>> = BTreeMap::new();
    for result in results {
        grouped
            .entry(result.id.clone())
            .or_default()
            .push(result);
    }
    let mut aggregated = BTreeMap::new();
    for (id, group) in grouped {
        let first = group[0];
        let ok = group.iter().all(|r| r.ok);
        let mut latencies: Vec<f64> = group.iter().map(|r| result_latency(r)).collect();
        latencies.sort_by(|a, b| a.total_cmp(b));
        let latency_ms = quantile(&latencies, 0.5);
        let metric_src = group.iter().find(|r| r.ok).copied().unwrap_or(first);
        let geometry_sha256 = group
            .iter()
            .find_map(|r| r.geometry_sha256.clone());
        let formatted_sha256 = group
            .iter()
            .find_map(|r| r.formatted_sha256.clone());
        aggregated.insert(
            id,
            AggregatedRoute {
                category: first.category.clone(),
                profile: first.profile.clone(),
                engine_mode: first.engine_mode.clone(),
                ok,
                latency_ms,
                distance_m: metric_src.distance_m,
                ascend_m: metric_src.ascend_m,
                plain_ascend_m: metric_src.plain_ascend_m,
                cost: metric_src.cost,
                time_s: metric_src.time_s,
                energy_j: metric_src.energy_j,
                voice_hints: metric_src.voice_hints,
                track_points: metric_src.track_points,
                geometry_sha256,
                formatted_sha256,
            },
        );
    }
    aggregated
}

fn load_baseline(path: &Path) -> Result<LoadedReport, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read baseline {}: {e}", path.display()))?;
    let baseline: LoadedReport = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse baseline {}: {e}", path.display()))?;
    if baseline.results.is_empty() {
        return Err(format!(
            "baseline {} contains no `results` entries",
            path.display()
        ));
    }
    Ok(baseline)
}

fn build_comparison(
    current: &SuiteReport,
    baseline: &LoadedReport,
    baseline_path: &Path,
    threshold_pct: f64,
    seed: u64,
    strict_parity: bool,
) -> ComparisonReport {
    let base_agg = aggregate_results(&baseline.results);
    let cur_agg = aggregate_results(&current.results);

    let missing_ids: Vec<String> = base_agg
        .keys()
        .filter(|id| !cur_agg.contains_key(*id))
        .cloned()
        .collect();
    let extra_ids: Vec<String> = cur_agg
        .keys()
        .filter(|id| !base_agg.contains_key(*id))
        .cloned()
        .collect();

    let mut status_regressions = Vec::new();
    let mut status_fixes = Vec::new();
    for (id, cur) in &cur_agg {
        if let Some(base) = base_agg.get(id) {
            if base.ok && !cur.ok {
                status_regressions.push(id.clone());
            } else if !base.ok && cur.ok {
                status_fixes.push(id.clone());
            }
        }
    }

    let mut parity = ParityReport::default();
    let mut all_pairs: Vec<(f64, f64)> = Vec::new();
    let mut cat_pairs: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    let mut prof_pairs: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    let mut route_deltas: Vec<RouteDelta> = Vec::new();

    for (id, base) in &base_agg {
        let Some(cur) = cur_agg.get(id) else {
            continue;
        };
        if !base.ok || !cur.ok {
            continue;
        }
        parity.compared_ids += 1;
        let mut metrics = Vec::new();
        let mut details = Vec::new();
        macro_rules! check_int {
            ($field:ident) => {
                if base.$field != cur.$field {
                    parity.$field += 1;
                    metrics.push(stringify!($field).to_owned());
                    details.push(format!(
                        "{}: {} -> {}",
                        stringify!($field),
                        base.$field,
                        cur.$field
                    ));
                }
            };
        }
        check_int!(distance_m);
        check_int!(ascend_m);
        check_int!(plain_ascend_m);
        check_int!(cost);
        check_int!(energy_j);
        check_int!(voice_hints);
        check_int!(track_points);
        if (base.time_s - cur.time_s).abs() > 1e-9 {
            parity.time_s += 1;
            metrics.push("time_s".to_owned());
            details.push(format!("time_s: {} -> {}", base.time_s, cur.time_s));
        }
        match (&base.geometry_sha256, &cur.geometry_sha256) {
            (Some(b), Some(c)) if b != c => {
                parity.geometry_sha256 += 1;
                metrics.push("geometry_sha256".to_owned());
                details.push(format!("geometry_sha256: {b} -> {c}"));
            }
            (Some(_), None) | (None, Some(_)) => {
                if strict_parity {
                    parity.geometry_sha256 += 1;
                    metrics.push("geometry_sha256".to_owned());
                    details.push("geometry_sha256: missing on one side".to_owned());
                } else {
                    parity.missing_hash_skips += 1;
                }
            }
            (None, None) => {
                if strict_parity {
                    parity.geometry_sha256 += 1;
                    metrics.push("geometry_sha256".to_owned());
                    details.push("geometry_sha256: missing on both sides".to_owned());
                } else {
                    parity.missing_hash_skips += 1;
                }
            }
            _ => {}
        }
        match (&base.formatted_sha256, &cur.formatted_sha256) {
            (Some(b), Some(c)) if b != c => {
                parity.formatted_sha256 += 1;
                metrics.push("formatted_sha256".to_owned());
                details.push(format!("formatted_sha256: {b} -> {c}"));
            }
            (Some(_), None) | (None, Some(_)) => {
                if strict_parity {
                    parity.formatted_sha256 += 1;
                    metrics.push("formatted_sha256".to_owned());
                    details.push("formatted_sha256: missing on one side".to_owned());
                } else {
                    parity.missing_hash_skips += 1;
                }
            }
            (None, None) => {
                if strict_parity {
                    parity.formatted_sha256 += 1;
                    metrics.push("formatted_sha256".to_owned());
                    details.push("formatted_sha256: missing on both sides".to_owned());
                } else {
                    parity.missing_hash_skips += 1;
                }
            }
            _ => {}
        }
        if !metrics.is_empty() {
            parity.total_mismatches += 1;
            parity.mismatches.push(ParityMismatch {
                id: id.clone(),
                metrics,
                details,
            });
        }

        let pair = (base.latency_ms, cur.latency_ms);
        all_pairs.push(pair);
        cat_pairs
            .entry(cur.category.clone())
            .or_default()
            .push(pair);
        prof_pairs
            .entry(cur.profile.clone())
            .or_default()
            .push(pair);
        let delta_ms = cur.latency_ms - base.latency_ms;
        let delta_pct = if base.latency_ms.abs() > 1e-12 {
            delta_ms / base.latency_ms * 100.0
        } else {
            0.0
        };
        route_deltas.push(RouteDelta {
            id: id.clone(),
            category: cur.category.clone(),
            profile: cur.profile.clone(),
            baseline_ms: base.latency_ms,
            candidate_ms: cur.latency_ms,
            delta_ms,
            delta_pct,
        });
    }

    let compare_group = |(name, pairs): (String, Vec<(f64, f64)>)| {
        (name, compare_latencies(&pairs, threshold_pct, seed))
    };
    let overall = compare_latencies(&all_pairs, threshold_pct, seed);
    let by_category = cat_pairs.into_iter().map(compare_group).collect();
    let by_profile = prof_pairs.into_iter().map(compare_group).collect();

    route_deltas.sort_by(|a, b| {
        b.delta_pct
            .total_cmp(&a.delta_pct)
            .then_with(|| a.id.cmp(&b.id))
    });
    let top_regressions: Vec<RouteDelta> = route_deltas
        .iter()
        .filter(|d| d.delta_pct > 0.0)
        .take(10)
        .cloned()
        .collect();
    let mut improvements: Vec<RouteDelta> = route_deltas
        .iter()
        .filter(|d| d.delta_pct < 0.0)
        .cloned()
        .collect();
    improvements.sort_by(|a, b| {
        a.delta_pct
            .total_cmp(&b.delta_pct)
            .then_with(|| a.id.cmp(&b.id))
    });
    let top_improvements = improvements.into_iter().take(10).collect();

    let throughput_change_pct = if baseline.routes_per_sec.abs() > 1e-12 {
        (current.routes_per_sec - baseline.routes_per_sec) / baseline.routes_per_sec * 100.0
    } else {
        0.0
    };

    let has_paired_totals = (baseline.tile_io.is_some() && current.tile_io.is_some())
        || (baseline.alloc.is_some() && current.alloc.is_some());
    let totals_not_comparable_reason = if has_paired_totals {
        totals_comparability_error(current, baseline, &missing_ids, &extra_ids)
    } else {
        None
    };
    let (tile_io, alloc) = if totals_not_comparable_reason.is_some() {
        (None, None)
    } else {
        let tile_io = match (baseline.tile_io, current.tile_io) {
            (Some(base), Some(cur)) => Some(TileIoComparison {
                tiles_read: CountDelta::new(base.tiles_read, cur.tiles_read),
                bytes_read: CountDelta::new(base.bytes_read, cur.bytes_read),
                tile_cache_hits: CountDelta::new(base.tile_cache_hits, cur.tile_cache_hits),
                tile_cache_misses: CountDelta::new(base.tile_cache_misses, cur.tile_cache_misses),
                tile_cache_evictions: CountDelta::new(
                    base.tile_cache_evictions,
                    cur.tile_cache_evictions,
                ),
            }),
            _ => None,
        };
        let alloc = match (baseline.alloc, current.alloc) {
            (Some(base), Some(cur)) => Some(AllocComparison {
                total_allocations: CountDelta::new(base.total_allocations, cur.total_allocations),
                total_allocated_bytes: CountDelta::new(
                    base.total_allocated_bytes,
                    cur.total_allocated_bytes,
                ),
                max_peak_live_bytes: match (base.max_peak_live_bytes, cur.max_peak_live_bytes) {
                    (Some(b), Some(c)) => Some(CountDelta::new(b, c)),
                    _ => None,
                },
            }),
            _ => None,
        };
        (tile_io, alloc)
    };

    let status_regression_count = status_regressions.len();
    let status_fix_count = status_fixes.len();
    ComparisonReport {
        baseline_path: baseline_path.display().to_string(),
        baseline_schema_version: baseline.schema_version,
        baseline_meta: baseline.meta.clone(),
        threshold_pct,
        baseline_routes_per_sec: baseline.routes_per_sec,
        current_routes_per_sec: current.routes_per_sec,
        throughput_change_pct,
        missing_ids,
        extra_ids,
        status_regressions,
        status_fixes,
        status_regression_count,
        status_fix_count,
        parity,
        overall,
        by_category,
        by_profile,
        top_regressions,
        top_improvements,
        totals_not_comparable_reason,
        tile_io,
        alloc,
    }
}

fn print_comparison(cmp: &ComparisonReport) {
    println!("\n=== Baseline Comparison vs {} ===", cmp.baseline_path);
    println!(
        "Throughput: {:.2} -> {:.2} routes/s ({:+.2}%)",
        cmp.baseline_routes_per_sec, cmp.current_routes_per_sec, cmp.throughput_change_pct
    );
    println!("Overall {}", cmp.overall);
    println!(
        "Functional parity: missing_ids={}, extra_ids={}, status_regressions={}, status_fixes={}, metric_mismatches={}",
        cmp.missing_ids.len(),
        cmp.extra_ids.len(),
        cmp.status_regression_count,
        cmp.status_fix_count,
        cmp.parity.total_mismatches
    );
    println!(
        "Parity detail: distance={} ascend={} plain_ascend={} cost={} time={} energy={} voice_hints={} track_points={} geometry_sha={} formatted_sha={} (compared={}, hash_skips={})",
        cmp.parity.distance_m,
        cmp.parity.ascend_m,
        cmp.parity.plain_ascend_m,
        cmp.parity.cost,
        cmp.parity.time_s,
        cmp.parity.energy_j,
        cmp.parity.voice_hints,
        cmp.parity.track_points,
        cmp.parity.geometry_sha256,
        cmp.parity.formatted_sha256,
        cmp.parity.compared_ids,
        cmp.parity.missing_hash_skips,
    );
    if !cmp.missing_ids.is_empty() {
        println!("Missing IDs (baseline only): {}", cmp.missing_ids.join(", "));
    }
    if !cmp.extra_ids.is_empty() {
        println!("Extra IDs (current only): {}", cmp.extra_ids.join(", "));
    }
    if !cmp.status_regressions.is_empty() {
        println!(
            "Status regressions: {}",
            cmp.status_regressions.join(", ")
        );
    }
    if !cmp.status_fixes.is_empty() {
        println!("Status fixes: {}", cmp.status_fixes.join(", "));
    }

    if let Some(reason) = &cmp.totals_not_comparable_reason {
        println!("\n--- Deterministic Tile I/O & Allocations ---");
        println!("  not comparable: {reason}");
    }
    if let Some(io) = &cmp.tile_io {
        println!("\n--- Deterministic Tile I/O & Cache ---");
        println!(
            "  tiles_read:           {} -> {} ({:+}, {})",
            io.tiles_read.baseline,
            io.tiles_read.candidate,
            io.tiles_read.delta,
            io.tiles_read.fmt_pct()
        );
        println!(
            "  bytes_read:           {} -> {} ({:+}, {})",
            io.bytes_read.baseline,
            io.bytes_read.candidate,
            io.bytes_read.delta,
            io.bytes_read.fmt_pct()
        );
        println!(
            "  tile_cache_hits:      {} -> {} ({:+}, {})",
            io.tile_cache_hits.baseline,
            io.tile_cache_hits.candidate,
            io.tile_cache_hits.delta,
            io.tile_cache_hits.fmt_pct()
        );
        println!(
            "  tile_cache_misses:    {} -> {} ({:+}, {})",
            io.tile_cache_misses.baseline,
            io.tile_cache_misses.candidate,
            io.tile_cache_misses.delta,
            io.tile_cache_misses.fmt_pct()
        );
        println!(
            "  tile_cache_evictions: {} -> {} ({:+}, {})",
            io.tile_cache_evictions.baseline,
            io.tile_cache_evictions.candidate,
            io.tile_cache_evictions.delta,
            io.tile_cache_evictions.fmt_pct()
        );
    }
    if let Some(alloc) = &cmp.alloc {
        println!("\n--- Deterministic Allocations ---");
        println!(
            "  total_allocations:     {} -> {} ({:+}, {})",
            alloc.total_allocations.baseline,
            alloc.total_allocations.candidate,
            alloc.total_allocations.delta,
            alloc.total_allocations.fmt_pct()
        );
        println!(
            "  total_allocated_bytes: {} -> {} ({:+}, {})",
            alloc.total_allocated_bytes.baseline,
            alloc.total_allocated_bytes.candidate,
            alloc.total_allocated_bytes.delta,
            alloc.total_allocated_bytes.fmt_pct()
        );
        if let Some(peak) = &alloc.max_peak_live_bytes {
            println!(
                "  max_peak_live_bytes:   {} -> {} ({:+}, {})",
                peak.baseline,
                peak.candidate,
                peak.delta,
                peak.fmt_pct()
            );
        }
    }

    if !cmp.by_category.is_empty() {
        println!("\n--- By Category ---");
        for (name, result) in &cmp.by_category {
            println!("{name:<28} {result}");
        }
    }
    if !cmp.by_profile.is_empty() {
        println!("\n--- By Profile ---");
        for (name, result) in &cmp.by_profile {
            println!("{name:<28} {result}");
        }
    }
    if !cmp.top_regressions.is_empty() {
        println!("\n--- Top 10 Regressions ---");
        for delta in &cmp.top_regressions {
            println!(
                "  {:>+8.2}% | {:>8.2}ms -> {:>8.2}ms | {:<42} | {:<14} | {}",
                delta.delta_pct,
                delta.baseline_ms,
                delta.candidate_ms,
                delta.id,
                delta.category,
                delta.profile
            );
        }
    }
    if !cmp.top_improvements.is_empty() {
        println!("\n--- Top 10 Improvements ---");
        for delta in &cmp.top_improvements {
            println!(
                "  {:>+8.2}% | {:>8.2}ms -> {:>8.2}ms | {:<42} | {:<14} | {}",
                delta.delta_pct,
                delta.baseline_ms,
                delta.candidate_ms,
                delta.id,
                delta.category,
                delta.profile
            );
        }
    }
}

fn print_stats_table(title: &str, rows: &BTreeMap<String, LatencyStats>) {
    println!("\n=== {title} ===");
    println!(
        "{:<28} {:>6} {:>6} {:>8} {:>8} {:>8} {:>8} {:>8} {:>10}",
        "Group", "Pass", "Fail", "Mean", "p50", "p95", "p99", "Max", "Dist(km)"
    );
    println!("{}", "-".repeat(108));
    for (name, s) in rows {
        println!(
            "{:<28} {:>6} {:>6} {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>10.1}",
            name,
            s.pass,
            s.fail,
            s.mean_ms,
            s.p50_ms,
            s.p95_ms,
            s.p99_ms,
            s.max_ms,
            s.total_distance_m / 1000.0
        );
    }
}

fn render_stats_md(md: &mut String, map: &BTreeMap<String, LatencyStats>) {
    md.push_str("| Group | Pass | Fail | Mean (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) | Dist (km) |\n");
    md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    for (k, s) in map {
        md.push_str(&format!(
            "| `{k}` | {} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1} |\n",
            s.pass,
            s.fail,
            s.mean_ms,
            s.p50_ms,
            s.p95_ms,
            s.p99_ms,
            s.max_ms,
            s.total_distance_m / 1000.0
        ));
    }
    md.push('\n');
}

fn render_groups_md(md: &mut String, heading: &str, map: &BTreeMap<String, LatencyComparison>) {
    md.push_str(&format!("### {heading}\n\n"));
    md.push_str("| Group | Comparison |\n|---|---|\n");
    for (name, result) in map {
        md.push_str(&format!("| `{name}` | {result} |\n"));
    }
    md.push('\n');
}

fn render_comparison_md(md: &mut String, cmp: &ComparisonReport) {
    md.push_str(&format!(
        "## Baseline Comparison vs `{}`\n\n",
        cmp.baseline_path
    ));
    md.push_str(&format!(
        "- **Baseline schema:** v{} | **Threshold:** ±{:.1}%\n",
        cmp.baseline_schema_version, cmp.threshold_pct
    ));
    md.push_str(&format!(
        "- **Throughput:** {:.2} -> {:.2} routes/s ({:+.2}%)\n",
        cmp.baseline_routes_per_sec, cmp.current_routes_per_sec, cmp.throughput_change_pct
    ));
    md.push_str(&format!("- **Overall:** {}\n", cmp.overall));
    md.push_str(&format!(
        "- **IDs:** missing={} extra={} | **Status:** regressions={} fixes={}\n",
        cmp.missing_ids.len(),
        cmp.extra_ids.len(),
        cmp.status_regression_count,
        cmp.status_fix_count
    ));
    md.push_str(&format!(
        "- **Parity:** compared={} mismatched_routes={} hash_skips={}\n\n",
        cmp.parity.compared_ids, cmp.parity.total_mismatches, cmp.parity.missing_hash_skips
    ));

    md.push_str("### Functional Parity\n\n");
    md.push_str("| Metric | Diff Count |\n|---|---:|\n");
    md.push_str(&format!("| `distance_m` | {} |\n", cmp.parity.distance_m));
    md.push_str(&format!("| `ascend_m` | {} |\n", cmp.parity.ascend_m));
    md.push_str(&format!(
        "| `plain_ascend_m` | {} |\n",
        cmp.parity.plain_ascend_m
    ));
    md.push_str(&format!("| `cost` | {} |\n", cmp.parity.cost));
    md.push_str(&format!("| `time_s` | {} |\n", cmp.parity.time_s));
    md.push_str(&format!("| `energy_j` | {} |\n", cmp.parity.energy_j));
    md.push_str(&format!("| `voice_hints` | {} |\n", cmp.parity.voice_hints));
    md.push_str(&format!(
        "| `track_points` | {} |\n",
        cmp.parity.track_points
    ));
    md.push_str(&format!(
        "| `geometry_sha256` | {} |\n",
        cmp.parity.geometry_sha256
    ));
    md.push_str(&format!(
        "| `formatted_sha256` | {} |\n\n",
        cmp.parity.formatted_sha256
    ));
    if !cmp.missing_ids.is_empty() {
        md.push_str(&format!(
            "**Missing IDs:** {}\n\n",
            cmp.missing_ids.join(", ")
        ));
    }
    if !cmp.extra_ids.is_empty() {
        md.push_str(&format!("**Extra IDs:** {}\n\n", cmp.extra_ids.join(", ")));
    }
    if !cmp.status_regressions.is_empty() {
        md.push_str(&format!(
            "**Status regressions:** {}\n\n",
            cmp.status_regressions.join(", ")
        ));
    }
    if !cmp.status_fixes.is_empty() {
        md.push_str(&format!(
            "**Status fixes:** {}\n\n",
            cmp.status_fixes.join(", ")
        ));
    }
    if !cmp.parity.mismatches.is_empty() {
        md.push_str("**Parity mismatches (first 50):**\n\n");
        for mismatch in cmp.parity.mismatches.iter().take(50) {
            md.push_str(&format!(
                "- `{}`: {}\n",
                mismatch.id,
                mismatch.metrics.join(", ")
            ));
        }
        md.push('\n');
    }

    if let Some(reason) = &cmp.totals_not_comparable_reason {
        md.push_str("### Deterministic Tile I/O & Allocations\n\n");
        md.push_str(&format!("_Not comparable: {reason}_\n\n"));
    }
    if let Some(io) = &cmp.tile_io {
        md.push_str("### Deterministic Tile I/O & Cache\n\n");
        md.push_str("| Metric | Baseline | Candidate | Δ | Δ % |\n|---|---:|---:|---:|---:|\n");
        for (name, d) in [
            ("tiles_read", io.tiles_read),
            ("bytes_read", io.bytes_read),
            ("tile_cache_hits", io.tile_cache_hits),
            ("tile_cache_misses", io.tile_cache_misses),
            ("tile_cache_evictions", io.tile_cache_evictions),
        ] {
            md.push_str(&format!(
                "| `{name}` | {} | {} | {:+} | {} |\n",
                d.baseline,
                d.candidate,
                d.delta,
                d.fmt_pct()
            ));
        }
        md.push('\n');
    }
    if let Some(alloc) = &cmp.alloc {
        md.push_str("### Deterministic Allocations\n\n");
        md.push_str("| Metric | Baseline | Candidate | Δ | Δ % |\n|---|---:|---:|---:|---:|\n");
        md.push_str(&format!(
            "| `total_allocations` | {} | {} | {:+} | {} |\n",
            alloc.total_allocations.baseline,
            alloc.total_allocations.candidate,
            alloc.total_allocations.delta,
            alloc.total_allocations.fmt_pct()
        ));
        md.push_str(&format!(
            "| `total_allocated_bytes` | {} | {} | {:+} | {} |\n",
            alloc.total_allocated_bytes.baseline,
            alloc.total_allocated_bytes.candidate,
            alloc.total_allocated_bytes.delta,
            alloc.total_allocated_bytes.fmt_pct()
        ));
        if let Some(peak) = alloc.max_peak_live_bytes {
            md.push_str(&format!(
                "| `max_peak_live_bytes` | {} | {} | {:+} | {} |\n",
                peak.baseline,
                peak.candidate,
                peak.delta,
                peak.fmt_pct()
            ));
        }
        md.push('\n');
    }

    if !cmp.by_category.is_empty() {
        render_groups_md(md, "By Category", &cmp.by_category);
    }
    if !cmp.by_profile.is_empty() {
        render_groups_md(md, "By Profile", &cmp.by_profile);
    }

    if !cmp.top_regressions.is_empty() {
        md.push_str("### Top 10 Regressions\n\n");
        md.push_str("| Route | Category | Profile | Baseline (ms) | Candidate (ms) | Delta % |\n|---|---|---|---:|---:|---:|\n");
        for delta in &cmp.top_regressions {
            md.push_str(&format!(
                "| `{}` | {} | {} | {:.2} | {:.2} | {:+.2}% |\n",
                delta.id,
                delta.category,
                delta.profile,
                delta.baseline_ms,
                delta.candidate_ms,
                delta.delta_pct
            ));
        }
        md.push('\n');
    }
    if !cmp.top_improvements.is_empty() {
        md.push_str("### Top 10 Improvements\n\n");
        md.push_str("| Route | Category | Profile | Baseline (ms) | Candidate (ms) | Delta % |\n|---|---|---|---:|---:|---:|\n");
        for delta in &cmp.top_improvements {
            md.push_str(&format!(
                "| `{}` | {} | {} | {:.2} | {:.2} | {:+.2}% |\n",
                delta.id,
                delta.category,
                delta.profile,
                delta.baseline_ms,
                delta.candidate_ms,
                delta.delta_pct
            ));
        }
        md.push('\n');
    }
}

fn stage_medians(results: &[RouteResult]) -> [f64; 5] {
    let mut stages: [Vec<f64>; 5] = std::array::from_fn(|_| Vec::with_capacity(results.len()));
    for r in results {
        stages[0].push(r.parse_ms);
        stages[1].push(r.profile_ms);
        stages[2].push(r.route_ms);
        stages[3].push(r.format_ms);
        stages[4].push(result_latency(r));
    }
    stages.map(|mut v| {
        v.sort_by(|a, b| a.total_cmp(b));
        quantile(&v, 0.5)
    })
}

fn stage_means(results: &[RouteResult]) -> [f64; 5] {
    let count = results.len().max(1) as f64;
    let mut sums = [0.0; 5];
    for r in results {
        sums[0] += r.parse_ms;
        sums[1] += r.profile_ms;
        sums[2] += r.route_ms;
        sums[3] += r.format_ms;
        sums[4] += result_latency(r);
    }
    sums.map(|v| v / count)
}

fn render_markdown(report: &SuiteReport) -> String {
    let mut md = String::new();
    md.push_str(&format!(
        "# BRouter Route Suite Report: `{}`\n\n",
        report.suite_name
    ));
    md.push_str("## Metadata\n\n");
    md.push_str(&format!(
        "- **Tool:** `{}` {} (report schema v{})\n",
        report.meta.tool, report.meta.tool_version, report.schema_version
    ));
    md.push_str(&format!(
        "- **Git:** `{}`{}\n",
        report.meta.git_sha,
        if report.meta.git_dirty {
            " (dirty)"
        } else {
            ""
        }
    ));
    md.push_str(&format!(
        "- **Rustc:** `{}` | **BRouter:** `{}`\n",
        report.meta.rustc_version, report.meta.brouter_version
    ));
    md.push_str(&format!(
        "- **Run config:** threads={}, trials={}, cache_mode=`{}`, tile_cache={} MiB, preset={}, stratified={}, seed={}, warmup=`{}`, hash_output={}\n",
        report.meta.threads,
        report.meta.trials,
        report.meta.cache_mode,
        report.meta.tile_cache_mib,
        report.meta.preset.as_deref().unwrap_or("none"),
        report
            .meta
            .stratified
            .map_or_else(|| "none".to_owned(), |n| n.to_string()),
        report.meta.seed,
        report.meta.warmup,
        report.meta.hash_output
    ));
    md.push_str(&format!(
        "- **Suite:** `{}` | **Segments:** `{}`\n\n",
        report.suite_path, report.segments_dir
    ));

    md.push_str(&format!(
        "- **Passed / Total:** {}/{} ({} failed)\n",
        report.overall.pass, report.overall.count, report.overall.fail
    ));
    md.push_str(&format!(
        "- **Wall time:** {:.2}s ({:.2} routes/s)\n",
        report.wall_time_secs, report.routes_per_sec
    ));
    md.push_str(&format!(
        "- **Latency:** mean={:.2}ms, median/p50={:.2}ms, q25={:.2}ms, q75={:.2}ms, IQR={:.2}ms, MAD={:.2}ms, stddev={:.2}ms, CV={:.4}, p90={:.2}ms, p95={:.2}ms, p99={:.2}ms, min={:.2}ms, max={:.2}ms\n",
        report.overall.mean_ms,
        report.overall.median_ms,
        report.overall.q25_ms,
        report.overall.q75_ms,
        report.overall.iqr_ms,
        report.overall.mad_ms,
        report.overall.stddev_ms,
        report.overall.cv,
        report.overall.p90_ms,
        report.overall.p95_ms,
        report.overall.p99_ms,
        report.overall.min_ms,
        report.overall.max_ms
    ));
    md.push_str(&format!(
        "- **Total routed distance:** {:.1} km | **Memory (MiB):** idle={:.1}, warm={:.1}, steady_median={:.1}, peak={:.1}, HWM={:.1}\n",
        report.overall.total_distance_m / 1000.0,
        report.memory.idle_mb,
        report.memory.warm_mb,
        report.memory.steady_median_mb,
        report.memory.peak_mb,
        report.memory.hwm_mb
    ));
    if let Some(io) = &report.tile_io {
        md.push_str(&format!(
            "- **Tile I/O & cache:** tiles_read={}, bytes_read={}, hits={}, misses={}, evictions={}, entries={}, used_bytes={}, hit_rate={:.2}%\n",
            io.tiles_read,
            io.bytes_read,
            io.tile_cache_hits,
            io.tile_cache_misses,
            io.tile_cache_evictions,
            io.tile_cache_entries,
            io.tile_cache_used_bytes,
            io.tile_cache_hit_rate_pct
        ));
    }
    if let Some(alloc) = &report.alloc {
        let mut line = format!(
            "- **Allocations:** total_allocations={}, total_allocated_bytes={}",
            alloc.total_allocations, alloc.total_allocated_bytes
        );
        if let (Some(max_peak), Some(med_alloc), Some(med_peak)) = (
            alloc.max_peak_live_bytes,
            alloc.median_allocated_bytes,
            alloc.median_peak_live_bytes,
        ) {
            line.push_str(&format!(
                ", max_peak_live_bytes={max_peak}, median_allocated_bytes={med_alloc}, median_peak_live_bytes={med_peak}"
            ));
        }
        line.push('\n');
        md.push_str(&line);
    }
    md.push('\n');

    let medians = stage_medians(&report.results);
    let means = stage_means(&report.results);
    md.push_str("## Stage Timing Summary\n\n");
    md.push_str("| Stage | Mean (ms) | Median (ms) |\n|---|---:|---:|\n");
    for (idx, name) in ["parse", "profile", "route", "format", "total"]
        .iter()
        .enumerate()
    {
        md.push_str(&format!(
            "| `{name}` | {:.3} | {:.3} |\n",
            means[idx], medians[idx]
        ));
    }
    md.push('\n');

    for (heading, map) in [
        ("By Category", &report.by_category),
        ("By Profile", &report.by_profile),
        ("By Distance Bucket", &report.by_distance_bucket),
    ] {
        md.push_str(&format!("## {heading}\n\n"));
        render_stats_md(&mut md, map);
    }

    if let Some(cmp) = &report.comparison {
        render_comparison_md(&mut md, cmp);
    }
    md
}

fn selection_warning(cli: &Cli) {
    if cli.limit.is_some()
        && cli.preset.is_none()
        && cli.stratified.is_none()
        && cli.category.is_empty()
    {
        eprintln!(
            "warning: --limit is used without --preset, --stratified, or --category; results may not be representative"
        );
    }
}

fn select_routes(suite: &RouteSuite, cli: &Cli) -> Result<(Vec<RouteCase>, Option<String>), String> {
    let mut selected: Vec<RouteCase> = suite
        .routes
        .iter()
        .filter(|r| cli.category.is_empty() || cli.category.iter().any(|c| c == &r.category))
        .filter(|r| cli.profile.is_empty() || cli.profile.iter().any(|p| p == &r.profile))
        .filter(|r| {
            cli.tag.is_empty() || cli.tag.iter().any(|t| r.tags.iter().any(|rt| rt == t))
        })
        .filter(|r| {
            cli.id_prefix
                .as_ref()
                .is_none_or(|pref| r.id.starts_with(pref))
        })
        .cloned()
        .collect();

    let mut resolved_preset_name: Option<String> = None;
    if let Some(requested) = &cli.preset {
        let (name, ids) = resolve_preset(suite, requested)?;
        resolved_preset_name = Some(name);
        if let Some(ids) = ids {
            let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
            let known_ids: HashSet<&str> = suite.routes.iter().map(|r| r.id.as_str()).collect();
            for id in &ids {
                if !known_ids.contains(id.as_str()) {
                    eprintln!("warning: preset `{requested}` references missing route id `{id}`");
                }
            }
            selected.retain(|r| id_set.contains(r.id.as_str()));
        }
    }

    if let Some(n) = cli.stratified {
        let strata: Vec<(String, String)> = selected
            .iter()
            .map(|r| (r.category.clone(), r.profile.clone()))
            .collect();
        let count = n.min(selected.len());
        let order = stratified_indices(&strata, count, cli.seed);
        let picked: Vec<RouteCase> =
            order.into_iter().map(|idx| selected[idx].clone()).collect();
        selected = picked;
    }

    if cli.offset > 0 {
        selected = selected.into_iter().skip(cli.offset).collect();
    }
    if let Some(limit) = cli.limit {
        selected.truncate(limit);
    }
    if let Some(seed) = cli.shuffle {
        let keys: Vec<String> = selected.iter().map(|r| r.id.clone()).collect();
        let order = sha256_keyed_shuffle(&keys, seed);
        let original = selected;
        selected = order
            .into_iter()
            .map(|idx| original[idx].clone())
            .collect();
    }
    Ok((selected, resolved_preset_name))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    selection_warning(&cli);

    let raw = match fs::read_to_string(&cli.suite) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to read suite {}: {e}", cli.suite.display());
            return ExitCode::FAILURE;
        }
    };
    let suite: RouteSuite = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to parse suite {}: {e}", cli.suite.display());
            return ExitCode::FAILURE;
        }
    };

    if cli.list_presets {
        print_presets(&suite);
        return ExitCode::SUCCESS;
    }

    let warmup_spec = match parse_warmup(&cli.warmup) {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut cache_mode = match CacheMode::parse(&cli.cache_mode) {
        Ok(mode) => mode,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if cli.cold_cache {
        cache_mode = CacheMode::TileDisabled;
    }
    let hash_output = cli.hash_output && !cli.no_hash_output;
    if cli.strict_parity && !hash_output {
        eprintln!("error: --strict-parity requires output hashing (remove --no-hash-output)");
        return ExitCode::FAILURE;
    }
    if (cli.fail_on_regression || cli.fail_on_parity || cli.strict_parity)
        && cli.compare_baseline.is_none()
    {
        eprintln!(
            "error: --fail-on-regression, --fail-on-parity and --strict-parity need --compare-baseline"
        );
        return ExitCode::from(2);
    }

    // Read/parse the baseline up front so unreadable or malformed baselines fail immediately.
    let baseline = if let Some(path) = &cli.compare_baseline {
        match load_baseline(path) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("Baseline comparison error: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let (selected, resolved_preset_name) = match select_routes(&suite, &cli) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Route selection error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if selected.is_empty() {
        eprintln!("No routes matched the supplied filters.");
        return ExitCode::FAILURE;
    }

    let lookups_path = cli.profiles.join("lookups.dat");
    let profiles = match ProfileStore::new(&lookups_path, &cli.profiles, None, None) {
        Ok(p) => Arc::new(p),
        Err(e) => {
            eprintln!(
                "Failed to load profiles from {}: {e}",
                cli.profiles.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let threads = cli.threads.max(1);
    let trials = cli.trials.max(1);
    let calibrating = cli.calibrate_out.is_some();
    let source_cache_bytes = if cache_mode == CacheMode::TileDisabled {
        0
    } else {
        cli.tile_cache_mib.saturating_mul(1024 * 1024)
    };
    let shared_counting: Option<Arc<CountingSegmentSource>> = match cache_mode {
        CacheMode::ColdSource => None,
        CacheMode::Warm | CacheMode::TileDisabled => Some(Arc::new(CountingSegmentSource::new(
            FileSegmentSource::new(&cli.segments).with_tile_cache_bytes(source_cache_bytes),
        ))),
    };
    let shared_source: Option<Arc<dyn SegmentSource>> = shared_counting
        .as_ref()
        .map(|s| Arc::clone(s) as Arc<dyn SegmentSource>);
    let cold_io_totals = Arc::new(TileIoTotals::default());
    let tile_cache_mib = if cache_mode == CacheMode::TileDisabled {
        0
    } else {
        cli.tile_cache_mib
    };
    let alloc_stats_enabled = cfg!(feature = "alloc-stats");
    let measure_per_route_alloc = alloc_stats_enabled && threads == 1;
    if alloc_stats_enabled && threads > 1 {
        eprintln!(
            "note: --features alloc-stats with --threads {threads} only emits aggregate process-wide total_allocations/total_allocated_bytes; use --threads 1 for deterministic per-route and peak-live-heap stats"
        );
    }

    let env = ExecEnv {
        shared_source: shared_source.as_ref(),
        cold_io_totals: None,
        segments_dir: &cli.segments,
        fresh_cache_bytes: source_cache_bytes,
        profiles: profiles.as_ref(),
        timeout_ms: cli.timeout_ms,
        hash_output,
        leg_helper: threads > 1,
        measure_alloc: false,
    };

    if !cli.quiet {
        println!(
            "Running suite `{}`: {} routes x {} trial(s) | threads={} | cache_mode={} ({} MiB) | preset={} | segments={}",
            suite.name,
            selected.len(),
            trials,
            threads,
            cache_mode.label(),
            tile_cache_mib,
            resolved_preset_name.as_deref().unwrap_or("none"),
            cli.segments.display()
        );
    }

    let idle_mb = read_proc_memory_mb().map_or(0.0, |(rss, _)| rss);

    // Optional untimed warmup (parallelized across `threads` when > 1 so all workers warm up)
    let warmup_cases: &[RouteCase] = match warmup_spec {
        WarmupSpec::Count(0) => &[],
        WarmupSpec::Count(n) => &selected[..n.min(selected.len())],
        WarmupSpec::All => &selected[..],
    };
    if !warmup_cases.is_empty() {
        if !cli.quiet {
            println!(
                "Warming up on {} selected routes (threads={})...",
                warmup_cases.len(),
                threads
            );
        }
        let warm_env = ExecEnv {
            hash_output: false,
            ..env
        };
        if threads <= 1 || warmup_cases.len() <= 1 {
            for case in warmup_cases {
                let _ = execute_case(case, &warm_env, 0, true);
            }
        } else {
            let warm_next = AtomicUsize::new(0);
            let n_workers = threads.min(warmup_cases.len());
            std::thread::scope(|scope| {
                for _ in 0..n_workers {
                    scope.spawn(|| {
                        loop {
                            let i = warm_next.fetch_add(1, Ordering::Relaxed);
                            if i >= warmup_cases.len() {
                                break;
                            }
                            let _ = execute_case(&warmup_cases[i], &warm_env, 0, true);
                        }
                    });
                }
            });
        }
    }
    let warm_mb = read_proc_memory_mb().map_or(idle_mb, |(rss, _)| rss);

    // Reset tile I/O counters and snapshot tile cache counters right after warmup so measured
    // stats exclude warmup traffic.
    let cache_before = shared_counting.as_ref().map(|s| {
        s.reset_io_counters();
        s.tile_cache_stats()
    });
    let measured_env = ExecEnv {
        cold_io_totals: (cache_mode == CacheMode::ColdSource).then_some(cold_io_totals.as_ref()),
        measure_alloc: measure_per_route_alloc,
        ..env
    };

    // Build work queue with explicit trial indices so duplicate route IDs are never overwritten.
    let mut work: Vec<(usize, RouteCase)> = Vec::with_capacity(selected.len() * trials);
    for trial in 0..trials {
        for case in &selected {
            work.push((trial, case.clone()));
        }
    }
    let total_work = work.len();
    let work = Arc::new(work);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let done_count = Arc::new(AtomicUsize::new(0));
    let fail_count = Arc::new(AtomicUsize::new(0));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let results: Arc<Mutex<Vec<(usize, RouteResult)>>> =
        Arc::new(Mutex::new(Vec::with_capacity(total_work)));

    // Skip the background RSS polling thread when collecting deterministic single-threaded
    // allocation stats so off-thread `/proc/self/status` reads do not pollute the counters.
    let sampler = (!measure_per_route_alloc).then(RssSampler::start);
    #[cfg(feature = "alloc-stats")]
    let alloc_before = (!measure_per_route_alloc).then(|| stats_alloc::INSTRUMENTED_SYSTEM.stats());
    let wall_t0 = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let work = Arc::clone(&work);
            let next_idx = Arc::clone(&next_idx);
            let done_count = Arc::clone(&done_count);
            let fail_count = Arc::clone(&fail_count);
            let stop_flag = Arc::clone(&stop_flag);
            let results = Arc::clone(&results);
            let quiet = cli.quiet;
            let fail_fast = cli.fail_fast;

            scope.spawn(move || {
                loop {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= work.len() {
                        break;
                    }
                    let (trial, case) = &work[idx];
                    let res = execute_case(case, &measured_env, *trial, calibrating);
                    if !res.ok {
                        fail_count.fetch_add(1, Ordering::Relaxed);
                        if !quiet {
                            eprintln!(
                                "FAIL [{}] ({}, {}, trial {}): {}",
                                res.id,
                                res.category,
                                res.profile,
                                res.trial,
                                res.error.as_deref().unwrap_or("unknown")
                            );
                        }
                        if fail_fast {
                            stop_flag.store(true, Ordering::Relaxed);
                        }
                    }
                    let finished = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                    if !quiet && (finished.is_multiple_of(100) || finished == work.len()) {
                        let fails = fail_count.load(Ordering::Relaxed);
                        println!(
                            "Progress: {finished}/{} ({fails} failed) [{:.1}s elapsed]",
                            work.len(),
                            wall_t0.elapsed().as_secs_f64()
                        );
                    }
                    results.lock().unwrap().push((idx, res));
                }
            });
        }
    });
    let wall_secs = wall_t0.elapsed().as_secs_f64();
    #[cfg(feature = "alloc-stats")]
    let process_alloc_after =
        alloc_before.map(|before| (before, stats_alloc::INSTRUMENTED_SYSTEM.stats()));
    let memory = sampler
        .and_then(|s| s.finish(idle_mb, warm_mb))
        .unwrap_or_else(|| {
            let (rss, hwm) = read_proc_memory_mb().unwrap_or((warm_mb, warm_mb));
            MemorySnapshot {
                idle_mb,
                warm_mb,
                steady_median_mb: warm_mb,
                peak_mb: rss.max(warm_mb),
                hwm_mb: hwm,
            }
        });
    let tile_io = match (&shared_counting, cache_before) {
        (Some(counting), Some(before)) => {
            let (tiles_read, bytes_read) = counting.io_counts();
            let after = counting.tile_cache_stats();
            Some(TileIoSummary::from_counts(
                tiles_read,
                bytes_read,
                after.hits.saturating_sub(before.hits),
                after.misses.saturating_sub(before.misses),
                after.evictions.saturating_sub(before.evictions),
                after.entries,
                after.used_bytes,
            ))
        }
        _ => Some(cold_io_totals.summary()),
    };

    let mut ordered = results.lock().unwrap().clone();
    ordered.sort_by_key(|(idx, _)| *idx);
    let ordered_results: Vec<RouteResult> = ordered.into_iter().map(|(_, r)| r).collect();

    #[cfg(feature = "alloc-stats")]
    let alloc: Option<AllocSummary> = if measure_per_route_alloc {
        let mut total_allocations = 0u64;
        let mut total_allocated_bytes = 0u64;
        let mut max_peak_live_bytes = 0u64;
        let mut alloc_bytes_samples = Vec::new();
        let mut peak_bytes_samples = Vec::new();
        for r in &ordered_results {
            if let Some(a) = r.alloc {
                total_allocations = total_allocations.saturating_add(a.allocations);
                total_allocated_bytes = total_allocated_bytes.saturating_add(a.allocated_bytes);
                max_peak_live_bytes = max_peak_live_bytes.max(a.peak_live_bytes);
                alloc_bytes_samples.push(a.allocated_bytes as f64);
                peak_bytes_samples.push(a.peak_live_bytes as f64);
            }
        }
        alloc_bytes_samples.sort_by(|a, b| a.total_cmp(b));
        peak_bytes_samples.sort_by(|a, b| a.total_cmp(b));
        Some(AllocSummary {
            total_allocations,
            total_allocated_bytes,
            max_peak_live_bytes: (!peak_bytes_samples.is_empty()).then_some(max_peak_live_bytes),
            median_allocated_bytes: (!alloc_bytes_samples.is_empty())
                .then(|| quantile(&alloc_bytes_samples, 0.5).round() as u64),
            median_peak_live_bytes: (!peak_bytes_samples.is_empty())
                .then(|| quantile(&peak_bytes_samples, 0.5).round() as u64),
        })
    } else {
        process_alloc_after.map(|(before, after)| {
            let (total_allocations, total_allocated_bytes) = stats_alloc_counts(before, after);
            AllocSummary {
                total_allocations,
                total_allocated_bytes,
                max_peak_live_bytes: None,
                median_allocated_bytes: None,
                median_peak_live_bytes: None,
            }
        })
    };
    #[cfg(not(feature = "alloc-stats"))]
    let alloc: Option<AllocSummary> = None;

    let refs: Vec<&RouteResult> = ordered_results.iter().collect();
    let overall = compute_stats(&refs);

    let mut by_cat_items: BTreeMap<String, Vec<&RouteResult>> = BTreeMap::new();
    let mut by_prof_items: BTreeMap<String, Vec<&RouteResult>> = BTreeMap::new();
    let mut by_dist_items: BTreeMap<String, Vec<&RouteResult>> = BTreeMap::new();
    for r in &ordered_results {
        by_cat_items.entry(r.category.clone()).or_default().push(r);
        by_prof_items.entry(r.profile.clone()).or_default().push(r);
        by_dist_items
            .entry(distance_bucket(r).to_owned())
            .or_default()
            .push(r);
    }

    let by_category: BTreeMap<String, LatencyStats> = by_cat_items
        .into_iter()
        .map(|(k, v)| (k, compute_stats(&v)))
        .collect();
    let by_profile: BTreeMap<String, LatencyStats> = by_prof_items
        .into_iter()
        .map(|(k, v)| (k, compute_stats(&v)))
        .collect();
    let by_distance_bucket: BTreeMap<String, LatencyStats> = by_dist_items
        .into_iter()
        .map(|(k, v)| (k, compute_stats(&v)))
        .collect();

    let routes_per_sec = if wall_secs > 0.0 {
        round2(ordered_results.len() as f64 / wall_secs)
    } else {
        0.0
    };
    let include_env_meta = cli.json_out.is_some() || cli.markdown_out.is_some();
    let mut meta = collect_meta(&cli, &suite, cache_mode, trials, include_env_meta);
    meta.preset = resolved_preset_name.clone();

    let mut report = SuiteReport {
        schema_version: REPORT_SCHEMA_VERSION,
        meta,
        suite_name: suite.name.clone(),
        suite_path: cli.suite.display().to_string(),
        segments_dir: cli.segments.display().to_string(),
        threads,
        repeat: trials,
        trials,
        tile_cache_mib,
        cache_mode: cache_mode.label().to_owned(),
        preset: resolved_preset_name,
        wall_time_secs: round2(wall_secs),
        routes_per_sec,
        rss_mib: round2(memory.steady_median_mb),
        hwm_mib: round2(memory.hwm_mb),
        memory,
        tile_io,
        alloc,
        overall,
        by_category,
        by_profile,
        by_distance_bucket,
        results: ordered_results,
        comparison: None,
    };

    println!("\n==================== SUITE SUMMARY ====================");
    println!(
        "Passed: {}/{} | Failed: {} | Wall: {:.2}s | Throughput: {:.2} routes/s",
        report.overall.pass,
        report.overall.count,
        report.overall.fail,
        report.wall_time_secs,
        report.routes_per_sec
    );
    println!(
        "Latency: min={:.2}ms mean={:.2}ms median={:.2}ms IQR={:.2}ms MAD={:.2}ms stddev={:.2}ms CV={:.4} p90={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
        report.overall.min_ms,
        report.overall.mean_ms,
        report.overall.median_ms,
        report.overall.iqr_ms,
        report.overall.mad_ms,
        report.overall.stddev_ms,
        report.overall.cv,
        report.overall.p90_ms,
        report.overall.p95_ms,
        report.overall.p99_ms,
        report.overall.max_ms
    );
    println!(
        "Total distance routed: {:.1} km | Memory (MiB): idle={:.1} warm={:.1} steady_median={:.1} peak={:.1} HWM={:.1}",
        report.overall.total_distance_m / 1000.0,
        report.memory.idle_mb,
        report.memory.warm_mb,
        report.memory.steady_median_mb,
        report.memory.peak_mb,
        report.memory.hwm_mb
    );
    if let Some(io) = &report.tile_io {
        println!(
            "Tile I/O & cache: tiles_read={} bytes_read={} hits={} misses={} evictions={} entries={} used_bytes={} hit_rate={:.2}%",
            io.tiles_read,
            io.bytes_read,
            io.tile_cache_hits,
            io.tile_cache_misses,
            io.tile_cache_evictions,
            io.tile_cache_entries,
            io.tile_cache_used_bytes,
            io.tile_cache_hit_rate_pct
        );
    }
    if let Some(alloc) = &report.alloc {
        if let (Some(max_peak), Some(med_alloc), Some(med_peak)) = (
            alloc.max_peak_live_bytes,
            alloc.median_allocated_bytes,
            alloc.median_peak_live_bytes,
        ) {
            println!(
                "Allocations: total_allocations={} total_allocated_bytes={} max_peak_live_bytes={} median_allocated_bytes={} median_peak_live_bytes={}",
                alloc.total_allocations,
                alloc.total_allocated_bytes,
                max_peak,
                med_alloc,
                med_peak
            );
        } else {
            println!(
                "Allocations (process-wide): total_allocations={} total_allocated_bytes={}",
                alloc.total_allocations, alloc.total_allocated_bytes
            );
        }
    }

    print_stats_table("By Category", &report.by_category);
    print_stats_table("By Profile", &report.by_profile);
    print_stats_table("By Distance Bucket", &report.by_distance_bucket);

    let mut slowest: Vec<&RouteResult> = report.results.iter().collect();
    slowest.sort_by(|a, b| result_latency(b).total_cmp(&result_latency(a)));
    println!("\n=== Top 10 Slowest Routes ===");
    for r in slowest.iter().take(10) {
        println!(
            "  {:>8.2}ms | {:<42} | {:<14} | {:<20} | {:>7.1}km | {}",
            result_latency(r),
            r.id,
            r.category,
            r.profile,
            f64::from(r.distance_m) / 1000.0,
            if r.ok { "OK" } else { "FAIL" }
        );
    }

    if let (Some(base), Some(path)) = (baseline.as_ref(), cli.compare_baseline.as_ref()) {
        let comparison = build_comparison(
            &report,
            base,
            path,
            cli.regression_threshold_pct,
            cli.seed,
            cli.strict_parity,
        );
        print_comparison(&comparison);
        report.comparison = Some(comparison);
    }

    let ensure_parent = |path: &Path| {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
    };

    if let Some(json_path) = &cli.json_out {
        ensure_parent(json_path);
        match serde_json::to_string_pretty(&report) {
            Ok(data) => {
                if let Err(e) = fs::write(json_path, data) {
                    eprintln!("Failed to write JSON report: {e}");
                } else {
                    println!("\nWrote JSON report to {}", json_path.display());
                }
            }
            Err(e) => eprintln!("Failed to serialize JSON report: {e}"),
        }
    }

    if let Some(md_path) = &cli.markdown_out {
        ensure_parent(md_path);
        let md = render_markdown(&report);
        if let Err(e) = fs::write(md_path, md) {
            eprintln!("Failed to write Markdown report: {e}");
        } else {
            println!("Wrote Markdown report to {}", md_path.display());
        }
    }

    let mut gate_failures: Vec<String> = Vec::new();
    if let Some(cmp) = &report.comparison {
        if cli.fail_on_regression {
            if cmp.overall.n_pairs == 0 {
                gate_failures.push("no route succeeded in both runs".to_owned());
            } else if cmp.overall.verdict == Verdict::Slower {
                gate_failures.push(format!("latency regression, {}", cmp.overall));
            }
        }
        if (cli.fail_on_parity || cli.strict_parity)
            && (!cmp.missing_ids.is_empty()
                || !cmp.extra_ids.is_empty()
                || !cmp.status_regressions.is_empty()
                || cmp.parity.total_mismatches > 0)
        {
            gate_failures.push(format!(
                "functional parity gate failed: missing_ids={} extra_ids={} status_regressions={} metric_mismatches={}",
                cmp.missing_ids.len(),
                cmp.extra_ids.len(),
                cmp.status_regression_count,
                cmp.parity.total_mismatches
            ));
        }
    }

    let mut calibrate_failed = false;
    if let Some(cal_path) = &cli.calibrate_out {
        if report.overall.fail > 0 && !cli.allow_partial_calibrate {
            eprintln!(
                "Calibration aborted: {} route trial(s) failed (pass --allow-partial-calibrate to write passing routes only)",
                report.overall.fail
            );
            calibrate_failed = true;
        } else {
            let aggregated = aggregate_results(&report.results);
            let mut calibrated = suite.clone();
            let mut verified = 0usize;
            for case in &mut calibrated.routes {
                let Some(res) = aggregated.get(&case.id) else {
                    continue;
                };
                if !res.ok {
                    continue;
                }
                if res.engine_mode == "get_elev" || res.engine_mode == "get_info" {
                    case.expected = Some(ExpectedBounds {
                        min_distance_m: None,
                        max_distance_m: None,
                        min_points: Some(case.waypoints),
                        expect_voice_hints: false,
                    });
                } else {
                    let d = res.distance_m.max(1) as u64;
                    let min_d = ((d as f64) * 0.55).floor() as u64;
                    let max_d = (((d as f64) * 1.85).ceil() as u64).max(d + 1500);
                    let expect_vh = case
                        .expected
                        .as_ref()
                        .is_some_and(|e| e.expect_voice_hints)
                        && res.voice_hints > 0;
                    case.expected = Some(ExpectedBounds {
                        min_distance_m: Some(min_d.max(50)),
                        max_distance_m: Some(max_d),
                        min_points: Some(2),
                        expect_voice_hints: expect_vh,
                    });
                }
                verified += 1;
            }
            ensure_parent(cal_path);
            match serde_json::to_string_pretty(&calibrated) {
                Ok(json) => match fs::write(cal_path, json) {
                    Ok(()) => {
                        println!(
                            "\nWrote calibrated suite ({verified} verified routes, {} total) to {}",
                            calibrated.routes.len(),
                            cal_path.display()
                        );
                    }
                    Err(e) => {
                        eprintln!("Failed to write calibrated suite: {e}");
                        calibrate_failed = true;
                    }
                },
                Err(e) => {
                    eprintln!("Failed to serialize calibrated suite: {e}");
                    calibrate_failed = true;
                }
            }
        }
    }

    for failure in &gate_failures {
        eprintln!("Gate failure: {failure}");
    }
    // Failed routes fail the run, except in a calibration that allows them and compares nothing.
    let failures_allowed = calibrating && cli.allow_partial_calibrate && baseline.is_none();
    if !gate_failures.is_empty()
        || calibrate_failed
        || (report.overall.fail > 0 && !failures_allowed)
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_route(id: &str, ok: bool) -> RouteResult {
        RouteResult {
            id: id.to_owned(),
            category: "short".to_owned(),
            profile: "trekking".to_owned(),
            ok,
            total_ms: 10.0,
            latency_ms: 10.0,
            ..RouteResult::default()
        }
    }

    fn sample_meta() -> RunMeta {
        RunMeta {
            tool: "route_suite".to_owned(),
            tool_version: "1.5.0".to_owned(),
            timestamp_unix_secs: 0,
            git_sha: "abc".to_owned(),
            git_dirty: false,
            rustc_version: "rustc".to_owned(),
            brouter_version: "1.7.7-rs".to_owned(),
            suite_path: "suite.json".to_owned(),
            suite_name: "suite".to_owned(),
            segments_dir: "segments".to_owned(),
            threads: 1,
            trials: 1,
            tile_cache_mib: 128,
            cache_mode: "warm".to_owned(),
            preset: Some("smoke".to_owned()),
            stratified: None,
            seed: 0,
            warmup: "all".to_owned(),
            timeout_ms: 60_000,
            hash_output: true,
            regression_threshold_pct: DEFAULT_THRESHOLD_PCT,
        }
    }

    fn sample_report(results: Vec<RouteResult>, tile_io: TileIoSummary, alloc: AllocSummary) -> SuiteReport {
        SuiteReport {
            schema_version: REPORT_SCHEMA_VERSION,
            meta: sample_meta(),
            suite_name: "suite".to_owned(),
            suite_path: "suite.json".to_owned(),
            segments_dir: "segments".to_owned(),
            threads: 1,
            repeat: 1,
            trials: 1,
            tile_cache_mib: 128,
            cache_mode: "warm".to_owned(),
            preset: Some("smoke".to_owned()),
            wall_time_secs: 1.0,
            routes_per_sec: 1.0,
            rss_mib: 10.0,
            hwm_mib: 10.0,
            memory: MemorySnapshot::default(),
            tile_io: Some(tile_io),
            alloc: Some(alloc),
            overall: LatencyStats::default(),
            by_category: BTreeMap::new(),
            by_profile: BTreeMap::new(),
            by_distance_bucket: BTreeMap::new(),
            results,
            comparison: None,
        }
    }

    fn sample_baseline(results: Vec<RouteResult>, tile_io: TileIoSummary, alloc: AllocSummary) -> LoadedReport {
        LoadedReport {
            schema_version: REPORT_SCHEMA_VERSION,
            meta: Some(serde_json::json!({
                "warmup": "all",
                "tile_cache_mib": 128,
            })),
            threads: 1,
            repeat: 1,
            trials: 1,
            tile_cache_mib: 128,
            cache_mode: "warm".to_owned(),
            wall_time_secs: 1.0,
            routes_per_sec: 1.0,
            tile_io: Some(tile_io),
            alloc: Some(alloc),
            overall: LatencyStats::default(),
            by_category: BTreeMap::new(),
            by_profile: BTreeMap::new(),
            results,
        }
    }

    #[test]
    fn count_delta_formats_zero_baseline_as_na() {
        let zero_to_nonzero = CountDelta::new(0, 42);
        assert_eq!(zero_to_nonzero.delta, 42);
        assert_eq!(zero_to_nonzero.delta_pct, None);
        assert_eq!(zero_to_nonzero.fmt_pct(), "n/a");

        let zero_to_zero = CountDelta::new(0, 0);
        assert_eq!(zero_to_zero.delta_pct, Some(0.0));
        assert_eq!(zero_to_zero.fmt_pct(), "+0.00%");

        let nonzero = CountDelta::new(200, 250);
        assert_eq!(nonzero.delta, 50);
        assert_eq!(nonzero.delta_pct, Some(25.0));
        assert_eq!(nonzero.fmt_pct(), "+25.00%");
    }

    #[test]
    fn build_comparison_compares_matching_configs_and_renders_na() {
        let base_io = TileIoSummary::from_counts(100, 1000, 40, 60, 0, 10, 500);
        let cur_io = TileIoSummary::from_counts(120, 1200, 40, 80, 5, 10, 500);
        let base_alloc = AllocSummary {
            total_allocations: 1000,
            total_allocated_bytes: 50_000,
            max_peak_live_bytes: Some(10_000),
            median_allocated_bytes: Some(25_000),
            median_peak_live_bytes: Some(5_000),
        };
        let cur_alloc = AllocSummary {
            total_allocations: 1100,
            total_allocated_bytes: 55_000,
            max_peak_live_bytes: Some(10_000),
            median_allocated_bytes: Some(27_500),
            median_peak_live_bytes: Some(5_000),
        };
        let routes = vec![sample_route("r1", true), sample_route("r2", true)];
        let current = sample_report(routes.clone(), cur_io, cur_alloc);
        let baseline = sample_baseline(routes, base_io, base_alloc);

        let cmp = build_comparison(&current, &baseline, Path::new("base.json"), 5.0, 0, false);
        assert!(cmp.totals_not_comparable_reason.is_none());
        let io_cmp = cmp.tile_io.expect("tile_io compared");
        assert_eq!(io_cmp.tiles_read.delta, 20);
        assert_eq!(io_cmp.tile_cache_evictions.delta_pct, None);
        assert_eq!(io_cmp.tile_cache_evictions.fmt_pct(), "n/a");
        let alloc_cmp = cmp.alloc.expect("alloc compared");
        assert_eq!(alloc_cmp.total_allocations.delta, 100);
        assert_eq!(alloc_cmp.total_allocated_bytes.delta_pct, Some(10.0));

        let mut md = String::new();
        render_comparison_md(&mut md, &cmp);
        assert!(md.contains("| `tile_cache_evictions` | 0 | 5 | +5 | n/a |"));
    }

    #[test]
    fn build_comparison_guards_mismatched_and_failed_runs() {
        let io = TileIoSummary::from_counts(100, 1000, 50, 50, 0, 10, 500);
        let alloc = AllocSummary {
            total_allocations: 1000,
            total_allocated_bytes: 50_000,
            max_peak_live_bytes: Some(10_000),
            ..AllocSummary::default()
        };
        let routes = vec![sample_route("r1", true)];
        let current = sample_report(routes.clone(), io, alloc);

        let cases: Vec<(&str, Box<dyn FnOnce(&mut LoadedReport)>)> = vec![
            ("trials", Box::new(|b| b.trials = 3)),
            ("threads", Box::new(|b| b.threads = 2)),
            ("cache_mode", Box::new(|b| b.cache_mode = "tile-disabled".to_owned())),
            ("tile_cache_mib", Box::new(|b| b.tile_cache_mib = 64)),
            ("warmup", Box::new(|b| b.meta = Some(serde_json::json!({"warmup": "0", "tile_cache_mib": 128})))),
            ("route IDs", Box::new(|b| b.results.push(sample_route("r2", true)))),
            ("failed routes", Box::new(|b| b.results[0].ok = false)),
            ("lacks run config", Box::new(|b| b.cache_mode.clear())),
            ("lacks meta.warmup", Box::new(|b| b.meta = Some(serde_json::json!({"tile_cache_mib": 128})))),
        ];

        for (label, mutate) in cases {
            let mut baseline = sample_baseline(routes.clone(), io, alloc);
            mutate(&mut baseline);
            let cmp = build_comparison(&current, &baseline, Path::new("base.json"), 5.0, 0, false);
            assert!(cmp.tile_io.is_none(), "{label}: tile_io should not be compared");
            assert!(cmp.alloc.is_none(), "{label}: alloc should not be compared");
            let reason = cmp
                .totals_not_comparable_reason
                .as_deref()
                .unwrap_or_else(|| panic!("{label}: expected not-comparable reason"));
            assert!(reason.contains(label), "{label}: reason `{reason}` did not mention `{label}`");

            let mut md = String::new();
            render_comparison_md(&mut md, &cmp);
            assert!(md.contains("_Not comparable:"), "{label}: markdown missing notice");
        }
    }
}

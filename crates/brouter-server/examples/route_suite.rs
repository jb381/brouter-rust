//! Comprehensive functional test & performance benchmark runner for the 1,000+ route suite.
//!
//! Runs directly against `brouter_core::RoutingEngine` + `FileSegmentSource` (zero HTTP overhead),
//! supporting functional validation, cold/warm cache modes, single- and multi-threaded throughput
//! benchmarking, latency percentile breakdowns by category/profile/distance, RSS memory reporting,
//! baseline saving & regression comparison, and suite calibration.
//!
//! Example usage:
//! ```bash
//! cargo run --release -p brouter-server --example route_suite -- \
//!   --suite fixtures/route-suite/routes.json \
//!   --segments segments-full \
//!   --profiles fixtures/profiles2
//! ```

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use brouter_core::{EngineMode, OutputFormat, RoutingEngine};
use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use brouter_server::ProfileStore;
use brouter_server::params::parse_route_params;
use brouter_util::distance;
use clap::Parser;
use serde::{Deserialize, Serialize};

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

    /// Number of worker threads (1 = sequential latency benchmark, >1 = concurrent throughput).
    #[arg(long, default_value_t = 1)]
    threads: usize,

    /// Repeat the selected route set N times.
    #[arg(long, default_value_t = 1)]
    repeat: usize,

    /// Run first N routes as untimed warmup before measuring.
    #[arg(long, default_value_t = 0)]
    warmup: usize,

    /// Disable the micro-tile LRU cache (0 bytes) to benchmark cold tile decoding.
    #[arg(long)]
    cold_cache: bool,

    /// Micro-tile LRU cache budget in MiB (ignored when --cold-cache is set).
    #[arg(long, default_value_t = 64)]
    tile_cache_mib: usize,

    /// Per-route timeout in milliseconds.
    #[arg(long, default_value_t = 60_000)]
    timeout_ms: u64,

    /// Deterministically shuffle execution order with the given seed.
    #[arg(long)]
    shuffle: Option<u64>,

    /// Stop immediately on the first failed route.
    #[arg(long)]
    fail_fast: bool,

    /// Suppress progress output; print only summary tables and errors.
    #[arg(long)]
    quiet: bool,

    /// Write full JSON benchmark & functional report (can also be used as --compare-baseline).
    #[arg(long)]
    json_out: Option<PathBuf>,

    /// Write a Markdown summary report to this path.
    #[arg(long)]
    markdown_out: Option<PathBuf>,

    /// Compare results against a previously saved JSON report baseline.
    #[arg(long)]
    compare_baseline: Option<PathBuf>,

    /// Calibration mode: write a copy of the suite with verified expected bounds for passing routes.
    #[arg(long)]
    calibrate_out: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RouteSuite {
    schema_version: u32,
    name: String,
    description: String,
    required_tiles: Vec<String>,
    routes: Vec<RouteCase>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RouteCase {
    id: String,
    category: String,
    region: String,
    terrain: String,
    profile: String,
    lonlats: String,
    #[serde(default)]
    params: HashMap<String, String>,
    #[serde(default)]
    tags: Vec<String>,
    waypoints: usize,
    beeline_m: u64,
    #[serde(default)]
    expected: Option<ExpectedBounds>,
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

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LatencyStats {
    count: usize,
    passed: usize,
    failed: usize,
    total_ms: f64,
    min_ms: f64,
    mean_ms: f64,
    p50_ms: f64,
    p90_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    total_distance_km: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SuiteReport {
    suite_name: String,
    suite_path: String,
    segments_dir: String,
    threads: usize,
    repeat: usize,
    tile_cache_mib: usize,
    wall_time_secs: f64,
    routes_per_sec: f64,
    rss_mib: f64,
    hwm_mib: f64,
    overall: LatencyStats,
    by_category: BTreeMap<String, LatencyStats>,
    by_profile: BTreeMap<String, LatencyStats>,
    by_distance_bucket: BTreeMap<String, LatencyStats>,
    results: Vec<RouteResult>,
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

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn compute_stats(items: &[&RouteResult]) -> LatencyStats {
    let count = items.len();
    let passed = items.iter().filter(|r| r.ok).count();
    let failed = count - passed;
    let mut lats: Vec<f64> = items.iter().map(|r| r.latency_ms).collect();
    lats.sort_by(|a, b| a.total_cmp(b));
    let total_ms: f64 = lats.iter().sum();
    let mean_ms = if count > 0 {
        total_ms / count as f64
    } else {
        0.0
    };
    let total_distance_km: f64 = items
        .iter()
        .filter(|r| r.ok && r.distance_m > 0)
        .map(|r| f64::from(r.distance_m) / 1000.0)
        .sum();
    LatencyStats {
        count,
        passed,
        failed,
        total_ms: round2(total_ms),
        min_ms: round2(lats.first().copied().unwrap_or(0.0)),
        mean_ms: round2(mean_ms),
        p50_ms: round2(percentile(&lats, 50.0)),
        p90_ms: round2(percentile(&lats, 90.0)),
        p95_ms: round2(percentile(&lats, 95.0)),
        p99_ms: round2(percentile(&lats, 99.0)),
        max_ms: round2(lats.last().copied().unwrap_or(0.0)),
        total_distance_km: round2(total_distance_km),
    }
}

fn read_proc_rss_mib() -> (f64, f64) {
    let mut rss = 0.0;
    let mut hwm = 0.0;
    if let Ok(text) = fs::read_to_string("/proc/self/status") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                    rss = round2(kb / 1024.0);
                }
            } else if let Some(rest) = line.strip_prefix("VmHWM:")
                && let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<f64>().ok())
            {
                hwm = round2(kb / 1024.0);
            }
        }
    }
    (rss, hwm)
}

fn deterministic_shuffle<T>(slice: &mut [T], seed: u64) {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut next_u64 = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    for i in (1..slice.len()).rev() {
        let j = (next_u64() as usize) % (i + 1);
        slice.swap(i, j);
    }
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
                    .ok_or_else(|| "GeoJSON missing features[0].geometry.coordinates".to_owned())?;
                if coords.len() < 2 {
                    return Err(format!("GeoJSON has too few coordinates: {}", coords.len()));
                }
                Ok(coords.len())
            }
            OutputFormat::Gpx => {
                if !formatted.contains("<gpx") || !formatted.contains("<trkpt") || !formatted.contains("</gpx>") {
                    return Err("GPX output missing required <gpx>/<trkpt>/</gpx> tags".to_owned());
                }
                Ok(formatted.matches("<trkpt").count())
            }
            OutputFormat::Kml => {
                if !formatted.contains("<kml") || !formatted.contains("<coordinates>") || !formatted.contains("</kml>") {
                    return Err("KML output missing required <kml>/<coordinates>/</kml> tags".to_owned());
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

fn execute_case(
    case: &RouteCase,
    segments: &Arc<dyn SegmentSource>,
    profiles: &ProfileStore,
    timeout_ms: u64,
    skip_expected_bounds: bool,
) -> RouteResult {
    let mut raw_params = case.params.clone();
    raw_params.insert("lonlats".to_owned(), case.lonlats.clone());
    raw_params.insert("profile".to_owned(), case.profile.clone());
    raw_params
        .entry("format".to_owned())
        .or_insert_with(|| "geojson".to_owned());

    let parsed = match parse_route_params(&raw_params) {
        Ok(p) => p,
        Err(e) => {
            return RouteResult {
                id: case.id.clone(),
                category: case.category.clone(),
                region: case.region.clone(),
                terrain: case.terrain.clone(),
                profile: case.profile.clone(),
                waypoints: case.waypoints,
                beeline_m: case.beeline_m,
                engine_mode: "invalid".to_owned(),
                format: "invalid".to_owned(),
                ok: false,
                error: Some(format!("param parse error: {e}")),
                latency_ms: 0.0,
                distance_m: 0,
                ascend_m: 0,
                plain_ascend_m: 0,
                cost: 0,
                time_s: 0.0,
                energy_j: 0,
                track_points: 0,
                voice_hints: 0,
                output_bytes: 0,
            };
        }
    };

    let mut req = parsed.request;
    req.timeout_ms = Some(timeout_ms);
    let mode = req.engine_mode;
    let fmt = req.format;

    let compiled = match profiles.get_compiled(&parsed.profile, &parsed.profile_overrides) {
        Ok(p) => p,
        Err(e) => {
            return RouteResult {
                id: case.id.clone(),
                category: case.category.clone(),
                region: case.region.clone(),
                terrain: case.terrain.clone(),
                profile: case.profile.clone(),
                waypoints: case.waypoints,
                beeline_m: case.beeline_m,
                engine_mode: engine_mode_label(mode).to_owned(),
                format: format_label(fmt).to_owned(),
                ok: false,
                error: Some(format!("profile compile error: {e}")),
                latency_ms: 0.0,
                distance_m: 0,
                ascend_m: 0,
                plain_ascend_m: 0,
                cost: 0,
                time_s: 0.0,
                energy_j: 0,
                track_points: 0,
                voice_hints: 0,
                output_bytes: 0,
            };
        }
    };

    let t0 = Instant::now();
    let engine = RoutingEngine::new(Arc::clone(segments), compiled);
    let route_res = engine.route(&req);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    match route_res {
        Err(e) => RouteResult {
            id: case.id.clone(),
            category: case.category.clone(),
            region: case.region.clone(),
            terrain: case.terrain.clone(),
            profile: case.profile.clone(),
            waypoints: case.waypoints,
            beeline_m: case.beeline_m,
            engine_mode: engine_mode_label(mode).to_owned(),
            format: format_label(fmt).to_owned(),
            ok: false,
            error: Some(format!("routing error: {e}")),
            latency_ms: round2(elapsed_ms),
            distance_m: 0,
            ascend_m: 0,
            plain_ascend_m: 0,
            cost: 0,
            time_s: 0.0,
            energy_j: 0,
            track_points: 0,
            voice_hints: 0,
            output_bytes: 0,
        },
        Ok(out) => {
            let (mut validation_err, formatted_pts) = match validate_formatted_output(
                mode,
                fmt,
                &out.formatted,
                case.expected.as_ref().and_then(|e| e.min_points),
            ) {
                Ok(n) => (None, n),
                Err(e) => (Some(e), 0),
            };

            let (distance_m, ascend_m, plain_ascend_m, cost, time_s, energy_j, track_points, voice_hints) =
                if let Some(track) = out.track.as_ref() {
                    let time_s = track.nodes.last().map_or(0.0, |n| f64::from(n.time()));
                    let vh = track.voice_hints.as_ref().map_or(0, |v| v.list.len());
                    if validation_err.is_none() {
                        if track.distance <= 0 {
                            validation_err = Some(format!("non-positive track distance {}", track.distance));
                        } else if track.nodes.len() < 2 {
                            validation_err = Some(format!("track has <2 nodes: {}", track.nodes.len()));
                        } else if mode == EngineMode::Roundtrip {
                            let first = track.nodes[0].coord;
                            let last = track.nodes[track.nodes.len() - 1].coord;
                            let gap = distance(first.ilon, first.ilat, last.ilon, last.ilat);
                            if gap > 2500.0 {
                                validation_err = Some(format!("roundtrip start/end gap too large: {gap:.1}m"));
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
                ok: validation_err.is_none(),
                error: validation_err,
                latency_ms: round2(elapsed_ms),
                distance_m,
                ascend_m,
                plain_ascend_m,
                cost,
                time_s,
                energy_j,
                track_points,
                voice_hints,
                output_bytes: out.formatted.len(),
            }
        }
    }
}

fn print_stats_table(title: &str, rows: &BTreeMap<String, LatencyStats>) {
    println!("\n=== {title} ===");
    println!(
        "{:<28} {:>6} {:>6} {:>8} {:>8} {:>8} {:>8} {:>9} {:>10}",
        "Group", "Pass", "Fail", "Mean", "p50", "p95", "p99", "Max", "Dist(km)"
    );
    println!("{}", "-".repeat(100));
    for (name, s) in rows {
        println!(
            "{:<28} {:>6} {:>6} {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>8.2}ms {:>10.1}",
            name,
            s.passed,
            s.failed,
            s.mean_ms,
            s.p50_ms,
            s.p95_ms,
            s.p99_ms,
            s.max_ms,
            s.total_distance_km
        );
    }
}

fn render_markdown(report: &SuiteReport) -> String {
    let mut md = String::new();
    md.push_str(&format!("# BRouter Route Suite Report: `{}`\n\n", report.suite_name));
    md.push_str(&format!(
        "- **Passed / Total:** {}/{} ({} failed)\n",
        report.overall.passed, report.overall.count, report.overall.failed
    ));
    md.push_str(&format!(
        "- **Wall time:** {:.2}s ({:.2} routes/s, threads={}, cache={} MiB)\n",
        report.wall_time_secs, report.routes_per_sec, report.threads, report.tile_cache_mib
    ));
    md.push_str(&format!(
        "- **Latency:** mean={:.2}ms, p50={:.2}ms, p90={:.2}ms, p95={:.2}ms, p99={:.2}ms, max={:.2}ms\n",
        report.overall.mean_ms,
        report.overall.p50_ms,
        report.overall.p90_ms,
        report.overall.p95_ms,
        report.overall.p99_ms,
        report.overall.max_ms
    ));
    md.push_str(&format!(
        "- **Total routed distance:** {:.1} km | **Memory:** RSS={:.1} MiB, Peak HWM={:.1} MiB\n\n",
        report.overall.total_distance_km, report.rss_mib, report.hwm_mib
    ));

    for (heading, map) in [
        ("By Category", &report.by_category),
        ("By Profile", &report.by_profile),
        ("By Distance Bucket", &report.by_distance_bucket),
    ] {
        md.push_str(&format!("## {heading}\n\n"));
        md.push_str("| Group | Pass | Fail | Mean (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) | Dist (km) |\n");
        md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        for (k, s) in map {
            md.push_str(&format!(
                "| `{k}` | {} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1} |\n",
                s.passed,
                s.failed,
                s.mean_ms,
                s.p50_ms,
                s.p95_ms,
                s.p99_ms,
                s.max_ms,
                s.total_distance_km
            ));
        }
        md.push('\n');
    }
    md
}

fn print_baseline_comparison(current: &SuiteReport, baseline_path: &Path) -> Result<(), String> {
    let raw = fs::read_to_string(baseline_path)
        .map_err(|e| format!("failed to read baseline {}: {e}", baseline_path.display()))?;
    let base: SuiteReport = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse baseline {}: {e}", baseline_path.display()))?;

    println!("\n=== Baseline Comparison vs {} ===", baseline_path.display());
    let pct = |cur: f64, prev: f64| -> f64 {
        if prev.abs() < 1e-9 {
            0.0
        } else {
            ((cur - prev) / prev) * 100.0
        }
    };
    println!(
        "Throughput: {:.2} -> {:.2} routes/s ({:+.2}%)",
        base.routes_per_sec,
        current.routes_per_sec,
        pct(current.routes_per_sec, base.routes_per_sec)
    );
    println!(
        "Mean latency: {:.2}ms -> {:.2}ms ({:+.2}%) | p50: {:.2}ms -> {:.2}ms ({:+.2}%) | p95: {:.2}ms -> {:.2}ms ({:+.2}%)",
        base.overall.mean_ms,
        current.overall.mean_ms,
        pct(current.overall.mean_ms, base.overall.mean_ms),
        base.overall.p50_ms,
        current.overall.p50_ms,
        pct(current.overall.p50_ms, base.overall.p50_ms),
        base.overall.p95_ms,
        current.overall.p95_ms,
        pct(current.overall.p95_ms, base.overall.p95_ms),
    );

    let base_map: HashMap<&str, &RouteResult> =
        base.results.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut dist_diffs = 0usize;
    let mut cost_diffs = 0usize;
    let mut status_regressions = 0usize;
    let mut status_fixes = 0usize;
    for r in &current.results {
        if let Some(b) = base_map.get(r.id.as_str()) {
            if b.ok && !r.ok {
                status_regressions += 1;
            } else if !b.ok && r.ok {
                status_fixes += 1;
            } else if b.ok && r.ok {
                if r.distance_m != b.distance_m {
                    dist_diffs += 1;
                }
                if r.cost != b.cost {
                    cost_diffs += 1;
                }
            }
        }
    }
    println!(
        "Functional parity: regressions={status_regressions}, fixes={status_fixes}, distance_diffs={dist_diffs}, cost_diffs={cost_diffs}"
    );

    println!(
        "\n{:<24} {:>10} {:>10} {:>9} {:>10} {:>10} {:>9}",
        "Category", "Base p50", "Cur p50", "Delta%", "Base p95", "Cur p95", "Delta%"
    );
    println!("{}", "-".repeat(88));
    for (cat, cur_s) in &current.by_category {
        if let Some(base_s) = base.by_category.get(cat) {
            println!(
                "{:<24} {:>9.2}ms {:>9.2}ms {:>+8.2}% {:>9.2}ms {:>9.2}ms {:>+8.2}%",
                cat,
                base_s.p50_ms,
                cur_s.p50_ms,
                pct(cur_s.p50_ms, base_s.p50_ms),
                base_s.p95_ms,
                cur_s.p95_ms,
                pct(cur_s.p95_ms, base_s.p95_ms)
            );
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();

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

    let lookups_path = cli.profiles.join("lookups.dat");
    let profiles = match ProfileStore::new(&lookups_path, &cli.profiles, None, None) {
        Ok(p) => Arc::new(p),
        Err(e) => {
            eprintln!("Failed to load profiles from {}: {e}", cli.profiles.display());
            return ExitCode::FAILURE;
        }
    };

    let tile_cache_mib = if cli.cold_cache { 0 } else { cli.tile_cache_mib };
    let source: Arc<dyn SegmentSource> = Arc::new(
        FileSegmentSource::new(&cli.segments)
            .with_tile_cache_bytes(tile_cache_mib.saturating_mul(1024 * 1024)),
    );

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
        .skip(cli.offset)
        .cloned()
        .collect();

    if let Some(lim) = cli.limit {
        selected.truncate(lim);
    }
    if let Some(seed) = cli.shuffle {
        deterministic_shuffle(&mut selected, seed);
    }

    if selected.is_empty() {
        eprintln!("No routes matched the supplied filters.");
        return ExitCode::FAILURE;
    }

    let threads = cli.threads.max(1);
    let repeat = cli.repeat.max(1);
    let calibrating = cli.calibrate_out.is_some();

    if !cli.quiet {
        println!(
            "Running suite `{}`: {} routes x {} repeat(s) | threads={} | cache={} MiB | segments={}",
            suite.name,
            selected.len(),
            repeat,
            threads,
            tile_cache_mib,
            cli.segments.display()
        );
    }

    // Optional untimed warmup
    if cli.warmup > 0 {
        let warm_n = cli.warmup.min(selected.len());
        if !cli.quiet {
            println!("Warming up on {warm_n} routes...");
        }
        for case in &selected[..warm_n] {
            let _ = execute_case(case, &source, &profiles, cli.timeout_ms, true);
        }
    }

    // Build work queue
    let mut work: Vec<RouteCase> = Vec::with_capacity(selected.len() * repeat);
    for _ in 0..repeat {
        work.extend(selected.iter().cloned());
    }
    let total_work = work.len();
    let work = Arc::new(work);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let done_count = Arc::new(AtomicUsize::new(0));
    let fail_count = Arc::new(AtomicUsize::new(0));
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let results: Arc<Mutex<Vec<(usize, RouteResult)>>> =
        Arc::new(Mutex::new(Vec::with_capacity(total_work)));

    let wall_t0 = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let work = Arc::clone(&work);
            let next_idx = Arc::clone(&next_idx);
            let done_count = Arc::clone(&done_count);
            let fail_count = Arc::clone(&fail_count);
            let stop_flag = Arc::clone(&stop_flag);
            let results = Arc::clone(&results);
            let source = Arc::clone(&source);
            let profiles = Arc::clone(&profiles);
            let quiet = cli.quiet;
            let fail_fast = cli.fail_fast;
            let timeout_ms = cli.timeout_ms;

            scope.spawn(move || {
                loop {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= work.len() {
                        break;
                    }
                    let res = execute_case(&work[idx], &source, &profiles, timeout_ms, calibrating);
                    if !res.ok {
                        fail_count.fetch_add(1, Ordering::Relaxed);
                        if !quiet {
                            eprintln!(
                                "FAIL [{}] ({}, {}): {}",
                                res.id,
                                res.category,
                                res.profile,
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

    let mut ordered = results.lock().unwrap().clone();
    ordered.sort_by_key(|(idx, _)| *idx);
    let ordered_results: Vec<RouteResult> = ordered.into_iter().map(|(_, r)| r).collect();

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

    let (rss_mib, hwm_mib) = read_proc_rss_mib();
    let routes_per_sec = if wall_secs > 0.0 {
        round2(ordered_results.len() as f64 / wall_secs)
    } else {
        0.0
    };

    let report = SuiteReport {
        suite_name: suite.name.clone(),
        suite_path: cli.suite.display().to_string(),
        segments_dir: cli.segments.display().to_string(),
        threads,
        repeat,
        tile_cache_mib,
        wall_time_secs: round2(wall_secs),
        routes_per_sec,
        rss_mib,
        hwm_mib,
        overall,
        by_category,
        by_profile,
        by_distance_bucket,
        results: ordered_results,
    };

    println!("\n==================== SUITE SUMMARY ====================");
    println!(
        "Passed: {}/{} | Failed: {} | Wall: {:.2}s | Throughput: {:.2} routes/s",
        report.overall.passed,
        report.overall.count,
        report.overall.failed,
        report.wall_time_secs,
        report.routes_per_sec
    );
    println!(
        "Latency: min={:.2}ms mean={:.2}ms p50={:.2}ms p90={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
        report.overall.min_ms,
        report.overall.mean_ms,
        report.overall.p50_ms,
        report.overall.p90_ms,
        report.overall.p95_ms,
        report.overall.p99_ms,
        report.overall.max_ms
    );
    println!(
        "Total distance routed: {:.1} km | Memory: RSS={:.1} MiB, Peak HWM={:.1} MiB",
        report.overall.total_distance_km, report.rss_mib, report.hwm_mib
    );

    print_stats_table("By Category", &report.by_category);
    print_stats_table("By Profile", &report.by_profile);
    print_stats_table("By Distance Bucket", &report.by_distance_bucket);

    // Top 10 slowest routes
    let mut slowest: Vec<&RouteResult> = report.results.iter().collect();
    slowest.sort_by(|a, b| b.latency_ms.total_cmp(&a.latency_ms));
    println!("\n=== Top 10 Slowest Routes ===");
    for r in slowest.iter().take(10) {
        println!(
            "  {:>8.2}ms | {:<42} | {:<14} | {:<20} | {:>7.1}km | {}",
            r.latency_ms,
            r.id,
            r.category,
            r.profile,
            f64::from(r.distance_m) / 1000.0,
            if r.ok { "OK" } else { "FAIL" }
        );
    }

    if let Some(base_path) = &cli.compare_baseline
        && let Err(e) = print_baseline_comparison(&report, base_path)
    {
        eprintln!("Baseline comparison error: {e}");
    }

    if let Some(json_path) = &cli.json_out {
        if let Some(parent) = json_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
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
        if let Some(parent) = md_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let md = render_markdown(&report);
        if let Err(e) = fs::write(md_path, md) {
            eprintln!("Failed to write Markdown report: {e}");
        } else {
            println!("Wrote Markdown report to {}", md_path.display());
        }
    }

    if let Some(cal_path) = &cli.calibrate_out {
        let by_id: HashMap<&str, &RouteResult> =
            report.results.iter().map(|r| (r.id.as_str(), r)).collect();
        let mut calibrated_routes = Vec::with_capacity(suite.routes.len());
        for mut case in suite.routes {
            if let Some(res) = by_id.get(case.id.as_str()) {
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
                calibrated_routes.push(case);
            }
        }
        let calibrated = RouteSuite {
            schema_version: suite.schema_version,
            name: suite.name,
            description: suite.description,
            required_tiles: suite.required_tiles,
            routes: calibrated_routes,
        };
        if let Some(parent) = cal_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(&calibrated).unwrap();
        fs::write(cal_path, json).expect("write calibrated suite");
        println!(
            "\nWrote calibrated suite ({} verified routes) to {}",
            calibrated.routes.len(),
            cal_path.display()
        );
    }

    if report.overall.failed > 0 && !calibrating {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

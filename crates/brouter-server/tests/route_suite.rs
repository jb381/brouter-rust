//! Structural, diversity, parameter-parsing, and full functional tests for the 1,000+ route suite.
//!
//! - `route_suite_corpus_schema_and_diversity` always runs in `cargo test --workspace` (fast, no
//!   external `.rd5` tiles required).
//! - `route_suite_full_functional_verification` executes every route against `segments-full/` and is
//!   marked `#[ignore]` so CI stays fast without the 760 MiB `.rd5` tile set. Run it locally via:
//!   `cargo test --release -p brouter-server --test route_suite -- --ignored --nocapture`

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use brouter_core::{EngineMode, OutputFormat, RoutingEngine, format_track};
use brouter_mapaccess::{FileSegmentSource, SegmentSource};
use brouter_server::ProfileStore;
use brouter_server::bench_stats::{
    LatencyStats, RssSampler, Significance, paired_bootstrap_ci, quantile, sha256_hex,
    sha256_keyed_shuffle, stratified_indices,
};
use brouter_server::params::parse_route_params;
use brouter_util::distance;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct RouteSuite {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    required_tiles: Vec<String>,
    #[serde(default)]
    routes: Vec<RouteCase>,
    #[serde(default)]
    presets: BTreeMap<String, PresetDef>,
    #[serde(default)]
    tiles: Option<serde_json::Value>,
    #[serde(default)]
    features: Option<serde_json::Value>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
struct PresetDef {
    #[serde(default)]
    description: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    route_ids: Vec<String>,
    #[serde(default)]
    all: bool,
}

#[derive(Debug, Deserialize)]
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
    #[serde(default)]
    expected: Option<ExpectedBounds>,
    #[serde(default)]
    tiles: Option<Vec<String>>,
    #[serde(default)]
    features: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ExpectedBounds {
    min_distance_m: Option<u64>,
    max_distance_m: Option<u64>,
    min_points: Option<usize>,
    #[serde(default)]
    expect_voice_hints: bool,
}

fn load_suite() -> RouteSuite {
    let path = common::workspace_root().join("fixtures/route-suite/routes.json");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read route suite {}: {e}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse route suite {}: {e}", path.display()))
}

fn build_raw_params(case: &RouteCase) -> HashMap<String, String> {
    let mut raw_params = case.params.clone();
    raw_params.insert("lonlats".to_owned(), case.lonlats.clone());
    raw_params.insert("profile".to_owned(), case.profile.clone());
    raw_params
        .entry("format".to_owned())
        .or_insert_with(|| "geojson".to_owned());
    raw_params
}

#[test]
fn route_suite_corpus_schema_and_diversity() {
    let profiles_dir = common::profiles_dir();
    let suite = load_suite();

    assert!(suite.schema_version >= 1);
    assert!(!suite.name.is_empty());
    if suite.schema_version == 1 {
        assert_eq!(
            suite.required_tiles,
            vec!["E5_N45", "E5_N50", "E10_N45", "E10_N50"]
        );
    } else {
        assert!(!suite.required_tiles.is_empty());
    }
    assert!(
        suite.routes.len() >= 1000,
        "suite must contain at least 1000 routes, found {}",
        suite.routes.len()
    );

    let mut seen_ids = HashSet::new();
    let mut seen_sigs = HashSet::new();
    let mut categories = HashSet::new();
    let mut profiles = HashSet::new();
    let mut formats = HashSet::new();
    let mut modes = HashSet::new();
    let mut max_waypoints = 0usize;
    let mut cross_tile_count = 0usize;
    let mut nogo_count = 0usize;
    let mut override_count = 0usize;

    for case in &suite.routes {
        assert!(!case.id.is_empty());
        assert!(
            seen_ids.insert(case.id.clone()),
            "duplicate route id: {}",
            case.id
        );
        assert!(!case.region.is_empty(), "empty region on {}", case.id);
        assert!(!case.terrain.is_empty(), "empty terrain on {}", case.id);

        let profile_path = profiles_dir.join(format!("{}.brf", case.profile));
        assert!(
            profile_path.is_file(),
            "route {} references missing profile {}",
            case.id,
            profile_path.display()
        );

        let raw_params = build_raw_params(case);
        let parsed = parse_route_params(&raw_params)
            .unwrap_or_else(|e| panic!("route {} failed param parsing: {e}", case.id));
        assert_eq!(
            parsed.request.waypoints.len(),
            case.waypoints,
            "waypoint count mismatch on {}",
            case.id
        );

        let mut sig_params: Vec<(String, String)> = case
            .params
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        sig_params.sort();
        assert!(
            seen_sigs.insert((case.lonlats.clone(), case.profile.clone(), sig_params)),
            "duplicate route signature on {}",
            case.id
        );

        assert!(
            case.expected.is_some(),
            "route {} is missing calibrated expected bounds",
            case.id
        );

        categories.insert(case.category.as_str());
        profiles.insert(case.profile.as_str());
        formats.insert(parsed.request.format.extension());
        modes.insert(parsed.request.engine_mode as u8);
        max_waypoints = max_waypoints.max(case.waypoints);
        if case.tags.iter().any(|t| t == "cross_tile") {
            cross_tile_count += 1;
        }
        if !parsed.request.nogos.is_empty() {
            nogo_count += 1;
        }
        if !parsed.profile_overrides.is_empty() {
            override_count += 1;
        }
    }

    for required_cat in [
        "micro",
        "short",
        "medium",
        "long",
        "ultra",
        "multi_step",
        "profile_matrix",
        "alternatives",
        "nogos",
        "profile_overrides",
        "formats_and_hints",
        "roundtrip",
        "point_query",
    ] {
        assert!(
            categories.contains(required_cat),
            "missing required category `{required_cat}`"
        );
    }

    for required_profile in [
        "trekking",
        "fastbike",
        "fastbike-verylowtraffic",
        "gravel",
        "mtb",
        "hiking-mountain",
        "car-vario",
        "car-vario-nocost",
        "moped",
        "shortest",
        "skating",
        "vm-forum-liegerad-schnell",
        "vm-forum-velomobil-schnell",
    ] {
        assert!(
            profiles.contains(required_profile),
            "missing required profile `{required_profile}`"
        );
    }

    assert!(formats.contains(OutputFormat::GeoJson.extension()));
    assert!(formats.contains(OutputFormat::Gpx.extension()));
    assert!(formats.contains(OutputFormat::Kml.extension()));
    assert!(formats.contains(OutputFormat::Csv.extension()));
    assert!(modes.contains(&(EngineMode::Routing as u8)));
    assert!(modes.contains(&(EngineMode::Roundtrip as u8)));
    assert!(modes.contains(&(EngineMode::GetElev as u8)));
    assert!(modes.contains(&(EngineMode::GetInfo as u8)));
    assert!(max_waypoints >= 12, "expected multi-step routes with >=12 waypoints, got {max_waypoints}");
    assert!(cross_tile_count >= 50, "expected >=50 cross-tile routes, got {cross_tile_count}");
    assert!(nogo_count >= 40, "expected >=40 nogo routes, got {nogo_count}");
    assert!(override_count >= 40, "expected >=40 profile-override routes, got {override_count}");

    // Additive corpus schema checks run once the suite is calibrated/regenerated with
    // presets/tiles/features metadata (schema revision >= 2 or presets present).
    let schema_revision = suite
        .extra
        .get("schema_revision")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::from(suite.schema_version));
    let has_additive_metadata = schema_revision >= 2
        || !suite.presets.is_empty()
        || suite.tiles.is_some()
        || suite.features.is_some()
        || suite.metadata.is_some();
    if has_additive_metadata {
        let all_preset_names: HashSet<&str> = suite
            .presets
            .iter()
            .flat_map(|(name, def)| {
                std::iter::once(name.as_str()).chain(def.aliases.iter().map(String::as_str))
            })
            .collect();
        for (name, def) in &suite.presets {
            assert!(!name.is_empty());
            assert!(
                def.all
                    || !def.route_ids.is_empty()
                    || !def.description.is_empty()
                    || !def.aliases.is_empty(),
                "preset `{name}` defines no selection metadata"
            );
            for id in &def.route_ids {
                assert!(
                    seen_ids.contains(id),
                    "preset `{name}` references unknown route id `{id}`"
                );
            }
        }
        if !suite.presets.is_empty() {
            for required in ["smoke", "quick", "fast", "medium", "full"] {
                assert!(
                    all_preset_names.contains(required),
                    "additive corpus presets must expose `{required}` by name or alias"
                );
            }
        }
        if let Some(tiles) = &suite.tiles {
            assert!(
                tiles.as_array().is_some_and(|a| !a.is_empty())
                    || tiles.as_object().is_some_and(|o| !o.is_empty()),
                "tiles metadata must be a non-empty array or object"
            );
        }
        if let Some(features) = &suite.features {
            assert!(
                features.as_array().is_some_and(|a| !a.is_empty())
                    || features.as_object().is_some_and(|o| !o.is_empty()),
                "features metadata must be a non-empty array or object"
            );
        }
        if schema_revision >= 2 {
            assert!(
                !suite.presets.is_empty(),
                "schema_revision >= 2 must define presets"
            );
            assert!(
                suite.tiles.is_some(),
                "schema_revision >= 2 must define tiles"
            );
            assert!(
                suite.metadata.is_some(),
                "schema_revision >= 2 must define metadata"
            );
            let route_features_ok = suite.routes.iter().all(|r| {
                r.features
                    .as_ref()
                    .is_some_and(|f| f.as_object().is_some_and(|o| !o.is_empty()))
            });
            assert!(
                route_features_ok,
                "schema_revision >= 2 routes must define non-empty features objects"
            );
            let route_tiles_ok = suite
                .routes
                .iter()
                .all(|r| r.tiles.as_ref().is_some_and(|t| !t.is_empty()));
            assert!(
                route_tiles_ok,
                "schema_revision >= 2 routes must define non-empty tiles arrays"
            );
        }
    }
}

#[test]
#[ignore = "requires segments-full/ .rd5 tiles; run with cargo test --release -p brouter-server --test route_suite -- --ignored --nocapture"]
fn route_suite_full_functional_verification() {
    let root = common::workspace_root();
    let segments_dir = root.join("segments-full");
    assert!(
        segments_dir.is_dir(),
        "segments-full directory not found at {}",
        segments_dir.display()
    );
    let suite = load_suite();
    let profiles = common::new_profile_store(None);
    let source: Arc<dyn SegmentSource> = Arc::new(FileSegmentSource::new(&segments_dir));

    let threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
        .min(6);
    let total = suite.routes.len();
    let routes = Arc::new(suite.routes);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let failures: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let t0 = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let routes = Arc::clone(&routes);
            let next_idx = Arc::clone(&next_idx);
            let done = Arc::clone(&done);
            let failures = Arc::clone(&failures);
            let source = Arc::clone(&source);
            let profiles = Arc::clone(&profiles);

            scope.spawn(move || {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= routes.len() {
                        break;
                    }
                    let case = &routes[idx];
                    if let Err(err) = verify_single_route(case, &source, &profiles) {
                        failures
                            .lock()
                            .unwrap()
                            .push(format!("{} ({}, {}): {err}", case.id, case.category, case.profile));
                    }
                    let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if finished.is_multiple_of(200) || finished == routes.len() {
                        println!(
                            "Verified {finished}/{} routes ({:.1}s elapsed)",
                            routes.len(),
                            t0.elapsed().as_secs_f64()
                        );
                    }
                }
            });
        }
    });

    let fails = failures.lock().unwrap();
    assert!(
        fails.is_empty(),
        "{}/{total} routes failed:\n{}",
        fails.len(),
        fails.join("\n")
    );
    println!(
        "All {total} routes passed functional verification in {:.2}s!",
        t0.elapsed().as_secs_f64()
    );
}

fn verify_single_route(
    case: &RouteCase,
    source: &Arc<dyn SegmentSource>,
    profiles: &ProfileStore,
) -> Result<(), String> {
    let raw_params = build_raw_params(case);
    let parsed = parse_route_params(&raw_params).map_err(|e| format!("params: {e}"))?;
    let mut req = parsed.request;
    req.timeout_ms = Some(60_000);
    let mode = req.engine_mode;
    let fmt = req.format;

    let compiled = profiles
        .get_compiled(&parsed.profile, &parsed.profile_overrides)
        .map_err(|e| format!("profile compile: {e}"))?;
    let out = RoutingEngine::new(Arc::clone(source), compiled)
        .route(&req)
        .map_err(|e| format!("route failed: {e}"))?;

    if out.formatted.trim().is_empty() {
        return Err("empty formatted output".to_owned());
    }

    match mode {
        EngineMode::GetElev | EngineMode::GetInfo => {
            let v: serde_json::Value =
                serde_json::from_str(&out.formatted).map_err(|e| format!("bad JSON: {e}"))?;
            let feats = v["features"]
                .as_array()
                .ok_or_else(|| "missing features array".to_owned())?;
            if feats.len() != case.waypoints {
                return Err(format!(
                    "expected {} point features, got {}",
                    case.waypoints,
                    feats.len()
                ));
            }
            if mode == EngineMode::GetInfo {
                for f in feats {
                    if !f["properties"]["message"].is_string() {
                        return Err("GetInfo feature missing string message".to_owned());
                    }
                }
            }
        }
        EngineMode::Routing | EngineMode::Seed | EngineMode::Roundtrip => {
            let track = out
                .track
                .as_ref()
                .ok_or_else(|| "missing track in RouteOutput".to_owned())?;
            if track.distance <= 0 {
                return Err(format!("non-positive distance: {}", track.distance));
            }
            if track.nodes.len() < 2 {
                return Err(format!("too few track nodes: {}", track.nodes.len()));
            }
            if mode == EngineMode::Roundtrip {
                let first = track.nodes[0].coord;
                let last = track.nodes[track.nodes.len() - 1].coord;
                let gap = distance(first.ilon, first.ilat, last.ilon, last.ilat);
                if gap > 2500.0 {
                    return Err(format!("roundtrip gap too large: {gap:.1}m"));
                }
            }
            if let Some(exp) = &case.expected {
                if let Some(min_d) = exp.min_distance_m
                    && (track.distance as u64) < min_d
                {
                    return Err(format!("distance {}m < min {}m", track.distance, min_d));
                }
                if let Some(max_d) = exp.max_distance_m
                    && (track.distance as u64) > max_d
                {
                    return Err(format!("distance {}m > max {}m", track.distance, max_d));
                }
                if let Some(min_p) = exp.min_points
                    && track.nodes.len() < min_p
                {
                    return Err(format!(
                        "track nodes {} < min {}",
                        track.nodes.len(),
                        min_p
                    ));
                }
                if exp.expect_voice_hints {
                    let vh = track.voice_hints.as_ref().map_or(0, |v| v.list.len());
                    if vh == 0 {
                        return Err("expected non-empty voice hints".to_owned());
                    }
                }
            }
            match fmt {
                OutputFormat::GeoJson => {
                    let v: serde_json::Value = serde_json::from_str(&out.formatted)
                        .map_err(|e| format!("bad GeoJSON: {e}"))?;
                    if v["type"] != "FeatureCollection" {
                        return Err("GeoJSON root is not FeatureCollection".to_owned());
                    }
                }
                OutputFormat::Gpx => {
                    if !out.formatted.contains("<gpx") || !out.formatted.contains("<trkpt") {
                        return Err("malformed GPX".to_owned());
                    }
                }
                OutputFormat::Kml => {
                    if !out.formatted.contains("<kml") || !out.formatted.contains("<coordinates>") {
                        return Err("malformed KML".to_owned());
                    }
                }
                OutputFormat::Csv => {
                    if !out.formatted.starts_with("Longitude\tLatitude") {
                        return Err("malformed CSV header".to_owned());
                    }
                }
            }
        }
    }

    Ok(())
}

#[test]
fn bench_stats_sha256_matches_nist_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert_eq!(
        sha256_hex(b"hello world"),
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
    );
    assert_eq!(sha256_hex(b"abc").len(), 64);
}

#[test]
fn bench_stats_quantiles_iqr_mad_cv() {
    let data = [1.0, 2.0, 3.0, 4.0];
    assert_eq!(quantile(&data, 0.0), 1.0);
    assert_eq!(quantile(&data, 0.25), 1.75);
    assert_eq!(quantile(&data, 0.5), 2.5);
    assert_eq!(quantile(&data, 0.75), 3.25);
    assert_eq!(quantile(&data, 1.0), 4.0);
    assert_eq!(quantile(&[], 0.5), 0.0);
    assert_eq!(quantile(&[9.0], 0.95), 9.0);

    let stats = LatencyStats::from_samples(&[5.0, 1.0, 3.0, 2.0, 4.0], 5, 0, 4200.0);
    assert_eq!(stats.count, 5);
    assert_eq!(stats.pass, 5);
    assert_eq!(stats.fail, 0);
    assert_eq!(stats.total_ms, 15.0);
    assert_eq!(stats.min_ms, 1.0);
    assert_eq!(stats.max_ms, 5.0);
    assert_eq!(stats.mean_ms, 3.0);
    assert_eq!(stats.median_ms, 3.0);
    assert_eq!(stats.p50_ms, 3.0);
    assert_eq!(stats.q25_ms, 2.0);
    assert_eq!(stats.q75_ms, 4.0);
    assert_eq!(stats.iqr_ms, 2.0);
    assert_eq!(stats.mad_ms, 1.0);
    assert!((stats.stddev_ms - 2.0_f64.sqrt()).abs() < 1e-12);
    assert!((stats.cv - 2.0_f64.sqrt() / 3.0).abs() < 1e-12);
    assert_eq!(stats.total_distance_m, 4200.0);
    assert_eq!(stats.p90_ms, 4.6);
    assert_eq!(stats.p95_ms, 4.8);
    assert_eq!(stats.p99_ms, 4.96);

    let empty = LatencyStats::from_samples(&[], 0, 0, 0.0);
    assert_eq!(empty.count, 0);
    assert_eq!(empty.mean_ms, 0.0);
    assert_eq!(empty.iqr_ms, 0.0);
}

#[test]
fn bench_stats_paired_bootstrap_speedup_regression_noise() {
    let speedup: Vec<(f64, f64)> = (0..30)
        .map(|i| (100.0 + f64::from(i % 7), 78.0 + f64::from(i % 7)))
        .collect();
    let fast = paired_bootstrap_ci(&speedup, 1500, 123, 5.0);
    assert_eq!(fast.n_pairs, 30);
    assert_eq!(fast.significance, Significance::SignificantSpeedup);
    assert!(fast.delta_pct < -15.0);
    assert!(fast.ci_high_pct < 0.0);
    assert!(fast.p_value < 0.05);
    assert_eq!(fast, paired_bootstrap_ci(&speedup, 1500, 123, 5.0));
    assert_eq!(fast.significance.badge(), "SPEEDUP");

    let regression: Vec<(f64, f64)> = (0..30)
        .map(|i| (100.0 + f64::from(i % 7), 127.0 + f64::from(i % 7)))
        .collect();
    let slow = paired_bootstrap_ci(&regression, 1500, 123, 5.0);
    assert_eq!(slow.significance, Significance::SignificantRegression);
    assert!(slow.delta_pct > 20.0);
    assert!(slow.ci_low_pct > 0.0);
    assert_eq!(slow.significance.badge(), "REGRESSION");

    let noise: Vec<(f64, f64)> = (0..30)
        .map(|i| {
            let base = 100.0 + f64::from(i % 7);
            let jitter = f64::from(i % 3 - 1) * 0.4;
            (base, base + jitter)
        })
        .collect();
    let noisy = paired_bootstrap_ci(&noise, 1500, 123, 5.0);
    assert_eq!(noisy.significance, Significance::WithinNoise);
    assert_eq!(noisy.significance.badge(), "NOISE");

    let single = paired_bootstrap_ci(&[(100.0, 80.0)], 1500, 123, 5.0);
    assert_eq!(single.significance, Significance::InsufficientData);
    assert_eq!(single.n_pairs, 1);
    let empty = paired_bootstrap_ci(&[], 1500, 123, 5.0);
    assert_eq!(empty.significance, Significance::InsufficientData);
    assert_eq!(empty.n_pairs, 0);
}

#[test]
fn bench_stats_stratified_coverage_and_deterministic_shuffle() {
    let keys = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
    let order = sha256_keyed_shuffle(&keys, 7);
    assert_eq!(order, sha256_keyed_shuffle(&keys, 7));
    let mut sorted = order.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, (0..keys.len()).collect::<Vec<_>>());
    let other = sha256_keyed_shuffle(&keys, 8);
    assert_eq!(other.len(), keys.len());
    assert_ne!(order, other);
    let sorted_other = {
        let mut v = other;
        v.sort_unstable();
        v
    };
    assert_eq!(sorted_other, (0..keys.len()).collect::<Vec<_>>());

    let mut strata = Vec::new();
    for category in ["micro", "short", "medium", "long"] {
        for profile in ["trekking", "fastbike", "car-vario"] {
            let count = if category == "micro" { 15 } else { 8 };
            for _ in 0..count {
                strata.push((category.to_owned(), profile.to_owned()));
            }
        }
    }
    let sample = stratified_indices(&strata, 24, 55);
    assert_eq!(sample.len(), 24);
    assert_eq!(sample, stratified_indices(&strata, 24, 55));
    let unique: BTreeSet<usize> = sample.iter().copied().collect();
    assert_eq!(unique.len(), 24);
    assert!(sample.iter().all(|&idx| idx < strata.len()));
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for &idx in &sample {
        *counts.entry(strata[idx].clone()).or_default() += 1;
    }
    assert_eq!(counts.len(), 12, "every (category, profile) stratum covered");
    assert!(counts.values().all(|&c| c >= 1));
    let min = *counts.values().min().unwrap();
    let max = *counts.values().max().unwrap();
    assert!(max - min <= 2, "stratified allocation not balanced: {counts:?}");

    let all = stratified_indices(&strata, strata.len() + 10, 55);
    assert_eq!(all, (0..strata.len()).collect::<Vec<_>>());
    assert!(stratified_indices(&strata, 0, 55).is_empty());

    let subset = stratified_indices(&strata, 5, 55);
    assert_eq!(subset.len(), 5);
    let distinct_strata: BTreeSet<_> = subset.iter().map(|&i| strata[i].clone()).collect();
    assert_eq!(distinct_strata.len(), 5);
}

#[cfg(target_os = "linux")]
#[test]
fn bench_stats_rss_sampler_snapshot() {
    let sampler = RssSampler::start_with_interval(Duration::from_millis(5));
    std::thread::sleep(Duration::from_millis(25));
    let snapshot = sampler.finish(10.0, 12.0).expect("linux memory snapshot");
    assert_eq!(snapshot.idle_mb, 10.0);
    assert_eq!(snapshot.warm_mb, 12.0);
    assert!(snapshot.steady_median_mb > 0.0);
    assert!(snapshot.peak_mb >= snapshot.steady_median_mb);
    assert!(snapshot.hwm_mb > 0.0);
}

#[test]
fn route_track_format_matches_route_for_all_formats_and_point_queries() {
    let tmp = common::temp_dir("route_suite_stage_equivalence");
    let seg_dir = tmp.path().join("segments");
    common::build_dreieich_segments(&seg_dir);
    let profiles = common::new_profile_store(None);
    let source: Arc<dyn SegmentSource> = Arc::new(FileSegmentSource::new(&seg_dir));
    let compiled = profiles
        .get_compiled("trekking", &HashMap::new())
        .expect("compile trekking profile");
    let engine = RoutingEngine::new(source, compiled);

    for format in ["geojson", "gpx", "kml", "csv"] {
        let mut raw = HashMap::new();
        raw.insert(
            "lonlats".to_owned(),
            "8.720897,50.002515|8.723658,49.997510".to_owned(),
        );
        raw.insert("profile".to_owned(), "trekking".to_owned());
        raw.insert("format".to_owned(), format.to_owned());
        let parsed = parse_route_params(&raw).expect("parse route params");
        let mut req = parsed.request;
        req.timeout_ms = Some(60_000);
        let direct = engine.route(&req).expect("engine.route");
        let track = engine.route_track(&req).expect("engine.route_track");
        let staged = format_track(&track, req.format);
        assert_eq!(
            direct.formatted, staged,
            "route_track+format_track diverged from route() for format {format}"
        );
        assert!(direct.track.is_some());
    }

    for engine_mode in ["2", "3"] {
        let mut raw = HashMap::new();
        raw.insert(
            "lonlats".to_owned(),
            "8.720897,50.002515|8.723658,49.997510".to_owned(),
        );
        raw.insert("profile".to_owned(), "trekking".to_owned());
        raw.insert("format".to_owned(), "geojson".to_owned());
        raw.insert("engineMode".to_owned(), engine_mode.to_owned());
        let parsed = parse_route_params(&raw).expect("parse point query params");
        let mut req = parsed.request;
        req.timeout_ms = Some(60_000);
        assert!(
            engine.route_track(&req).is_err(),
            "route_track must reject point-query mode {engine_mode}"
        );
        let first = engine.route(&req).expect("point query route");
        let second = engine.route(&req).expect("point query route repeat");
        assert_eq!(
            first.formatted, second.formatted,
            "point-query mode {engine_mode} output must be deterministic"
        );
        assert!(first.track.is_none());
    }
}
